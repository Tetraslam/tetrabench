//! The bridge to `tbd`: a background thread that owns the HTTP client and the SSE stream, and
//! the mapping from wire messages onto the cockpit's dataset.

use std::error::Error as StdError;
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::future::join_all;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use rune::{Tx, Waker};
use rune_ui::Toast;
use serde::Deserialize as _;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tb_core::{
    AtifStep, CatalogResponse, CheckTasksRequest, CreateRunResponse, DaemonEvent,
    EngineProbeResponse, EngineStatusResponse, HealthResponse, LogStream, MineDraftRequest,
    MineDraftResponse, MineSessionDetail, MineSessionSummary, PoolStats, RunDetail, RunSpec,
    RunStatus, RunSummary, SearchHit, TaskCheckResult, TaskSpec, TasksResponse, TrajectoryResponse,
    TrialRecord, TrialStatus,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::app::{App, Conn};
use crate::data::{
    Dataset, EngineRow, Engines, Layer, MineLoad, MineSession, Probe, Reading, Run, Sandbox, Slot,
    TaskInfo, Trial,
};
use crate::views::trajectory::{self, find::Ask};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// Opening the event stream and health checks: a daemon this slow counts as down.
const HELLO_TIMEOUT: Duration = Duration::from_secs(4);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const DRAFT_TIMEOUT: Duration = Duration::from_secs(120);
/// The daemon gives a probe thirty seconds before it calls it timed out.
const PROBE_TIMEOUT: Duration = Duration::from_secs(40);
/// Notices a peer that vanished without closing the event stream.
const KEEPALIVE: Duration = Duration::from_secs(15);
/// Runs whose trials are fetched up front, so the matrix opens populated.
const EAGER_RUNS: usize = 16;
const STEP_PAGE: usize = 1000;
const STEP_CAP: usize = 50_000;
/// The most hits the daemon's index returns for one query.
pub const SEARCH_LIMIT: usize = 200;
/// Most warm-pool squares worth drawing, whatever capacity the daemon claims.
const POOL_CAP: u64 = 1024;

/// What the window asks of the daemon.
#[derive(Debug)]
pub enum Req {
    /// Reconnect if offline, then fetch everything again.
    Refresh,
    /// A run's detail and trials.
    LoadRun(String),
    /// A trial's trajectory, diff and verifier log.
    LoadTrial(String),
    Cancel(String),
    ResumeRun(String),
    Launch(Box<RunSpec>),
    CheckTasks {
        tasks: Vec<String>,
        oracle: bool,
        noop: bool,
        engine: Option<String>,
    },
    Scan(Scan),
    LoadSession(String),
    /// Health and engine telemetry alone. Always answered, by `Engines` or `EnginesFailed`.
    LoadEngines,
    /// A real smoke test of one engine. Always answered, by `Probed` or `ProbeFailed`.
    Probe(String),
    /// What can be launched. `refresh` asks the daemon to discover it again.
    LoadCatalog {
        refresh: bool,
    },
    Draft(MineDraftRequest),
    Search {
        q: String,
        run_id: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct Scan {
    pub id: u64,
    pub min_score: f64,
    pub limit: usize,
    pub query: String,
}

impl Scan {
    fn path(&self) -> String {
        // The native miner ranks on 100 points; the studio uses fractions.
        let mut path = format!("/api/mine/sessions?limit={}", self.limit);
        if self.min_score > 0.0 {
            path.push_str(&format!("&min_score={}", self.min_score * 100.0));
        }
        if !self.query.is_empty() {
            path.push_str(&format!("&q={}", enc(&self.query)));
        }
        path
    }
}

/// What the daemon thread reports back.
#[derive(Debug)]
pub enum Msg {
    Online(HealthResponse),
    Offline {
        attempt: u32,
        error: String,
        retry_secs: f64,
    },
    Runs(Vec<RunSummary>),
    SnapshotDone,
    Run(Box<RunDetail>, Vec<TrialRecord>),
    Trajectory {
        trial_id: String,
        steps: Vec<AtifStep>,
    },
    TrialDiff {
        trial_id: String,
        diff: String,
    },
    VerifierLog {
        trial_id: String,
        log: String,
    },
    AgentLog {
        trial_id: String,
        log: String,
    },
    Tasks(TasksResponse),
    Checked(Vec<TaskCheckResult>),
    /// A check never produced results, so nothing is being checked any more.
    CheckFailed(String),
    Sessions(u64, Vec<MineSessionSummary>),
    ScanFailed(u64, String),
    Session(Box<MineSessionDetail>),
    SessionFailed(String, String),
    Drafted {
        session_id: String,
        result: MineDraftResponse,
    },
    /// Readings only; `Online` is what announces a connection.
    Health(HealthResponse),
    /// Kept as JSON: only the core of it is frozen in `tb-core`.
    Engines(Value),
    EnginesFailed(String),
    Probed(EngineProbeResponse),
    ProbeFailed {
        kind: String,
        error: String,
    },
    Catalog(Box<CatalogResponse>),
    CatalogFailed(String),
    Launched(String),
    SearchHits {
        q: String,
        run_id: Option<String>,
        hits: Vec<SearchHit>,
    },
    /// A search came to nothing. Said beside the results, not in a toast: it may be one keystroke
    /// of many.
    SearchFailed {
        q: String,
        run_id: Option<String>,
        error: String,
    },
    Event(Box<DaemonEvent>),
    /// A request failed; say so and carry on.
    Failed(String),
}

pub struct Bridge {
    rx: Receiver<Msg>,
    tx: UnboundedSender<Req>,
    initial_interval: Option<Duration>,
}

impl Bridge {
    pub fn spawn(base: String, waker: Waker) -> Self {
        Self::spawn_with(base, waker, Backoff::default())
    }

    pub fn start_with_interval(base: String, waker: Waker, interval: Duration) -> Self {
        let mut bridge = Self::spawn(base, waker);
        bridge.initial_interval = Some(interval);
        bridge
    }

    fn spawn_with(base: String, waker: Waker, backoff: Backoff) -> Self {
        let (msg_tx, rx) = channel();
        let (tx, reqs) = unbounded_channel();
        let out = Out { tx: msg_tx, waker };
        let failed = out.clone();
        let spawned = std::thread::Builder::new()
            .name("tbd-client".into())
            .spawn(move || run_thread(&base, out, reqs, backoff));
        if let Err(e) = spawned {
            failed.dead(&e);
        }
        Self {
            rx,
            tx,
            initial_interval: None,
        }
    }

    /// A bridge to nothing, and what the window asked of it.
    #[cfg(test)]
    pub fn tap() -> (Self, UnboundedReceiver<Req>) {
        let (tx, reqs) = unbounded_channel();
        let (_, rx) = channel();
        (
            Self {
                rx,
                tx,
                initial_interval: None,
            },
            reqs,
        )
    }

    pub fn send(&self, req: Req) {
        let _ = self.tx.send(req);
    }

    pub fn try_recv(&self) -> Option<Msg> {
        self.rx.try_recv().ok()
    }
}

/// Messages to the window, each followed by a wake so it draws within a frame.
#[derive(Clone)]
struct Out {
    tx: Sender<Msg>,
    waker: Waker,
}

impl Out {
    fn send(&self, msg: Msg) {
        if self.tx.send(msg).is_ok() {
            (self.waker)();
        }
    }

    /// The client itself could not start; there will be no retry.
    fn dead(&self, error: &dyn StdError) {
        tracing::error!(%error, "daemon client did not start");
        self.send(Msg::Offline {
            attempt: 1,
            error: format!("client did not start: {error}"),
            retry_secs: 0.0,
        });
    }
}

fn run_thread(base: &str, out: Out, reqs: UnboundedReceiver<Req>, backoff: Backoff) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("tbd-client-io")
        .enable_all()
        .build();
    let runtime = match runtime {
        Ok(rt) => rt,
        Err(e) => return out.dead(&e),
    };
    match Api::new(base, out.clone()) {
        Ok(api) => runtime.block_on(serve(api, reqs, backoff)),
        Err(e) => out.dead(&e),
    }
    runtime.shutdown_background();
}

#[derive(Clone, Copy, Debug)]
struct Backoff {
    first: Duration,
    max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(1),
            max: Duration::from_secs(10),
        }
    }
}

impl Backoff {
    /// Doubles per attempt up to `max`, less as much as a tenth so clients do not retry in step.
    fn delay(self, attempt: u32, jitter: f64) -> Duration {
        let doubled = self
            .first
            .saturating_mul(1 << attempt.saturating_sub(1).min(16));
        doubled
            .min(self.max)
            .mul_f64(1.0 - 0.1 * jitter.clamp(0.0, 1.0))
    }
}

fn jitter() -> f64 {
    f64::from(Utc::now().timestamp_subsec_micros() % 1000) / 1000.0
}

/// Connects, serves the window until the connection drops, waits, and tries again. Returns once
/// the window lets go of its `Bridge`.
async fn serve(mut api: Api, mut reqs: UnboundedReceiver<Req>, backoff: Backoff) {
    let mut attempt = 0;
    while let Err(error) = session(&mut api, &mut reqs, &mut attempt).await {
        attempt += 1;
        let wait = backoff.delay(attempt, jitter());
        api.out.send(Msg::Offline {
            attempt,
            error,
            retry_secs: wait.as_secs_f64(),
        });
        if !rest(&mut api, &mut reqs, wait).await {
            return;
        }
    }
}

/// Sleeps out the backoff; `Refresh` cuts it short. False when the window is gone.
async fn rest(api: &mut Api, reqs: &mut UnboundedReceiver<Req>, wait: Duration) -> bool {
    let sleep = tokio::time::sleep(wait);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            () = &mut sleep => return true,
            req = reqs.recv() => match req {
                None => return false,
                Some(Req::Refresh) => return true,
                Some(Req::Scan(scan)) => {
                    api.scan = Some(scan);
                    return true;
                },
                Some(req) => api.reject(&req),
            },
        }
    }
}

/// One connection's lifetime. `Err` says why it ended; `Ok` means the window is gone.
async fn session(
    api: &mut Api,
    reqs: &mut UnboundedReceiver<Req>,
    attempt: &mut u32,
) -> Result<(), String> {
    let health = api.health().await.map_err(Fault::into_text)?;
    api.out.send(Msg::Online(health));
    // Subscribed before the snapshot is read, so nothing falls between the two.
    let events = api.events().await;
    spawn(api, |api| async move { api.snapshot().await });
    let mut events = events.map_err(Fault::into_text)?;
    *attempt = 0;

    let mut parser = SseParser::default();
    loop {
        tokio::select! {
            req = reqs.recv() => match req {
                None => return Ok(()),
                Some(req) => {
                    // A refresh or reconnect must repeat the latest requested scan.
                    if let Req::Scan(scan) = &req {
                        api.scan = Some(scan.clone());
                    }
                    spawn(api, |api| async move { api.handle(req).await });
                },
            },
            chunk = events.chunk() => match chunk {
                Ok(Some(bytes)) => {
                    for frame in parser.feed(&bytes) {
                        match frame.decode() {
                            Ok(ev) => api.out.send(Msg::Event(Box::new(ev))),
                            Err(error) => {
                                tracing::warn!(event = %frame.event, %error, "skipped a daemon event");
                            }
                        }
                    }
                }
                Ok(None) => return Err("event stream closed".into()),
                Err(e) => return Err(cause(&e)),
            },
        }
    }
}

fn spawn<F>(api: &Api, task: impl FnOnce(Api) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(task(api.clone()));
}

/// Why a request came to nothing.
#[derive(Debug)]
enum Fault {
    /// The daemon could not be reached; the connection loop reports that on its own.
    Down(String),
    /// It answered with something other than what was asked for.
    Answer { status: StatusCode, text: String },
}

impl Fault {
    fn into_text(self) -> String {
        match self {
            Self::Down(text) | Self::Answer { text, .. } => text,
        }
    }

    fn not_found(&self) -> bool {
        matches!(self, Self::Answer { status, .. } if *status == StatusCode::NOT_FOUND)
    }
}

impl From<reqwest::Error> for Fault {
    fn from(e: reqwest::Error) -> Self {
        Self::Down(cause(&e))
    }
}

/// The innermost reason a request failed, in a few words and without the URL.
fn cause(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "timed out".into();
    }
    if e.is_builder() {
        return "invalid daemon address".into();
    }
    let mut deepest: &(dyn StdError + 'static) = e;
    while let Some(next) = deepest.source() {
        deepest = next;
        if let Some(io) = deepest.downcast_ref::<std::io::Error>() {
            match io.kind() {
                ErrorKind::ConnectionRefused => return "connection refused".into(),
                ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof => return "connection lost".into(),
                ErrorKind::TimedOut => return "timed out".into(),
                ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
                    return "host unreachable".into();
                }
                _ => {}
            }
        }
    }
    if e.is_body() || e.is_decode() {
        return "connection lost".into();
    }
    brief(&deepest.to_string())
}

/// The first line of `text`, short enough for a toast.
fn brief(text: &str) -> String {
    const MAX: usize = 160;
    let line = text.trim().lines().next().unwrap_or_default();
    match line.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}\u{2026}", &line[..end]),
        None => line.to_owned(),
    }
}

/// `409 run already finished`, from a JSON error body, a text one, or the status alone.
fn status_text(status: StatusCode, body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let said = parsed.as_ref().and_then(|v| {
        let e = v.get("error").or_else(|| v.get("message")).unwrap_or(v);
        e.as_str().or_else(|| e.get("message")?.as_str())
    });
    let html = body.trim_start().starts_with('<');
    let said = said.or_else(|| (parsed.is_none() && !html).then_some(body));
    let said = said
        .map(brief)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            status
                .canonical_reason()
                .unwrap_or("error")
                .to_ascii_lowercase()
        });
    format!("{} {said}", status.as_u16())
}

fn enc(s: &str) -> std::borrow::Cow<'_, str> {
    urlencoding::encode(s)
}

#[derive(Clone)]
struct Api {
    scan: Option<Scan>,
    http: Client,
    base: Arc<str>,
    out: Out,
}

impl Api {
    fn new(base: &str, out: Out) -> reqwest::Result<Self> {
        let base = base.trim_end_matches('/');
        let base = if base.contains("://") {
            base.to_owned()
        } else {
            format!("http://{base}")
        };
        // The daemon is on loopback or the tailnet: a proxy from the environment is never right.
        let http = Client::builder()
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .tcp_keepalive(KEEPALIVE)
            .build()?;
        Ok(Self {
            scan: None,
            http,
            base: base.into(),
            out,
        })
    }

    fn get(&self, path: &str) -> RequestBuilder {
        self.http
            .get(format!("{}{path}", self.base))
            .timeout(FETCH_TIMEOUT)
    }

    fn post(&self, path: &str) -> RequestBuilder {
        self.http.post(format!("{}{path}", self.base))
    }

    async fn call(&self, req: RequestBuilder) -> Result<Response, Fault> {
        let resp = req.send().await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        Err(Fault::Answer {
            status,
            text: status_text(status, &body),
        })
    }

    async fn json<T: DeserializeOwned>(&self, req: RequestBuilder) -> Result<T, Fault> {
        let resp = self.call(req).await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        serde_json::from_slice(&body).map_err(|e| Fault::Answer {
            status,
            text: brief(&format!("unexpected response: {e}")),
        })
    }

    async fn text(&self, req: RequestBuilder) -> Result<String, Fault> {
        Ok(self.call(req).await?.text().await?)
    }

    async fn health(&self) -> Result<HealthResponse, Fault> {
        self.json(self.get("/api/health").timeout(HELLO_TIMEOUT))
            .await
    }

    /// Opens the event stream. Only the opening is timed: the stream itself may idle for hours.
    async fn events(&self) -> Result<Response, Fault> {
        let req = self
            .http
            .get(format!("{}/api/events", self.base))
            .header(reqwest::header::ACCEPT, "text/event-stream");
        tokio::time::timeout(HELLO_TIMEOUT, self.call(req))
            .await
            .unwrap_or_else(|_| Err(Fault::Down("event stream timed out".into())))
    }

    /// Reports a fetch, staying quiet when the daemon is simply gone.
    fn deliver<T>(&self, what: &str, got: Result<T, Fault>, msg: impl FnOnce(T) -> Msg) {
        match got {
            Ok(v) => self.out.send(msg(v)),
            Err(Fault::Down(error)) => tracing::debug!(what, error, "fetch dropped"),
            Err(Fault::Answer { text, .. }) => {
                self.out.send(Msg::Failed(format!("{what}: {text}")));
            }
        }
    }

    /// Reports something the user asked to change: every failure is said out loud.
    fn settle<T>(&self, what: &str, got: Result<T, Fault>, msg: impl FnOnce(T) -> Msg) {
        self.out.send(match got {
            Ok(v) => msg(v),
            Err(e) => Msg::Failed(format!("{what}: {}", e.into_text())),
        });
    }

    async fn snapshot(&self) {
        let runs = async {
            let got = self
                .json::<Vec<RunSummary>>(self.get("/api/runs?limit=200"))
                .await;
            let mut newest: Vec<(i64, String)> = got
                .iter()
                .flatten()
                .map(|r| (started(r, i64::MAX), r.run_id.clone()))
                .collect();
            newest.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
            let listed = got.is_ok();
            self.deliver("runs", got, Msg::Runs);
            join_all(
                newest
                    .iter()
                    .take(EAGER_RUNS)
                    .map(|(_, id)| self.load_run(id)),
            )
            .await;
            if listed {
                self.out.send(Msg::SnapshotDone);
            }
        };
        let tasks = async {
            let got = self.json(self.get("/api/tasks")).await;
            self.deliver("tasks", got, Msg::Tasks);
        };
        tokio::join!(
            runs,
            tasks,
            self.load_engines(),
            self.sessions(),
            self.load_catalog(false)
        );
    }

    /// Discovery can shell out to every harness, so it gets the long deadline.
    async fn load_catalog(&self, refresh: bool) {
        let path = if refresh {
            "/api/catalog?refresh=1"
        } else {
            "/api/catalog"
        };
        let got = self.json(self.get(path).timeout(FETCH_TIMEOUT)).await;
        self.out.send(match got {
            Ok(body) => Msg::Catalog(Box::new(body)),
            Err(e) => Msg::CatalogFailed(e.into_text()),
        });
    }

    async fn sessions(&self) {
        let (id, path) = self.scan.as_ref().map_or_else(
            || (0, "/api/mine/sessions?limit=50".to_owned()),
            |scan| (scan.id, scan.path()),
        );
        let got = self.json(self.get(&path)).await;
        self.out.send(match got {
            Ok(rows) => Msg::Sessions(id, rows),
            Err(e) => Msg::ScanFailed(id, e.into_text()),
        });
    }

    /// Polled, so a failure is a state of the workspace rather than a toast every time.
    async fn load_engines(&self) {
        let got = self.json(self.get("/api/engines")).await;
        self.out.send(match got {
            Ok(v) => Msg::Engines(v),
            Err(e) => Msg::EnginesFailed(e.into_text()),
        });
    }

    async fn load_run(&self, id: &str) {
        let path = format!("/api/runs/{}", enc(id));
        let got = tokio::try_join!(
            self.json::<RunDetail>(self.get(&path)),
            self.json::<Vec<TrialRecord>>(self.get(&format!("{path}/trials"))),
        );
        self.deliver(&format!("run {id}"), got, |(detail, trials)| {
            Msg::Run(Box::new(detail), trials)
        });
    }

    async fn trajectory(&self, path: &str) -> Result<Vec<AtifStep>, Fault> {
        let mut steps = Vec::new();
        let mut offset = 0;
        loop {
            let limit = STEP_PAGE.min(STEP_CAP - steps.len());
            let url = format!("{path}/trajectory?offset={offset}&limit={limit}");
            let page: TrajectoryResponse = self.json(self.get(&url)).await?;
            steps.extend(page.steps);
            match page.next_offset {
                // A cursor that does not advance would never end.
                Some(next) if next > offset && steps.len() < STEP_CAP => offset = next,
                _ => break,
            }
        }
        steps.truncate(STEP_CAP);
        Ok(steps)
    }

    async fn load_trial(&self, id: &str) {
        // A trial that has not got that far yet has nothing there, which is not a failure.
        fn or_empty<T: Default>(got: Result<T, Fault>) -> Result<T, Fault> {
            match got {
                Err(e) if e.not_found() => Ok(T::default()),
                got => got,
            }
        }
        let path = format!("/api/trials/{}", enc(id));
        let steps = async {
            let got = or_empty(self.trajectory(&path).await);
            self.deliver(&format!("trajectory {id}"), got, |steps| Msg::Trajectory {
                trial_id: id.to_owned(),
                steps,
            });
        };
        let diff = async {
            let got = or_empty(self.text(self.get(&format!("{path}/diff"))).await);
            self.deliver(&format!("diff {id}"), got, |diff| Msg::TrialDiff {
                trial_id: id.to_owned(),
                diff,
            });
        };
        let log = async {
            let url = format!("{path}/logs?stream=verifier&tail=400");
            let got = or_empty(self.text(self.get(&url)).await);
            self.deliver(&format!("verifier log {id}"), got, |log| Msg::VerifierLog {
                trial_id: id.to_owned(),
                log,
            });
        };
        let agent = async {
            let url = format!("{path}/logs?stream=agent&tail=400");
            let got = or_empty(self.text(self.get(&url)).await);
            self.deliver(&format!("agent log {id}"), got, |log| Msg::AgentLog {
                trial_id: id.to_owned(),
                log,
            });
        };
        tokio::join!(steps, diff, log, agent);
    }

    async fn handle(&self, req: Req) {
        match req {
            Req::Refresh => {
                if let Ok(health) = self.health().await {
                    self.out.send(Msg::Online(health));
                }
                self.snapshot().await;
            }
            Req::LoadRun(id) => self.load_run(&id).await,
            Req::LoadTrial(id) => self.load_trial(&id).await,
            Req::ResumeRun(ref id) | Req::Cancel(ref id) => {
                let action = if matches!(req, Req::Cancel(_)) {
                    "cancel"
                } else {
                    "resume"
                };
                let post = self
                    .post(&format!("/api/runs/{}/{action}", enc(id)))
                    .timeout(FETCH_TIMEOUT);
                if let Err(e) = self.call(post).await {
                    self.out
                        .send(Msg::Failed(format!("{action} {id}: {}", e.into_text())));
                }
                // A no-op resume emits no event. Read the authoritative state either way.
                self.load_run(id).await;
            }
            Req::Launch(spec) => {
                let post = self.post("/api/runs").timeout(FETCH_TIMEOUT).json(&spec);
                let got = self.json::<CreateRunResponse>(post).await;
                self.settle("launch", got, |r| Msg::Launched(r.run_id));
            }
            Req::CheckTasks {
                tasks,
                oracle,
                noop,
                engine,
            } => {
                let body = CheckTasksRequest {
                    tasks,
                    oracle,
                    noop,
                    engine,
                };
                // Oracles run for as long as they run, so there is no deadline.
                let post = self.post("/api/tasks/check").json(&body);
                self.out.send(match self.json(post).await {
                    Ok(results) => Msg::Checked(results),
                    Err(e) => Msg::CheckFailed(format!("check: {}", e.into_text())),
                });
            }
            Req::LoadSession(id) => {
                let got = self
                    .json::<MineSessionDetail>(
                        self.get(&format!("/api/mine/sessions/{}", enc(&id))),
                    )
                    .await;
                self.out.send(match got {
                    Ok(s) if s.session.session_id == id => Msg::Session(Box::new(s)),
                    Ok(_) => Msg::SessionFailed(id, "tbd returned a different session".into()),
                    Err(e) => Msg::SessionFailed(id, e.into_text()),
                });
            }
            Req::LoadEngines => {
                let health = async {
                    if let Ok(health) = self.health().await {
                        self.out.send(Msg::Health(health));
                    }
                };
                tokio::join!(health, self.load_engines());
            }
            Req::Probe(kind) => {
                let post = self
                    .post(&format!("/api/engines/{}/probe", enc(&kind)))
                    .timeout(PROBE_TIMEOUT);
                let got = self.json::<EngineProbeResponse>(post).await;
                self.out.send(match got {
                    Ok(mut answer) => {
                        // The daemon may name the engine it resolved an alias to.
                        answer.kind = kind;
                        Msg::Probed(answer)
                    }
                    Err(e) => Msg::ProbeFailed {
                        kind,
                        error: e.into_text(),
                    },
                });
            }
            Req::LoadCatalog { refresh } => self.load_catalog(refresh).await,
            Req::Scan(_) => self.sessions().await,
            Req::Draft(body) => {
                let session_id = body.session_id.clone();
                let post = self
                    .post("/api/mine/draft")
                    .timeout(DRAFT_TIMEOUT)
                    .json(&body);
                let got = self.json(post).await;
                self.settle(&format!("draft {session_id}"), got, |result| Msg::Drafted {
                    session_id: session_id.clone(),
                    result,
                });
            }
            Req::Search { q, run_id } => {
                let mut path = format!("/api/search?q={}&limit={SEARCH_LIMIT}", enc(&q));
                if let Some(run) = &run_id {
                    path.push_str(&format!("&run_id={}", enc(run)));
                }
                let got = self.json(self.get(&path).timeout(HELLO_TIMEOUT)).await;
                self.out.send(match got {
                    Ok(hits) => Msg::SearchHits { q, run_id, hits },
                    Err(e) => Msg::SearchFailed {
                        q,
                        run_id,
                        error: e.into_text(),
                    },
                });
            }
        }
    }

    /// Offline: fetches are dropped, but a change the user asked for is never lost silently.
    fn reject(&self, req: &Req) {
        const WHY: &str = "tbd is offline";
        self.out.send(match req {
            Req::Cancel(id) => Msg::Failed(format!("cancel {id}: {WHY}")),
            Req::ResumeRun(id) => Msg::Failed(format!("resume {id}: {WHY}")),
            Req::Launch(_) => Msg::Failed(format!("launch: {WHY}")),
            Req::Draft(body) => Msg::Failed(format!("draft {}: {WHY}", body.session_id)),
            Req::Scan(scan) => Msg::ScanFailed(scan.id, WHY.into()),
            Req::CheckTasks { .. } => Msg::CheckFailed(format!("check: {WHY}")),
            Req::Search { q, run_id } => Msg::SearchFailed {
                q: q.clone(),
                run_id: run_id.clone(),
                error: WHY.into(),
            },
            Req::LoadEngines => Msg::EnginesFailed(WHY.into()),
            Req::Probe(kind) => Msg::ProbeFailed {
                kind: kind.clone(),
                error: WHY.into(),
            },
            Req::LoadCatalog { .. } => Msg::CatalogFailed(WHY.into()),
            Req::LoadSession(id) => Msg::SessionFailed(id.clone(), WHY.into()),
            Req::Refresh | Req::LoadRun(_) | Req::LoadTrial(_) => return,
        });
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SseFrame {
    event: String,
    data: String,
}

impl SseFrame {
    /// The self-describing envelope, or a bare payload named by the frame's `event:` field.
    fn decode(&self) -> serde_json::Result<DaemonEvent> {
        let body: Value = serde_json::from_str(&self.data)?;
        let enveloped = body.get("event").is_some_and(Value::is_string);
        serde_json::from_value(if enveloped {
            body
        } else {
            json!({ "event": self.event, "data": body })
        })
    }
}

/// An incremental `text/event-stream` parser: feed it bytes cut anywhere.
#[derive(Debug, Default)]
struct SseParser {
    line: Vec<u8>,
    /// The last byte was a `\r`, so a `\n` next belongs to the same line ending.
    after_cr: bool,
    event: String,
    data: Option<String>,
}

impl SseParser {
    fn feed(&mut self, mut bytes: &[u8]) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if bytes.is_empty() {
            return frames;
        }
        if std::mem::take(&mut self.after_cr) {
            bytes = bytes.strip_prefix(b"\n").unwrap_or(bytes);
        }
        while let Some(end) = bytes.iter().position(|b| matches!(b, b'\n' | b'\r')) {
            self.line.extend_from_slice(&bytes[..end]);
            let cr = bytes[end] == b'\r';
            bytes = &bytes[end + 1..];
            if cr {
                self.after_cr = bytes.is_empty();
                bytes = bytes.strip_prefix(b"\n").unwrap_or(bytes);
            }
            let line = std::mem::take(&mut self.line);
            frames.extend(self.end_line(&String::from_utf8_lossy(&line)));
        }
        self.line.extend_from_slice(bytes);
        frames
    }

    fn end_line(&mut self, line: &str) -> Option<SseFrame> {
        if line.is_empty() {
            let event = std::mem::take(&mut self.event);
            return self.data.take().map(|data| SseFrame { event, data });
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => value.clone_into(&mut self.event),
            "data" => match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_owned()),
            },
            // Comments have an empty field name; `id` and `retry` mean nothing here.
            _ => {}
        }
        None
    }
}

/// Folds one daemon message into the app.
pub fn apply(app: &mut App, msg: Msg, tx: &mut Tx) {
    // Failed reconnects must not advance the last known snapshot or live trial clocks.
    if !matches!(msg, Msg::Offline { .. }) && (!app.offline() || matches!(msg, Msg::Online(_))) {
        app.data.now_unix = Utc::now().timestamp();
    }
    match msg {
        Msg::Online(health) => online(app, health),
        Msg::Offline {
            attempt,
            error,
            retry_secs,
        } => {
            app.conn = Conn::Offline {
                attempt,
                error,
                retry_secs,
            };
            trajectory::find::offline(app);
        }
        Msg::Runs(summaries) => {
            reshape(app, |data| {
                // Oldest first: each new run goes in front of the last.
                for s in summaries.iter().rev() {
                    upsert_summary(data, s);
                }
            });
            // The newest runs arrive with the snapshot; an older one on screen needs asking for.
            if app.runs.run >= EAGER_RUNS
                && let Some(run) = app.data.runs.get(app.runs.run)
            {
                app.send(Req::LoadRun(run.id.clone()));
            }
        }
        Msg::SnapshotDone => {
            let before = open_trial_id(app).cloned();
            app.finish_initial_selection();
            if open_trial_id(app) != before.as_ref() {
                load_open_trial(app);
            }
            // Joining a running sweep mid-step: the next SSE event may be minutes away.
            for trial in app.data.runs.iter().flat_map(|r| &r.trials) {
                if trial.live()
                    && !trial.steps_loaded
                    && open_trial_id(app) != Some(&trial.rec.trial_id)
                {
                    app.send(Req::LoadTrial(trial.rec.trial_id.clone()));
                }
            }
        }
        Msg::Run(detail, trials) => {
            reshape(app, |data| fold_run(data, *detail, trials));
            trajectory::on_run(app, tx);
            trajectory::find::arrived(app, tx);
        }
        Msg::Trajectory { trial_id, steps } => {
            if let Some(t) = trial_mut(&mut app.data, &trial_id) {
                let last = steps.last().map_or(0, |s| s.step_id);
                let mut streamed = std::mem::replace(&mut t.steps, steps);
                // The stream may have filled the newest step in further than the file had it.
                if let Some(at) = streamed.iter().position(|s| s.step_id == last)
                    && let Some(tail) = t.steps.last_mut()
                    && crate::data::step_weight(&streamed[at]) > crate::data::step_weight(tail)
                {
                    *tail = streamed.remove(at);
                }
                // Steps that streamed in while the fetch was in flight.
                t.steps
                    .extend(streamed.into_iter().filter(|s| s.step_id > last));
                if t.live() {
                    if t.rec.status == TrialStatus::Preparing && !t.steps.is_empty() {
                        t.rec.status = TrialStatus::RunningAgent;
                    }
                    t.fold_step_metrics();
                }
                t.steps_loaded = true;
            }
            trajectory::find::arrived(app, tx);
        }
        Msg::TrialDiff { trial_id, diff } => {
            if let Some(t) = trial_mut(&mut app.data, &trial_id) {
                t.diff = diff;
            }
        }
        Msg::VerifierLog { trial_id, log } => {
            if let Some(t) = trial_mut(&mut app.data, &trial_id) {
                t.verifier_log = log;
            }
        }
        Msg::AgentLog { trial_id, log } => {
            // A live attempt's stream may already be past where the file was when it was read.
            if let Some(t) = trial_mut(&mut app.data, &trial_id)
                && (!t.live() || log.len() >= t.agent_log.len())
            {
                t.agent_log = log;
            }
        }
        Msg::Tasks(resp) => {
            let old = std::mem::take(&mut app.data.tasks);
            app.data.tasks = resp
                .tasks
                .into_iter()
                .map(|spec| {
                    let known = old.iter().find(|t| t.id == spec.id);
                    task_info(spec, known)
                })
                .collect();
        }
        Msg::Checked(results) => {
            let now = app.data.now_unix;
            // The studio only dispatches one audit at a time. A renamed task may
            // disappear between discovery and the audit and produce no row.
            if let Some(pending) = app.data.tasks.iter_mut().find(|t| t.checking)
                && !results.iter().any(|r| r.task_id == pending.id)
            {
                pending.checking = false;
                app.toast(Toast::danger("No check result for the selected task"), tx);
            }
            for r in results {
                if let Some(issue) = r.validation.errors.first() {
                    app.toast(
                        Toast::danger(format!("{}: {}", r.task_id, issue.message)),
                        tx,
                    );
                }
                let Some(t) = app.data.tasks.iter_mut().find(|t| t.id == r.task_id) else {
                    continue;
                };
                if !r.validation.errors.is_empty() {
                    // A partial/error report must never look like a successful audit.
                    t.checking = false;
                    continue;
                }
                // A check of one kind says nothing about the other.
                t.oracle = r.oracle_reward.or(t.oracle);
                t.noop = r.noop_reward.or(t.noop);
                if !r.mutant_rewards.is_empty() {
                    let dead = r.mutant_rewards.values().filter(|v| **v == 0.0).count();
                    t.mutants = (count(dead), count(r.mutant_rewards.len()));
                }
                let engines = &r.validation.supported_engines;
                if !engines.is_empty() {
                    t.engines = engines.iter().map(|e| e.as_str().to_owned()).collect();
                }
                t.checked_unix = Some(now);
                t.checking = false;
            }
        }
        Msg::CheckFailed(error) => {
            for t in &mut app.data.tasks {
                t.checking = false;
            }
            app.toast(Toast::danger(error), tx);
        }
        Msg::ScanFailed(id, error) => {
            if app.tasks.scan_id == id {
                app.tasks.scanning = false;
                app.toast(Toast::danger(format!("Scan failed: {error}")), tx);
            }
        }
        Msg::Sessions(id, summaries) => {
            if app.tasks.scan_id != id {
                return;
            }
            app.tasks.scanning = false;
            let mut old = std::mem::take(&mut app.data.sessions);
            for mut summary in summaries {
                summary.score /= 100.0;
                let at = old
                    .iter()
                    .position(|s| s.summary.session_id == summary.session_id);
                let mut s = at.map(|i| old.remove(i)).unwrap_or_default();
                set_summary(&mut s, summary);
                s.drafted = app.tasks.drafted.get(&s.summary.session_id).cloned();
                app.data.sessions.push(s);
            }
            app.tasks.details.retain(|id, state| {
                matches!(state, MineLoad::Loading)
                    || app
                        .data
                        .sessions
                        .iter()
                        .any(|s| s.summary.session_id == *id)
            });
        }
        Msg::Session(detail) => {
            let id = detail.session.session_id;
            let Some(s) = session_mut(&mut app.data, &id) else {
                app.tasks.details.remove(&id);
                return;
            };
            app.tasks.details.insert(
                id,
                MineLoad::Loaded {
                    retries: detail.session.retries,
                    tools: detail.session.tool_calls,
                },
            );
            s.errors = detail.errors;
            s.diffs = detail.diffs;
            s.draft = detail.draft_preview.unwrap_or_default();
        }
        Msg::SessionFailed(id, error) => {
            if app.data.sessions.iter().any(|s| s.summary.session_id == id) {
                app.tasks.details.insert(id, MineLoad::Failed(error));
            } else {
                app.tasks.details.remove(&id);
            }
        }
        Msg::Drafted { session_id, result } => {
            let dir = result.task_dir.display().to_string();
            if let Some(s) = session_mut(&mut app.data, &session_id) {
                s.drafted = Some(dir.clone());
            }
            app.tasks.drafted.insert(session_id, dir.clone());
            let toast = match result.warnings.len() {
                0 => Toast::success("Task drafted").description(dir),
                1 => Toast::warning("Task drafted, 1 warning").description(dir),
                n => Toast::warning(format!("Task drafted, {n} warnings")).description(dir),
            };
            app.toast(toast, tx);
        }
        Msg::Health(health) => fold_health(&mut app.data, &health),
        Msg::Engines(body) => {
            fold_engines(&mut app.data, &body);
            app.engines.answered(app.now);
        }
        Msg::EnginesFailed(error) => {
            app.data.engines.fault = Some(error);
            app.engines.answered(app.now);
        }
        Msg::Probed(answer) => {
            let probes = &mut app.data.engines.probes;
            probes.insert(answer.kind.clone(), Probe::Done(answer));
        }
        Msg::ProbeFailed { kind, error } => {
            let probes = &mut app.data.engines.probes;
            probes.insert(kind, Probe::Unreached(error));
        }
        Msg::Catalog(body) => {
            app.new_run.adopt(*body, &app.settings.defaults);
        }
        Msg::CatalogFailed(error) => {
            // An older daemon has none: the sheet keeps offering what run history implies.
            tracing::debug!(error, "no catalogue from tbd");
            app.new_run.catalog.loading = false;
            app.new_run.catalog.fault = Some(error);
            app.new_run.backfill(&app.data);
        }
        Msg::Launched(id) => {
            if !id.is_empty() {
                // The HTTP acknowledgement and run.started can arrive in either order.
                reshape(app, |data| {
                    run_or_insert(data, &id, data.now_unix);
                });
                if let Some(index) = app.data.run_index(&id) {
                    app.reveal_run(index);
                    tx.scroll_into_view_in("rail-scroll", format!("run-{id}"));
                }
            }
            app.toast(Toast::success(format!("Launched {id}")), tx);
            app.send(Req::LoadRun(id));
        }
        Msg::SearchHits { q, run_id, hits } => {
            trajectory::find::answer(app, Ask { q, run_id }, Ok(hits));
        }
        Msg::SearchFailed { q, run_id, error } => {
            trajectory::find::answer(app, Ask { q, run_id }, Err(error));
        }
        Msg::Event(ev) => on_event(app, *ev, tx),
        Msg::Failed(error) => app.toast(Toast::danger(error), tx),
    }
}

fn fold_health(data: &mut Dataset, health: &HealthResponse) {
    let e = &mut data.engines;
    e.version.clone_from(&health.version);
    e.uptime_secs = health.uptime_secs;
    e.active_runs = health.active_runs;
    e.db = health.db.clone();
    for pool in &health.pools {
        set_pool(data, pool);
    }
}

fn online(app: &mut App, health: HealthResponse) {
    if let Some(interval) = app.bridge.as_mut().and_then(|b| b.initial_interval.take()) {
        app.engines.initial_interval(interval);
    }
    fold_health(&mut app.data, &health);
    app.conn = Conn::Online {
        version: health.version,
    };
    // Whatever a live attempt did while nobody was listening has to be fetched again.
    for t in app.data.runs.iter_mut().flat_map(|r| &mut r.trials) {
        t.steps_loaded &= !t.live();
    }
    load_open_trial(app);
    trajectory::find::sync(app);
}

fn on_event(app: &mut App, ev: DaemonEvent, tx: &mut Tx) {
    match ev {
        DaemonEvent::RunStarted(s) | DaemonEvent::RunUpdated(s) => {
            // A resumed run reuses trial IDs, but the daemon reset its non-passing trials.
            let reload = app
                .data
                .run_index(&s.run_id)
                .is_none_or(|i| app.data.runs[i].status.is_terminal() && !s.status.is_terminal());
            reshape(app, |data| {
                upsert_summary(data, &s);
            });
            if reload {
                app.send(Req::LoadRun(s.run_id));
            }
        }
        DaemonEvent::RunFinished(s) => {
            reshape(app, |data| {
                upsert_summary(data, &s);
            });
            let score = format!("{}/{}", s.passed, s.total);
            app.toast(
                match s.status {
                    RunStatus::Failed => Toast::danger(format!("{} failed {score}", s.run_id)),
                    RunStatus::Cancelled => Toast::new(format!("{} cancelled {score}", s.run_id)),
                    _ => Toast::new(format!("{} finished {score}", s.run_id)),
                },
                tx,
            );
            app.send(Req::LoadRun(s.run_id));
        }
        DaemonEvent::TrialStarted(rec) => on_trial(app, *rec),
        DaemonEvent::TrialFinished(rec) => {
            let id = rec.trial_id.clone();
            on_trial(app, *rec);
            // The diff and the verifier's last word only exist now.
            if open_trial_id(app) == Some(&id) {
                app.send(Req::LoadTrial(id));
            }
        }
        DaemonEvent::TrialStep {
            run_id,
            trial_id,
            step,
        } => {
            let Some(at) = locate(&app.data, &run_id, &trial_id) else {
                return;
            };
            let trial = &mut app.data.runs[at.0].trials[at.1];
            // A harness opens a step empty and fills it in under the same id: reasoning, calls,
            // output, then what it cost. Each event is the whole step so far and replaces the last.
            match trial.steps.iter().rposition(|s| s.step_id <= step.step_id) {
                Some(i) if trial.steps[i].step_id == step.step_id => trial.steps[i] = *step,
                after => trial.steps.insert(after.map_or(0, |i| i + 1), *step),
            }
            // A step is proof the agent is running, whatever the record last said.
            if matches!(
                trial.rec.status,
                TrialStatus::Queued | TrialStatus::Preparing
            ) {
                trial.rec.status = TrialStatus::RunningAgent;
            }
            if trial.live() {
                trial.fold_step_metrics();
            }
            if app.traj.trial == Some(at) {
                trajectory::on_stream(app, tx);
            }
        }
        DaemonEvent::TrialLog {
            run_id,
            trial_id,
            stream,
            line,
        } => {
            let Some(at) = locate(&app.data, &run_id, &trial_id) else {
                return;
            };
            let trial = &mut app.data.runs[at.0].trials[at.1];
            match stream {
                LogStream::Verifier => {
                    let log = &mut trial.verifier_log;
                    if !log.is_empty() && !log.ends_with('\n') {
                        log.push('\n');
                    }
                    log.push_str(&line);
                }
                LogStream::Agent => trial.push_agent_log(&line),
            }
            if app.traj.trial == Some(at) {
                trajectory::on_log(app, tx);
            }
        }
        DaemonEvent::PoolUpdated(stats) => set_pool(&mut app.data, &stats),
    }
}

/// A trial record from the stream. A run with no trials yet was never fetched, so fetch it.
fn on_trial(app: &mut App, rec: TrialRecord) {
    let run_id = rec.run_id.clone();
    let unfetched = app
        .data
        .run_index(&run_id)
        .is_none_or(|i| app.data.runs[i].trials.is_empty());
    reshape(app, |data| {
        let now = data.now_unix;
        let i = run_or_insert(data, &rec.run_id, now);
        let trials = &mut data.runs[i].trials;
        match trials.iter_mut().find(|t| t.rec.trial_id == rec.trial_id) {
            Some(t) => {
                let old = std::mem::take(t);
                *t = carry(old, rec);
            }
            None => trials.push(carry(Trial::default(), rec)),
        }
    });
    if unfetched {
        app.send(Req::LoadRun(run_id));
    }
}

/// Changes the runs while every selection stays on the run or trial it was on: selections are
/// positions, and a new run at the top moves them all.
fn reshape(app: &mut App, change: impl FnOnce(&mut Dataset)) {
    let id_at = |i: usize| app.data.runs.get(i).map(|r| r.id.clone());
    let (run, a, b) = (id_at(app.runs.run), id_at(app.diff.a), id_at(app.diff.b));
    let trial = open_trial_id(app).cloned();

    change(&mut app.data);
    app.data
        .runs
        .sort_by_key(|r| std::cmp::Reverse(r.started_unix));

    let find = |id: Option<String>| id.and_then(|id| app.data.run_index(&id));
    let (run, a, b) = (find(run), find(a), find(b));
    app.runs.run = run.unwrap_or(app.runs.run);
    app.diff.a = a.unwrap_or(app.diff.a);
    app.diff.b = b.unwrap_or(app.diff.b);
    app.traj.trial = trial.as_ref().and_then(|id| locate_any(&app.data, id));
    app.settle();
    // `settle` may open on a trial nobody has pressed, whose steps nobody has asked for.
    if open_trial_id(app) != trial.as_ref() {
        load_open_trial(app);
    }
}

fn open_trial(app: &App) -> Option<&Trial> {
    let (run, trial) = app.traj.trial?;
    app.data.runs.get(run)?.trials.get(trial)
}

fn open_trial_id(app: &App) -> Option<&String> {
    open_trial(app).map(|t| &t.rec.trial_id)
}

fn load_open_trial(app: &App) {
    if let Some(t) = open_trial(app).filter(|t| !t.steps_loaded) {
        app.send(Req::LoadTrial(t.rec.trial_id.clone()));
    }
}

fn locate(data: &Dataset, run_id: &str, trial_id: &str) -> Option<(usize, usize)> {
    let run = data.run_index(run_id)?;
    let trials = &data.runs[run].trials;
    let trial = trials.iter().position(|t| t.rec.trial_id == trial_id)?;
    Some((run, trial))
}

pub fn locate_any(data: &Dataset, trial_id: &str) -> Option<(usize, usize)> {
    data.runs.iter().enumerate().find_map(|(i, r)| {
        let t = r.trials.iter().position(|t| t.rec.trial_id == trial_id)?;
        Some((i, t))
    })
}

fn trial_mut<'a>(data: &'a mut Dataset, trial_id: &str) -> Option<&'a mut Trial> {
    let (run, trial) = locate_any(data, trial_id)?;
    data.runs.get_mut(run)?.trials.get_mut(trial)
}

fn unix(at: Option<&str>) -> Option<i64> {
    let at = DateTime::parse_from_rfc3339(at?).ok()?;
    Some(at.timestamp())
}

/// When a run started. One still waiting to is the newest thing there is, so it counts as `now`;
/// one that ended without saying when it began falls back to when it ended.
fn started(s: &RunSummary, now: i64) -> i64 {
    unix(s.started_at.as_deref())
        .or_else(|| unix(s.ended_at.as_deref()))
        .unwrap_or(if s.status.is_terminal() { 0 } else { now })
}

/// The run's position, adding an empty one at the front if it is new.
fn run_or_insert(data: &mut Dataset, id: &str, started_unix: i64) -> usize {
    data.run_index(id).unwrap_or_else(|| {
        let run = Run {
            id: id.to_owned(),
            name: id.to_owned(),
            started_unix,
            ..Run::default()
        };
        data.runs.insert(0, run);
        0
    })
}

fn upsert_summary(data: &mut Dataset, s: &RunSummary) -> usize {
    let at = started(s, data.now_unix);
    let i = run_or_insert(data, &s.run_id, at);
    let run = &mut data.runs[i];
    if !s.name.is_empty() {
        run.name.clone_from(&s.name);
    }
    run.status = s.status;
    run.archived_passes = s.passed;
    run.tags.clone_from(&s.tags);
    if s.started_at.is_some() {
        run.started_unix = at;
    }
    i
}

fn fold_run(data: &mut Dataset, detail: RunDetail, trials: Vec<TrialRecord>) {
    let RunDetail {
        run: rec, stats, ..
    } = detail;
    let spec = rec.spec;
    let command = crate::picker::NewRun::replay(&spec);
    let i = upsert_summary(
        data,
        &RunSummary {
            run_id: rec.run_id,
            name: spec.name,
            status: rec.status,
            tags: spec.tags,
            started_at: rec.started_at,
            ended_at: rec.ended_at,
            passed: stats.passed,
            ..RunSummary::default()
        },
    );
    let run = &mut data.runs[i];
    run.command = Some(command);
    run.duration_ms = (stats.duration_ms > 0).then_some(stats.duration_ms);
    let first = |v: Vec<String>, field: fn(&TrialRecord) -> &str| {
        v.into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| trials.first().map(field).unwrap_or_default().to_owned())
    };
    run.model = first(spec.models, |t| &t.model);
    run.harness = first(spec.harnesses, |t| &t.harness);
    run.mod_name = first(spec.mods, |t| &t.mod_name);
    run.engine = if spec.engine.is_empty() {
        trials
            .first()
            .map(|t| t.engine_kind.clone())
            .unwrap_or_default()
    } else {
        spec.engine
    };
    run.k = spec.k;
    run.git_sha = rec.git_sha.unwrap_or_default();
    let mut old = std::mem::take(&mut run.trials);
    run.trials = trials
        .into_iter()
        .map(|rec| {
            let known = old.iter_mut().find(|t| t.rec.trial_id == rec.trial_id);
            match known.map(std::mem::take) {
                // The stream already said how this attempt ended; the fetch was overtaken.
                Some(t)
                    if t.scored()
                        && !rec.status.is_terminal()
                        && t.rec.started_at == rec.started_at =>
                {
                    t
                }
                known => carry(known.unwrap_or_default(), rec),
            }
        })
        .collect();
}

/// Gives a trial its new record, keeping what was fetched unless this is a fresh attempt.
fn carry(old: Trial, rec: TrialRecord) -> Trial {
    let restarted = match (&old.rec.started_at, &rec.started_at) {
        (Some(a), Some(b)) => a != b,
        _ => old.rec.status.is_terminal() && !rec.status.is_terminal(),
    } && old.rec.status != TrialStatus::Queued;
    if restarted {
        return Trial {
            rec,
            ..Trial::default()
        };
    }
    let mut rec = rec;
    // The stream runs ahead of a fetched record: a live attempt keeps the furthest phase and the
    // most spend either has said, until the daemon's final word.
    if old.live() && !rec.status.is_terminal() {
        if phase(old.rec.status) > phase(rec.status) {
            rec.status = old.rec.status;
        }
        rec.tokens_in = rec.tokens_in.max(old.rec.tokens_in);
        rec.tokens_out = rec.tokens_out.max(old.rec.tokens_out);
        rec.tokens_cache_read = rec.tokens_cache_read.max(old.rec.tokens_cache_read);
        rec.cost_usd = rec.cost_usd.max(old.rec.cost_usd);
    }
    // A live preview has no final verifier log or diff. Fetch both when opened after grading.
    let steps_loaded = old.steps_loaded && !(old.live() && rec.status.is_terminal());
    Trial {
        rec,
        steps_loaded,
        ..old
    }
}

/// How far along a live attempt is.
fn phase(status: TrialStatus) -> u8 {
    match status {
        TrialStatus::Preparing => 1,
        TrialStatus::RunningAgent => 2,
        TrialStatus::Grading => 3,
        _ => 0,
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn task_info(spec: TaskSpec, known: Option<&TaskInfo>) -> TaskInfo {
    let suite = spec
        .path
        .parent()
        .and_then(|p| p.file_name())
        .map_or_else(|| "other".into(), |n| n.to_string_lossy().into_owned());
    let gates = spec.config.effective_grader().perf_gates;
    let mut info = TaskInfo {
        id: spec.id,
        suite,
        description: spec.description,
        tags: spec.tags,
        difficulty: spec.difficulty.unwrap_or_default(),
        timeout_secs: spec.config.agent.timeout_sec.unwrap_or(0.0) as u64,
        instruction: spec.instruction,
        gates: gates
            .into_iter()
            .map(|g| g.name.unwrap_or(g.metric))
            .collect(),
        mutants: (0, count(spec.config.mutants.len())),
        ..TaskInfo::default()
    };
    if let Some(t) = known {
        info.engines.clone_from(&t.engines);
        info.oracle = t.oracle;
        info.noop = t.noop;
        info.checked_unix = t.checked_unix;
        info.checking = t.checking;
        if t.checked_unix.is_some() {
            info.mutants = t.mutants;
        }
    }
    info
}

fn set_summary(s: &mut MineSession, summary: MineSessionSummary) {
    // The wire has no domain of its own; the miner lists domains first, then `subagents`.
    let domain = summary.tags.first().filter(|t| *t != "subagents");
    s.domain = domain.cloned().unwrap_or_default();
    s.summary = summary;
}

fn session_mut<'a>(data: &'a mut Dataset, id: &str) -> Option<&'a mut MineSession> {
    data.sessions
        .iter_mut()
        .find(|s| s.summary.session_id == id)
}

/// The frozen core of `/api/engines`, then whatever telemetry came with it. A body whose core
/// does not parse leaves the last good one in place.
pub fn fold_engines(data: &mut Dataset, body: &Value) {
    match EngineStatusResponse::deserialize(body) {
        Ok(core) => {
            fold_core(data, core);
            data.engines.fault = None;
        }
        Err(e) => {
            tracing::warn!(error = %e, "unexpected /api/engines answer");
            data.engines.fault = Some(brief(&format!("unexpected response: {e}")));
        }
    }
    data.engines.polled = true;
    fold_telemetry(&mut data.engines, body);
}

fn fold_core(data: &mut Dataset, core: EngineStatusResponse) {
    data.engines.rows.clear();
    for e in core.engines {
        if let Some(mut pool) = e.pool {
            pool.engine.clone_from(&e.kind);
            set_pool(data, &pool);
        }
        data.engines.rows.push(EngineRow {
            configured: e.configured
                && !legacy_unconfigured(&e.kind, e.available, e.error.as_deref()),
            kind: e.kind,
            available: e.available,
            note: e.error.unwrap_or_default(),
            active: e.active,
            p50_ms: Reading::Absent,
            p99_ms: Reading::Absent,
        });
    }
    // What can be used leads; what was never set up follows, each in the daemon's order.
    data.engines
        .rows
        .sort_by_key(|r| !r.configured && !r.available);
    data.engines.tigris_healthy = core.tigris_healthy;
    data.engines.pending_uploads = core.pending_uploads;
}

/// A daemon from before `configured` reports an optional backend nobody set up as an error.
/// Only the missing defaults mean that: an unreachable host or a broken plugin is a fault.
fn legacy_unconfigured(kind: &str, available: bool, error: Option<&str>) -> bool {
    let error = error.unwrap_or_default().trim();
    let error = error.rfind(" (os error ").map_or(error, |at| &error[..at]);
    !available
        && matches!(
            (kind, error),
            ("ssh", "invalid SSH host \"\"")
                | (
                    "plugin",
                    "could not start plugin tb-engine-plugin: No such file or directory"
                )
        )
}

/// Everything under `telemetry`: additive, so a field that is missing or of the wrong type is
/// absent and nothing else is affected.
fn fold_telemetry(e: &mut Engines, body: &Value) {
    let t = body.get("telemetry").unwrap_or(&Value::Null);
    let at = |path: &str| t.pointer(path);
    e.telemetry = t.is_object();
    e.events_per_sec = reading(at("/events_per_sec"), figure);
    e.search_p99_ms = reading(at("/search_p99_ms"), figure);
    // Both maps name only the engines that have run something.
    let by_kind = |map: &str, path: &str| match at(map).filter(|m| m.is_object()) {
        Some(m) => reading(Some(m.pointer(path).unwrap_or(&Value::Null)), figure),
        None => Reading::Absent,
    };
    for row in &mut e.rows {
        row.p50_ms = by_kind("/setup_p50_ms", &format!("/{}", row.kind));
        row.p99_ms = by_kind("/latency", &format!("/{}/setup/p99_ms", row.kind));
    }

    e.oracle_p50_ms = reading(at("/docker/oracle_trial_p50_ms"), figure);
    e.pool_hit_rate = reading(at("/docker/hit_rate"), figure);
    let count = |path| at(path).and_then(Value::as_u64);
    e.pool_checkouts = match (count("/docker/hits"), count("/docker/misses")) {
        (Some(hits), Some(misses)) => (hits, hits.saturating_add(misses)).into(),
        _ => Reading::Absent,
    };
    // Room in the pool until this says a container is on its way.
    let booting = count("/docker/booting").unwrap_or(0);
    let room = e.pool.iter_mut().filter(|s| **s == Slot::Empty);
    for slot in room.take(usize::try_from(booting).unwrap_or(usize::MAX)) {
        *slot = Slot::Booting;
    }

    e.ns_isolated = reading(at("/local_ns/namespaces"), Value::as_bool);
    e.ns_reflink = at("/local_ns/reflink").and_then(Value::as_bool);
    e.ns_filesystem = reading(at("/local_ns/filesystem"), words);
    e.ns_base = reading(at("/local_ns/base"), words);
    e.ns_snapshots = reading(at("/local_ns/snapshots"), Value::as_u64);
    e.ns_free_bytes = reading(at("/local_ns/free_bytes"), Value::as_u64);
    e.ns_spawn_p50_ms = reading(at("/local_ns/spawn_p50_ms"), figure);

    e.sandboxes = list(at("/modal/in_flight"), sandbox);
    e.tigris_configured = at("/storage/configured").and_then(Value::as_bool);
    e.tigris_bucket = reading(at("/storage/bucket"), words);
    e.synced_bytes = reading(at("/storage/synced_bytes"), Value::as_u64);
    e.layers = list(at("/layers"), layer);
}

/// `null` is the daemon saying it has not measured one yet.
fn reading<T>(v: Option<&Value>, read: impl FnOnce(&Value) -> Option<T>) -> Reading<T> {
    match v {
        Some(Value::Null) => Reading::Pending,
        Some(v) => read(v).map_or(Reading::Absent, Reading::Taken),
        None => Reading::Absent,
    }
}

fn figure(v: &Value) -> Option<f32> {
    let v = v.as_f64()? as f32;
    (v.is_finite() && v >= 0.0).then_some(v)
}

fn words(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Entries that do not read are dropped; something that is no list at all is absent.
fn list<T>(v: Option<&Value>, read: impl Fn(&Value) -> Option<T>) -> Option<Vec<T>> {
    Some(v?.as_array()?.iter().filter_map(read).collect())
}

fn sandbox(v: &Value) -> Option<Sandbox> {
    let word = |key: &str| v.get(key).and_then(words);
    Some(Sandbox {
        id: word("trial_id")?,
        task: word("task_id").unwrap_or_default(),
        age_secs: v.get("age_secs").and_then(Value::as_u64),
    })
}

fn layer(v: &Value) -> Option<Layer> {
    let word = |key: &str| v.get(key).and_then(words);
    let when = |key: &str| unix(v.get(key).and_then(Value::as_str));
    Some(Layer {
        harness: word("harness")?,
        version: word("version")?,
        digest: word("digest").unwrap_or_default(),
        bytes: v.get("disk_bytes").and_then(Value::as_u64),
        hits: v.get("hits").and_then(Value::as_u64),
        used_unix: when("last_used"),
        in_use: v.get("in_use").and_then(Value::as_bool).unwrap_or(false),
        built_unix: when("built_at"),
    })
}

/// The cockpit draws one pool, Docker's. `capacity` bounds the warm containers alone; those
/// checked out come on top.
fn set_pool(data: &mut Dataset, stats: &PoolStats) {
    if stats.engine != "docker" {
        return;
    }
    let busy = stats.busy.min(POOL_CAP);
    let idle = stats.idle.min(POOL_CAP - busy);
    let empty = stats
        .capacity
        .saturating_sub(stats.idle)
        .min(POOL_CAP - busy - idle);
    data.engines.pool = [(Slot::Busy, busy), (Slot::Idle, idle), (Slot::Empty, empty)]
        .into_iter()
        .flat_map(|(slot, n)| std::iter::repeat_n(slot, n as usize))
        .collect();
    let docker = data.engines.rows.iter_mut().find(|r| r.kind == "docker");
    if let Some(row) = docker {
        row.active = stats.busy;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use tb_core::{EngineStatus, RunRecord, StepKind};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::app::Launch;

    const T0: &str = "2026-07-01T10:00:00Z";
    const T1: &str = "2026-07-01T11:00:00Z";

    fn summary(id: &str, at: &str, status: RunStatus) -> RunSummary {
        RunSummary {
            run_id: id.into(),
            name: format!("name {id}"),
            status,
            started_at: Some(at.into()),
            total: 17,
            passed: 14,
            ..Default::default()
        }
    }

    fn record(run: &str, id: &str, status: TrialStatus) -> TrialRecord {
        TrialRecord {
            trial_id: id.into(),
            run_id: run.into(),
            task_id: format!("task-{id}"),
            started_at: Some(T0.into()),
            status,
            ..Default::default()
        }
    }

    fn step(id: u64) -> AtifStep {
        AtifStep::new(id, StepKind::Assistant, format!("step {id}"))
    }

    fn step_event(run: &str, trial: &str, id: u64) -> Msg {
        event(DaemonEvent::TrialStep {
            run_id: run.into(),
            trial_id: trial.into(),
            step: Box::new(step(id)),
        })
    }

    fn event(ev: DaemonEvent) -> Msg {
        Msg::Event(Box::new(ev))
    }

    fn detail(id: &str, at: &str, status: RunStatus) -> Box<RunDetail> {
        Box::new(RunDetail {
            run: RunRecord {
                run_id: id.into(),
                spec: RunSpec {
                    models: vec!["m1".into(), "m2".into()],
                    harnesses: vec!["opencode".into()],
                    engine: "docker".into(),
                    k: 3,
                    ..Default::default()
                },
                status,
                started_at: Some(at.into()),
                git_sha: Some("abc123".into()),
                ..Default::default()
            },
            ..Default::default()
        })
    }

    fn app() -> App {
        App::with(Launch::default())
    }

    fn fold(app: &mut App, msgs: impl IntoIterator<Item = Msg>) {
        let mut tx = Tx::default();
        for msg in msgs {
            apply(app, msg, &mut tx);
        }
    }

    fn step_ids(app: &App, trial: &str) -> Vec<u64> {
        let (r, t) = locate_any(&app.data, trial).unwrap();
        let steps = &app.data.runs[r].trials[t].steps;
        steps.iter().map(|s| s.step_id).collect()
    }

    // --- SSE -----------------------------------------------------------------------------

    #[test]
    fn sse_frames_survive_any_split() {
        let text = ": hello\r\n\r\nevent: a\r\ndata: one\r\ndata: tw\u{f6}\r\nid: 7\r\n\r\n\
                    event:b\ndata:{\"x\": 1}\n\n:ping\n\nevent: dropped\n\ndata\n\ndata: cr\r\revent: half\ndata: x";
        let frame = |event: &str, data: &str| SseFrame {
            event: event.into(),
            data: data.into(),
        };
        let want = [
            frame("a", "one\ntw\u{f6}"),
            frame("b", "{\"x\": 1}"),
            frame("", ""),
            frame("", "cr"),
        ];
        let bytes = text.as_bytes();
        for i in 0..=bytes.len() {
            for j in i..=bytes.len() {
                let mut p = SseParser::default();
                let mut got = p.feed(&bytes[..i]);
                got.extend(p.feed(&bytes[i..j]));
                got.extend(p.feed(&bytes[j..]));
                assert_eq!(got, want, "split at {i}, {j}");
            }
        }
        let mut p = SseParser::default();
        let got: Vec<_> = bytes.iter().flat_map(|b| p.feed(&[*b])).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn every_event_decodes_enveloped_and_bare() {
        for ev in [
            DaemonEvent::RunStarted(Default::default()),
            DaemonEvent::RunUpdated(Default::default()),
            DaemonEvent::RunFinished(Default::default()),
            DaemonEvent::TrialStarted(Default::default()),
            DaemonEvent::TrialStep {
                run_id: "r".into(),
                trial_id: "t".into(),
                step: Box::new(step(1)),
            },
            DaemonEvent::TrialLog {
                run_id: "r".into(),
                trial_id: "t".into(),
                stream: LogStream::Verifier,
                line: "ok".into(),
            },
            DaemonEvent::TrialFinished(Default::default()),
            DaemonEvent::PoolUpdated(Default::default()),
        ] {
            let name = ev.event_name();
            let envelope = serde_json::to_value(&ev).unwrap();
            for body in [&envelope, &envelope["data"]] {
                let frames = SseParser::default()
                    .feed(format!("event: {name}\ndata: {body}\n\n").as_bytes());
                assert_eq!(frames.len(), 1);
                let got = frames[0].decode().unwrap();
                assert_eq!(serde_json::to_value(&got).unwrap(), envelope);
            }
        }
        let bad = |event: &str, data: &str| SseFrame {
            event: event.into(),
            data: data.into(),
        };
        assert!(bad("run.started", "not json").decode().is_err());
        assert!(bad("run.exploded", "{}").decode().is_err());
        assert!(bad("trial.step", "[]").decode().is_err());
    }

    // --- The bridge against a real socket ------------------------------------------------

    /// Every request line and body the fake daemon saw.
    type Seen = Arc<Mutex<Vec<(String, String)>>>;

    /// A hand-written `tbd`: canned answers, and an event stream that says two things.
    struct Fake {
        seen: Seen,
        rt: tokio::runtime::Runtime,
    }

    impl Fake {
        fn start(listener: std::net::TcpListener, keep_events_open: bool) -> Self {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let seen = Seen::default();
            let log = seen.clone();
            listener.set_nonblocking(true).unwrap();
            rt.spawn(async move {
                let listener = TcpListener::from_std(listener).unwrap();
                while let Ok((sock, _)) = listener.accept().await {
                    tokio::spawn(answer(sock, log.clone(), keep_events_open));
                }
            });
            Self { seen, rt }
        }

        fn saw(&self, line: &str) -> Option<String> {
            let seen = self.seen.lock().unwrap();
            seen.iter().find(|(l, _)| l == line).map(|(_, b)| b.clone())
        }

        fn stop(self) {
            self.rt.shutdown_background();
        }
    }

    async fn answer(mut sock: tokio::net::TcpStream, seen: Seen, keep_events_open: bool) {
        let mut buf = Vec::new();
        let (head, body_at, len) = loop {
            let mut chunk = [0; 4096];
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let len = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, v)| v.trim().parse().unwrap());
                break (head, end + 4, len);
            }
        };
        while buf.len() < body_at + len {
            if sock.read_buf(&mut buf).await.unwrap_or(0) == 0 {
                return;
            }
        }
        let line = head.lines().next().unwrap().replace(" HTTP/1.1", "");
        let body = String::from_utf8_lossy(&buf[body_at..]).into_owned();
        seen.lock().unwrap().push((line.clone(), body));

        if line == "GET /api/events" {
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            let _ = sock.write_all(head.as_bytes()).await;
            let Msg::Event(second) = step_event("r-2", "t-1", 1) else {
                return;
            };
            let first = DaemonEvent::RunStarted(summary("r-2", T1, RunStatus::Running));
            for ev in [first, *second] {
                let data = serde_json::to_string(&ev).unwrap();
                let frame = format!("event: {}\r\ndata: {data}\r\n\r\n", ev.event_name());
                // In two writes, so the client sees a frame cut in half.
                let (a, b) = frame.split_at(frame.len() / 2);
                let _ = sock.write_all(a.as_bytes()).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
                let _ = sock.write_all(b.as_bytes()).await;
            }
            if keep_events_open {
                std::future::pending::<()>().await;
            }
            return;
        }
        let (status, body) = canned(&line);
        let reply = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(reply.as_bytes()).await;
    }

    fn canned(line: &str) -> (&'static str, String) {
        let ok = |v: Value| ("200 OK", v.to_string());
        let to = |v: &dyn erased::Json| ("200 OK", v.text());
        match line {
            "GET /api/health" => to(&HealthResponse {
                version: "2.0.0".into(),
                ..Default::default()
            }),
            "GET /api/runs?limit=200" => to(&vec![summary("r-1", T0, RunStatus::Completed)]),
            "GET /api/runs/r-1" => to(&*detail("r-1", T0, RunStatus::Completed)),
            "GET /api/runs/r-1/trials" => to(&vec![record("r-1", "t/1", TrialStatus::Passed)]),
            "GET /api/tasks" => to(&TasksResponse::default()),
            "GET /api/engines" => to(&EngineStatusResponse::default()),
            "GET /api/mine/sessions?limit=50" => ok(json!([])),
            "GET /api/mine/sessions?limit=200&min_score=62&q=a%20%26b" => ok(json!([])),
            "GET /api/trials/t%2F1/trajectory?offset=0&limit=1000" => to(&TrajectoryResponse {
                steps: vec![step(1), step(2)],
                next_offset: Some(2),
            }),
            "GET /api/trials/t%2F1/trajectory?offset=2&limit=1000" => to(&TrajectoryResponse {
                steps: vec![step(3)],
                next_offset: None,
            }),
            "GET /api/trials/t%2F1/diff" => ("200 OK", "+one".into()),
            "POST /api/runs/r-1/cancel" => {
                ("409 Conflict", r#"{"error":"run already finished"}"#.into())
            }
            "POST /api/runs/r-1/resume" => to(&summary("r-1", T0, RunStatus::Completed)),
            "POST /api/runs" => ok(json!({ "run_id": "r-9" })),
            "POST /api/tasks/check" => ok(json!([])),
            "POST /api/mine/draft" => {
                ok(json!({ "task_dir": "benchmarks/mined/x", "warnings": [] }))
            }
            "GET /api/search?q=a%20%26b&limit=200&run_id=r-1" => ok(json!([])),
            _ => ("404 Not Found", String::new()),
        }
    }

    /// `Serialize` behind a reference, so `canned` can take any wire type.
    mod erased {
        pub trait Json {
            fn text(&self) -> String;
        }
        impl<T: serde::Serialize> Json for T {
            fn text(&self) -> String {
                serde_json::to_string(self).unwrap()
            }
        }
    }

    fn quick() -> Backoff {
        Backoff {
            first: Duration::from_millis(60),
            max: Duration::from_millis(200),
        }
    }

    fn bridge(port: u16, backoff: Backoff) -> (Bridge, Arc<AtomicUsize>) {
        let wakes = Arc::new(AtomicUsize::new(0));
        let count = wakes.clone();
        let waker: Waker = Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let base = format!("http://127.0.0.1:{port}/");
        (Bridge::spawn_with(base, waker, backoff), wakes)
    }

    /// Collects messages until `done` says so.
    fn until(bridge: &Bridge, done: impl Fn(&[Msg]) -> bool) -> Vec<Msg> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got = Vec::new();
        while !done(&got) {
            assert!(Instant::now() < deadline, "timed out with {got:#?}");
            match bridge.try_recv() {
                Some(msg) => got.push(msg),
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        got
    }

    fn has(msgs: &[Msg], f: impl Fn(&Msg) -> bool) -> bool {
        msgs.iter().any(f)
    }

    fn listen() -> (std::net::TcpListener, u16) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        (l, port)
    }

    #[test]
    fn bridge_connects_snapshots_streams_and_answers() {
        let (listener, port) = listen();
        let fake = Fake::start(listener, true);
        let (bridge, wakes) = bridge(port, quick());

        let got = until(&bridge, |m| {
            has(m, |m| matches!(m, Msg::Run(..)))
                && has(m, |m| matches!(m, Msg::SnapshotDone))
                && has(m, |m| matches!(m, Msg::Tasks(_)))
                && has(m, |m| matches!(m, Msg::Engines(_)))
                && has(m, |m| matches!(m, Msg::Sessions(..)))
                && m.iter().filter(|m| matches!(m, Msg::Event(_))).count() == 2
        });
        assert!(matches!(&got[0], Msg::Online(h) if h.version == "2.0.0"));
        assert!(has(
            &got,
            |m| matches!(m, Msg::Runs(r) if r[0].run_id == "r-1")
        ));
        let events: Vec<_> = got
            .iter()
            .filter_map(|m| match m {
                Msg::Event(e) => Some(e.event_name()),
                _ => None,
            })
            .collect();
        assert_eq!(events, ["run.started", "trial.step"]);
        assert!(!has(&got, |m| matches!(
            m,
            Msg::Failed(_) | Msg::Offline { .. }
        )));
        // The wake follows the message, so the last one may still be on its way.
        let deadline = Instant::now() + Duration::from_secs(2);
        while wakes.load(Ordering::SeqCst) < got.len() {
            assert!(
                Instant::now() < deadline,
                "a message arrived without a wake"
            );
            std::thread::yield_now();
        }

        // Pages are followed, ids are escaped, and a log that is not there yet is empty.
        bridge.send(Req::LoadTrial("t/1".into()));
        let got = until(&bridge, |m| m.len() == 4);
        assert!(has(
            &got,
            |m| matches!(m, Msg::Trajectory { steps, .. } if steps.len() == 3)
        ));
        assert!(has(
            &got,
            |m| matches!(m, Msg::AgentLog { log, .. } if log.is_empty())
        ));
        assert!(has(
            &got,
            |m| matches!(m, Msg::TrialDiff { diff, .. } if diff == "+one")
        ));
        assert!(has(
            &got,
            |m| matches!(m, Msg::VerifierLog { log, .. } if log.is_empty())
        ));

        bridge.send(Req::Cancel("r-1".into()));
        let got = until(&bridge, |m| m.len() == 2);
        assert!(
            matches!(&got[0], Msg::Failed(e) if e == "cancel r-1: 409 run already finished"),
            "{got:?}"
        );
        assert!(matches!(&got[1], Msg::Run(..)));

        bridge.send(Req::ResumeRun("r-1".into()));
        let got = until(&bridge, |m| !m.is_empty());
        assert!(matches!(&got[0], Msg::Run(..)));
        assert!(fake.saw("POST /api/runs/r-1/resume").is_some());

        let spec = RunSpec {
            tasks: vec!["@x".into()],
            ..Default::default()
        };
        bridge.send(Req::Launch(Box::new(spec.clone())));
        let got = until(&bridge, |m| m.len() == 1);
        assert!(matches!(&got[0], Msg::Launched(id) if id == "r-9"));
        let sent: RunSpec = serde_json::from_str(&fake.saw("POST /api/runs").unwrap()).unwrap();
        assert_eq!(sent, spec);

        bridge.send(Req::CheckTasks {
            tasks: vec!["a".into()],
            oracle: true,
            noop: false,
            engine: Some("docker".into()),
        });
        assert!(matches!(
            until(&bridge, |m| m.len() == 1)[0],
            Msg::Checked(_)
        ));

        let sent: Value =
            serde_json::from_str(&fake.saw("POST /api/tasks/check").unwrap()).unwrap();
        assert_eq!(sent["engine"], "docker");
        assert_eq!(sent["noop"], false);
        bridge.send(Req::Draft(MineDraftRequest {
            session_id: "s1".into(),
            output_dir: "/tmp/suite".into(),
            name: Some("tiny".into()),
        }));
        let got = until(&bridge, |m| m.len() == 1);
        assert!(matches!(&got[0], Msg::Drafted { session_id, .. } if session_id == "s1"));
        let sent: Value = serde_json::from_str(&fake.saw("POST /api/mine/draft").unwrap()).unwrap();
        assert_eq!(sent["output_dir"], "/tmp/suite");
        assert_eq!(sent["name"], "tiny");

        bridge.send(Req::Scan(Scan {
            id: 4,
            min_score: 0.62,
            limit: 200,
            query: "a &b".into(),
        }));
        assert!(matches!(
            until(&bridge, |m| !m.is_empty())[0],
            Msg::Sessions(4, _)
        ));

        bridge.send(Req::Search {
            q: "a &b".into(),
            run_id: Some("r-1".into()),
        });
        let got = until(&bridge, |m| m.len() == 1);
        assert!(
            matches!(&got[0], Msg::SearchHits { q, .. } if q == "a &b"),
            "{got:?}"
        );

        bridge.send(Req::LoadEngines);
        let got = until(&bridge, |m| m.len() == 2);
        assert!(
            has(&got, |m| matches!(m, Msg::Health(_)))
                && has(&got, |m| matches!(m, Msg::Engines(_)))
        );

        bridge.send(Req::LoadSession("gone".into()));
        let got = until(&bridge, |m| m.len() == 1);
        assert!(
            matches!(&got[0], Msg::SessionFailed(id, e) if id == "gone" && e == "404 not found")
        );

        bridge.send(Req::Refresh);
        until(&bridge, |m| {
            has(m, |m| matches!(m, Msg::Online(_))) && has(m, |m| matches!(m, Msg::Runs(_)))
        });
        fake.stop();
        let got = until(&bridge, |m| has(m, |m| matches!(m, Msg::Offline { .. })));
        assert!(has(&got, |m| matches!(m, Msg::Offline { attempt: 1, .. })));
    }

    #[test]
    fn bridge_reports_offline_then_reconnects() {
        // Held only long enough to learn a port nobody else has.
        let (listener, port) = listen();
        drop(listener);
        let (bridge, _) = bridge(port, quick());
        let got = until(&bridge, |m| !m.is_empty());
        let Msg::Offline {
            attempt: 1,
            error,
            retry_secs,
        } = &got[0]
        else {
            panic!("{got:?}");
        };
        assert_eq!(error, "connection refused");
        assert!(*retry_secs > 0.0 && *retry_secs <= 0.06);

        let fake = Fake::start(
            std::net::TcpListener::bind(("127.0.0.1", port)).unwrap(),
            false,
        );
        // Its stream ends at once, so the count starts over at 1.
        let got = until(&bridge, |m| {
            has(m, |m| matches!(m, Msg::Online(_)))
                && matches!(m.last(), Some(Msg::Offline { .. }))
                && has(m, |m| matches!(m, Msg::Event(_)))
        });
        assert!(
            matches!(got.last(), Some(Msg::Offline { attempt: 1, error, .. }) if error == "event stream closed"),
            "{got:?}"
        );
        fake.stop();
    }

    #[test]
    fn offline_refresh_cuts_the_wait_and_mutations_say_so() {
        let (listener, port) = listen();
        drop(listener);
        let hour = Backoff {
            first: Duration::from_secs(3600),
            max: Duration::from_secs(3600),
        };
        let (bridge, _) = bridge(port, hour);
        until(&bridge, |m| {
            has(m, |m| matches!(m, Msg::Offline { attempt: 1, .. }))
        });

        bridge.send(Req::LoadRun("r".into()));
        bridge.send(Req::Cancel("r".into()));
        bridge.send(Req::ResumeRun("r".into()));
        bridge.send(Req::CheckTasks {
            tasks: vec![],
            oracle: true,
            noop: true,
            engine: None,
        });
        let got = until(&bridge, |m| m.len() == 3);
        assert!(matches!(&got[0], Msg::Failed(e) if e == "cancel r: tbd is offline"));
        assert!(matches!(&got[1], Msg::Failed(e) if e == "resume r: tbd is offline"));
        assert!(matches!(&got[2], Msg::CheckFailed(_)));

        // A poll is always answered, or the workspace would wait on it for good.
        bridge.send(Req::LoadEngines);
        let got = until(&bridge, |m| m.len() == 1);
        assert!(matches!(&got[0], Msg::EnginesFailed(e) if e == "tbd is offline"));

        bridge.send(Req::Refresh);
        let got = until(&bridge, |m| !m.is_empty());
        assert!(
            matches!(&got[0], Msg::Offline { attempt: 2, .. }),
            "{got:?}"
        );
    }

    #[test]
    fn backoff_doubles_to_ten_seconds() {
        let b = Backoff::default();
        let secs: Vec<f64> = (1..=6).map(|n| b.delay(n, 0.0).as_secs_f64()).collect();
        assert_eq!(secs, [1.0, 2.0, 4.0, 8.0, 10.0, 10.0]);
        assert_eq!(b.delay(u32::MAX, 0.0).as_secs(), 10);
        assert!(b.delay(1, 1.0) >= Duration::from_millis(899));
        assert!((0.0..1.0).contains(&jitter()));
    }

    #[test]
    fn refusals_read_well() {
        let s = StatusCode::CONFLICT;
        assert_eq!(status_text(s, r#"{"error":"busy"}"#), "409 busy");
        assert_eq!(
            status_text(s, r#"{"error":{"message":"busy"}}"#),
            "409 busy"
        );
        assert_eq!(status_text(s, "busy\ntrace"), "409 busy");
        for empty in ["", "<html>", "{}", "[1]"] {
            assert_eq!(status_text(s, empty), "409 conflict", "{empty}");
        }
        assert_eq!(brief(&"\u{e9}".repeat(200)).chars().count(), 161);
    }

    // --- Folding -------------------------------------------------------------------------

    #[test]
    fn folds_runs_trials_and_steps() {
        let mut app = app();
        fold(
            &mut app,
            [
                Msg::Online(HealthResponse {
                    version: "2.0.0".into(),
                    uptime_secs: 9,
                    ..Default::default()
                }),
                Msg::Runs(vec![
                    summary("old", T0, RunStatus::Completed),
                    summary("new", T1, RunStatus::Running),
                ]),
            ],
        );
        assert!(matches!(&app.conn, Conn::Online { version } if version == "2.0.0"));
        assert_eq!(app.data.engines.uptime_secs, 9);
        assert!(app.data.now_unix > 1_700_000_000);
        assert_eq!(app.data.runs[0].id, "new");
        assert_eq!(app.data.runs[1].started_unix, unix(Some(T0)).unwrap());

        fold(
            &mut app,
            [
                Msg::Run(
                    detail("new", T1, RunStatus::Running),
                    vec![
                        record("new", "a", TrialStatus::RunningAgent),
                        record("new", "b", TrialStatus::Failed),
                    ],
                ),
                step_event("new", "a", 3),
                Msg::Trajectory {
                    trial_id: "a".into(),
                    steps: vec![step(1), step(2)],
                },
                step_event("new", "a", 3),
                step_event("new", "a", 4),
                step_event("new", "nobody", 1),
                step_event("nowhere", "a", 9),
            ],
        );
        let run = &app.data.runs[0];
        assert_eq!((run.model.as_str(), run.k), ("m1", 3));
        assert_eq!(
            (run.engine.as_str(), run.git_sha.as_str()),
            ("docker", "abc123")
        );
        assert_eq!(run.name, "name new", "an unnamed spec keeps the known name");
        assert!(run.trials[0].steps_loaded);
        assert_eq!(step_ids(&app, "a"), [1, 2, 3, 4]);

        // Fetching the run again keeps what was loaded.
        fold(
            &mut app,
            [
                Msg::TrialDiff {
                    trial_id: "a".into(),
                    diff: "+x".into(),
                },
                Msg::Run(
                    detail("new", T1, RunStatus::Completed),
                    vec![record("new", "a", TrialStatus::Passed)],
                ),
            ],
        );
        assert_eq!(app.data.runs[0].trials.len(), 1);
        assert_eq!(app.data.runs[0].trials[0].diff, "+x");
        assert_eq!(step_ids(&app, "a"), [1, 2, 3, 4]);

        // Going offline keeps the snapshot.
        fold(
            &mut app,
            [Msg::Offline {
                attempt: 2,
                error: "timed out".into(),
                retry_secs: 2.0,
            }],
        );
        assert!(matches!(app.conn, Conn::Offline { attempt: 2, .. }));
        assert_eq!(app.data.runs.len(), 2);
    }

    #[test]
    fn launch_follows_the_acknowledged_id_in_either_event_order() {
        for early in [false, true] {
            let mut app = app();
            let start = || {
                event(DaemonEvent::RunStarted(summary(
                    "new",
                    T1,
                    RunStatus::Running,
                )))
            };
            fold(
                &mut app,
                [
                    Msg::Runs(vec![summary("old", T0, RunStatus::Completed)]),
                    Msg::SnapshotDone,
                ],
            );
            if early {
                fold(&mut app, [start()]);
            }
            fold(&mut app, [Msg::Launched("new".into())]);
            if !early {
                fold(&mut app, [start()]);
            }
            assert_eq!(app.data.runs.len(), 2);
            assert_eq!(app.data.runs[app.runs.run].id, "new");
            assert!(app.data.runs[app.runs.run].live());
        }
    }

    #[test]
    fn reconnect_attempts_do_not_redate_the_last_snapshot() {
        let mut app = app();
        app.data.now_unix = 123;
        for attempt in [1, 2] {
            fold(
                &mut app,
                [Msg::Offline {
                    attempt,
                    error: "timeout".into(),
                    retry_secs: 1.0,
                }],
            );
            assert_eq!(app.data.now_unix, 123);
        }
    }

    #[test]
    fn selections_follow_their_run_when_a_new_one_lands() {
        let mut app = app();
        fold(
            &mut app,
            [
                Msg::Runs(vec![summary("r1", T0, RunStatus::Completed)]),
                Msg::Run(
                    detail("r1", T0, RunStatus::Completed),
                    vec![record("r1", "t1", TrialStatus::Failed)],
                ),
            ],
        );
        assert_eq!((app.runs.run, app.traj.trial), (0, Some((0, 0))));
        fold(
            &mut app,
            [event(DaemonEvent::RunStarted(summary(
                "r2",
                T1,
                RunStatus::Running,
            )))],
        );
        assert_eq!(app.data.runs[0].id, "r2");
        assert_eq!((app.runs.run, app.traj.trial), (1, Some((1, 0))));
        // A queued run has no start yet and still belongs on top.
        let queued = RunSummary {
            started_at: None,
            ..summary("r3", T1, RunStatus::Queued)
        };
        fold(&mut app, [event(DaemonEvent::RunUpdated(queued))]);
        assert_eq!(app.data.runs[0].id, "r3");
        assert_eq!(app.runs.run, 2);
    }

    #[test]
    fn trial_events_update_and_never_go_backwards() {
        let mut app = app();
        let started = record("r", "t", TrialStatus::RunningAgent);
        fold(
            &mut app,
            [
                event(DaemonEvent::TrialStarted(Box::new(started.clone()))),
                step_event("r", "t", 1),
                event(DaemonEvent::TrialLog {
                    run_id: "r".into(),
                    trial_id: "t".into(),
                    stream: LogStream::Agent,
                    line: "noise".into(),
                }),
            ],
        );
        for line in ["one", "two"] {
            fold(
                &mut app,
                [event(DaemonEvent::TrialLog {
                    run_id: "r".into(),
                    trial_id: "t".into(),
                    stream: LogStream::Verifier,
                    line: line.into(),
                })],
            );
        }
        fold(
            &mut app,
            [
                event(DaemonEvent::TrialFinished(Box::new(record(
                    "r",
                    "t",
                    TrialStatus::Passed,
                )))),
                // Read before the trial finished, delivered after.
                Msg::Run(detail("r", T0, RunStatus::Running), vec![started]),
            ],
        );
        let t = &app.data.runs[0].trials[0];
        assert_eq!(t.rec.status, TrialStatus::Passed);
        assert_eq!(t.verifier_log, "one\ntwo");
        assert_eq!(t.steps.len(), 1);

        // A second attempt under the same id starts clean.
        let again = TrialRecord {
            started_at: Some(T1.into()),
            ..record("r", "t", TrialStatus::Preparing)
        };
        fold(
            &mut app,
            [event(DaemonEvent::TrialStarted(Box::new(again)))],
        );
        let t = &app.data.runs[0].trials[0];
        assert!(t.steps.is_empty() && t.verifier_log.is_empty() && t.live());
    }

    /// One OpenCode step as it streams: opened empty, then the same id again with more in it.
    fn opencode_step(id: u64, stage: u8) -> Msg {
        let mut step = AtifStep {
            step_id: id,
            source: tb_core::StepSource::Agent,
            message: Value::String(String::new()),
            ..Default::default()
        };
        if stage >= 1 {
            step.reasoning_content = Some("The README names the entry point.".into());
            step.tool_calls = vec![tb_core::ToolCall {
                tool_call_id: format!("call-{id}"),
                function_name: "read".into(),
                arguments: json!({ "path": "/workspace/README.md" }),
                ..Default::default()
            }];
        }
        if stage >= 2 {
            step.observation = Some(tb_core::Observation {
                results: vec![tb_core::ObservationResult {
                    source_call_id: Some(format!("call-{id}")),
                    content: "# marquee".into(),
                    ..Default::default()
                }],
                ..Default::default()
            });
            step.metrics = Some(tb_core::StepMetrics {
                prompt_tokens: Some(8_000),
                completion_tokens: Some(200),
                cached_tokens: Some(6_000),
                cost_usd: Some(0.004),
                ..Default::default()
            });
        }
        event(DaemonEvent::TrialStep {
            run_id: "r".into(),
            trial_id: "t".into(),
            step: Box::new(step),
        })
    }

    #[test]
    fn snapshot_backfills_live_steps_and_final_artifacts_are_fetched_again() {
        let mut app = app();
        let (bridge, mut requests) = Bridge::tap();
        app.bridge = Some(bridge);
        let mut run = detail("r", T0, RunStatus::Running);
        run.run.spec.models.clear();
        let mut active = record("r", "active", TrialStatus::Preparing);
        active.model = "~deepseek/deepseek-flash-latest".into();
        fold(
            &mut app,
            [
                Msg::Run(
                    run,
                    vec![active, record("r", "other", TrialStatus::Preparing)],
                ),
                Msg::SnapshotDone,
            ],
        );
        assert_eq!(app.data.runs[0].model, "~deepseek/deepseek-flash-latest");
        let asked: Vec<_> = std::iter::from_fn(|| requests.try_recv().ok()).collect();
        for id in ["active", "other"] {
            assert!(
                asked
                    .iter()
                    .any(|r| matches!(r, Req::LoadTrial(s) if s == id))
            );
        }
        fold(
            &mut app,
            [Msg::Trajectory {
                trial_id: "other".into(),
                steps: vec![step(1)],
            }],
        );
        let t = &app.data.runs[0].trials[1];
        assert_eq!(t.rec.status, TrialStatus::RunningAgent);
        assert!(t.steps_loaded);
        fold(
            &mut app,
            [event(DaemonEvent::TrialFinished(Box::new(record(
                "r",
                "other",
                TrialStatus::Passed,
            ))))],
        );
        assert!(!app.data.runs[0].trials[1].steps_loaded);
    }

    #[test]
    fn an_opencode_step_fills_in_under_one_id_and_the_trial_comes_alive() {
        let mut app = app();
        let preparing = record("r", "t", TrialStatus::Preparing);
        fold(
            &mut app,
            [
                event(DaemonEvent::TrialStarted(Box::new(preparing.clone()))),
                // step_start: nothing in it yet.
                opencode_step(1, 0),
            ],
        );
        let t = &app.data.runs[0].trials[0];
        assert_eq!(t.steps.len(), 1);
        assert!(crate::data::step_blank(&t.steps[0]));
        assert_eq!(
            t.rec.status,
            TrialStatus::RunningAgent,
            "a step is the agent running"
        );

        // reasoning and tool_use, then step_finish with what it cost: the same step each time.
        fold(&mut app, [opencode_step(1, 1)]);
        let t = &app.data.runs[0].trials[0];
        assert_eq!(step_ids(&app, "t"), [1]);
        assert!(!crate::data::step_blank(&t.steps[0]));
        assert_eq!(t.steps[0].kind(), StepKind::ToolCall);
        assert_eq!(t.steps[0].tool_name(), Some("read"));
        assert_eq!(
            t.signal(unix(Some(T0)).unwrap() + 65),
            "step 1 · read · 1m 05s"
        );
        assert_eq!(t.rec.cost_usd, 0.0);

        fold(&mut app, [opencode_step(1, 2)]);
        let t = &app.data.runs[0].trials[0];
        assert_eq!(step_ids(&app, "t"), [1]);
        assert!(t.steps[0].observation.is_some() && t.steps[0].reasoning_content.is_some());
        assert_eq!((t.rec.tokens_in, t.rec.tokens_out), (8_000, 200));
        assert_eq!(t.rec.tokens_cache_read, 6_000);
        assert!((t.rec.cost_usd - 0.004).abs() < 1e-12);

        // The same event again changes nothing; the next step adds to the totals.
        fold(
            &mut app,
            [
                opencode_step(1, 2),
                opencode_step(2, 0),
                opencode_step(2, 2),
            ],
        );
        let t = &app.data.runs[0].trials[0];
        assert_eq!(step_ids(&app, "t"), [1, 2]);
        assert_eq!((t.rec.tokens_in, t.rec.tokens_out), (16_000, 400));
        assert!((t.rec.cost_usd - 0.008).abs() < 1e-12);

        // A record read before the first step, delivered after, takes nothing back.
        fold(
            &mut app,
            [Msg::Run(
                detail("r", T0, RunStatus::Running),
                vec![preparing],
            )],
        );
        let t = &app.data.runs[0].trials[0];
        assert_eq!(t.rec.status, TrialStatus::RunningAgent);
        assert_eq!(t.rec.tokens_in, 16_000);
        assert_eq!(t.steps.len(), 2);

        // A fetch that caught step 2 still empty does not undo what the stream filled in.
        let Msg::Event(ev) = opencode_step(2, 0) else {
            unreachable!()
        };
        let DaemonEvent::TrialStep { step: empty, .. } = *ev else {
            unreachable!()
        };
        let first = app.data.runs[0].trials[0].steps[0].clone();
        fold(
            &mut app,
            [Msg::Trajectory {
                trial_id: "t".into(),
                steps: vec![first, *empty],
            }],
        );
        let t = &app.data.runs[0].trials[0];
        assert_eq!(step_ids(&app, "t"), [1, 2]);
        assert!(t.steps.iter().all(|s| !crate::data::step_blank(s)));

        // The daemon's final word replaces the running totals.
        let done = TrialRecord {
            tokens_in: 20_000,
            cost_usd: 0.01,
            ..record("r", "t", TrialStatus::Passed)
        };
        fold(
            &mut app,
            [event(DaemonEvent::TrialFinished(Box::new(done)))],
        );
        let t = &app.data.runs[0].trials[0];
        assert_eq!(
            (t.rec.status, t.rec.tokens_in),
            (TrialStatus::Passed, 20_000)
        );
        assert_eq!(t.steps.len(), 2);
    }

    #[test]
    fn agent_output_streams_into_the_log_and_stays_bounded() {
        let mut app = app();
        let line = |text: &str| {
            event(DaemonEvent::TrialLog {
                run_id: "r".into(),
                trial_id: "t".into(),
                stream: LogStream::Agent,
                line: text.into(),
            })
        };
        fold(
            &mut app,
            [
                event(DaemonEvent::TrialStarted(Box::new(record(
                    "r",
                    "t",
                    TrialStatus::RunningAgent,
                )))),
                line("$ pytest -q"),
                line("3 passed"),
            ],
        );
        let t = &app.data.runs[0].trials[0];
        assert_eq!(t.agent_log, "$ pytest -q\n3 passed");
        assert!(t.verifier_log.is_empty());

        // A long session keeps its newest lines, cut on a line.
        let long = "x".repeat(1_000);
        fold(&mut app, (0..600).map(|_| line(&long)));
        fold(&mut app, [line("the last line")]);
        let t = &app.data.runs[0].trials[0];
        assert!(t.agent_log.len() <= crate::data::AGENT_LOG_CAP);
        assert!(t.agent_log.ends_with("the last line"));
        assert!(t.agent_log.starts_with('x') && !t.agent_log.contains("pytest"));

        // The file's tail replaces the stream once the attempt is over, not while it is ahead.
        let tail = |log: &str| Msg::AgentLog {
            trial_id: "t".into(),
            log: log.into(),
        };
        fold(&mut app, [tail("older")]);
        assert!(
            app.data.runs[0].trials[0]
                .agent_log
                .ends_with("the last line")
        );
        fold(
            &mut app,
            [
                event(DaemonEvent::TrialFinished(Box::new(record(
                    "r",
                    "t",
                    TrialStatus::Failed,
                )))),
                tail("whole"),
            ],
        );
        assert_eq!(app.data.runs[0].trials[0].agent_log, "whole");
    }

    #[test]
    fn a_live_attempts_clock_runs_from_its_start() {
        let mut t = Trial {
            rec: record("r", "t", TrialStatus::Preparing),
            ..Trial::default()
        };
        let start = unix(Some(T0)).unwrap();
        assert_eq!(t.elapsed_ms(start + 42), 42_000);
        // Not started by the record: the first step's time stands in.
        t.rec.started_at = None;
        assert_eq!(t.elapsed_ms(start + 42), 0);
        t.steps.push(AtifStep {
            timestamp: Some(T0.into()),
            ..step(1)
        });
        assert_eq!(t.elapsed_ms(start + 7), 7_000);
        // Finished: what the record measured, whatever the clock says.
        t.rec.status = TrialStatus::Passed;
        t.rec.agent_ms = 3_000;
        assert_eq!(t.elapsed_ms(start + 900), 3_000);
    }

    #[test]
    fn a_resumed_run_replaces_cancelled_attempts() {
        let mut app = app();
        let running = || {
            Msg::Run(
                detail("r", T0, RunStatus::Running),
                vec![record("r", "t", TrialStatus::RunningAgent)],
            )
        };
        fold(&mut app, [running()]);
        app.data.runs[0].status = RunStatus::Cancelled;
        app.data.runs[0].trials[0].rec.status = TrialStatus::Cancelled;
        fold(&mut app, [running()]);
        assert!(app.data.runs[0].live() && app.data.runs[0].trials[0].live());
    }

    #[test]
    fn old_snapshots_and_details_do_not_expand_a_filtered_scan() {
        let mut app = app();
        app.tasks.scan_id = 2;
        let session = |id: &str| MineSessionSummary {
            session_id: id.into(),
            score: 72.,
            ..Default::default()
        };
        fold(
            &mut app,
            [
                Msg::Sessions(2, vec![session("new")]),
                Msg::Sessions(0, vec![session("old")]),
                Msg::Session(Box::new(MineSessionDetail {
                    session: session("old"),
                    errors: vec![],
                    diffs: vec![],
                    draft_preview: None,
                })),
            ],
        );
        assert_eq!(app.data.sessions.len(), 1);
        let summary = &app.data.sessions[0].summary;
        assert_eq!(summary.session_id, "new");
        assert_eq!(summary.score, 0.72);
    }

    #[test]
    fn folds_tasks_checks_sessions_and_engines() {
        let mut app = app();
        let tasks = || {
            let spec = TaskSpec {
                id: "wal".into(),
                path: "/b/systems-hard/wal".into(),
                ..Default::default()
            };
            Msg::Tasks(TasksResponse {
                tasks: vec![spec, TaskSpec::default()],
                suites: vec![],
            })
        };
        fold(&mut app, [tasks()]);
        assert_eq!(app.data.tasks[0].suite, "systems-hard");
        assert_eq!(app.data.tasks[1].suite, "other");
        app.data.tasks[0].checking = true;
        let result = |oracle, noop, mutants: &[(&str, f64)]| {
            Msg::Checked(vec![TaskCheckResult {
                task_id: "wal".into(),
                validation: Default::default(),
                oracle_reward: oracle,
                noop_reward: noop,
                mutant_rewards: mutants.iter().map(|(k, v)| ((*k).into(), *v)).collect(),
            }])
        };
        fold(
            &mut app,
            [
                result(Some(1.0), None, &[("a", 0.0), ("b", 1.0)]),
                result(None, Some(0.0), &[]),
                tasks(),
            ],
        );
        let t = &app.data.tasks[0];
        assert_eq!(
            (t.oracle, t.noop, t.mutants),
            (Some(1.0), Some(0.0), (1, 2))
        );
        assert!(t.checked_unix.is_some() && !t.checking);

        let session = |id: &str| MineSessionSummary {
            session_id: id.into(),
            tags: vec!["ml-infra".into()],
            ..Default::default()
        };
        fold(
            &mut app,
            [
                Msg::Sessions(0, vec![session("s1"), session("s2")]),
                Msg::Session(Box::new(MineSessionDetail {
                    session: session("s2"),
                    errors: vec!["boom".into()],
                    diffs: vec![],
                    draft_preview: Some("do it".into()),
                })),
                Msg::Drafted {
                    session_id: "s2".into(),
                    result: MineDraftResponse {
                        task_dir: "benchmarks/mined/x".into(),
                        warnings: vec![],
                    },
                },
                Msg::Sessions(0, vec![session("s2"), session("s1")]),
            ],
        );
        assert_eq!(app.data.sessions.len(), 2);
        let s = &app.data.sessions[0];
        assert_eq!((s.domain.as_str(), s.draft.as_str()), ("ml-infra", "do it"));
        assert_eq!(s.drafted.as_deref(), Some("benchmarks/mined/x"));
        assert_eq!(app.ws.toasts.len(), 1);

        let pool = |busy, idle, capacity| PoolStats {
            engine: "docker".into(),
            idle,
            busy,
            capacity,
        };
        fold(
            &mut app,
            [
                engines(EngineStatusResponse {
                    engines: vec![EngineStatus {
                        kind: "docker".into(),
                        available: false,
                        error: Some("no socket".into()),
                        active: 2,
                        pool: Some(pool(2, 1, 4)),
                        ..EngineStatus::default()
                    }],
                    tigris_healthy: Some(true),
                    pending_uploads: 3,
                }),
                event(DaemonEvent::PoolUpdated(PoolStats {
                    engine: "modal".into(),
                    ..pool(9, 9, 9)
                })),
            ],
        );
        let e = &app.data.engines;
        // Two checked out, on top of four warm slots of which one is filled.
        assert_eq!((e.busy(), e.slots(Slot::Idle), e.pool.len()), (2, 1, 6));
        assert_eq!(
            (e.rows[0].note.as_str(), e.rows[0].active),
            ("no socket", 2)
        );
        assert_eq!((e.tigris_healthy, e.pending_uploads), (Some(true), 3));
        fold(
            &mut app,
            [event(DaemonEvent::PoolUpdated(pool(u64::MAX, 5, u64::MAX)))],
        );
        assert_eq!(app.data.engines.pool.len(), POOL_CAP as usize);
    }

    #[test]
    fn search_hits_fold_into_the_open_trace_and_the_rest() {
        let mut app = app();
        let (tap, mut reqs) = Bridge::tap();
        app.bridge = Some(tap);
        app.view = crate::app::View::Trajectory;
        fold(
            &mut app,
            [
                Msg::Online(HealthResponse::default()),
                Msg::Run(
                    detail("r", T0, RunStatus::Completed),
                    vec![
                        record("r", "here", TrialStatus::Failed),
                        record("r", "there", TrialStatus::Passed),
                    ],
                ),
                Msg::Trajectory {
                    trial_id: "here".into(),
                    steps: vec![step(1), step(2), step(3)],
                },
            ],
        );
        assert_eq!(open_trial_id(&app).unwrap(), "here");
        app.traj.find.everywhere = true;
        trajectory::scene_search(&mut app, "zebra");
        let hit = |run: &str, trial: &str, step_id| SearchHit {
            run_id: Some(run.into()),
            trial_id: Some(trial.into()),
            step_id: Some(step_id),
            source: "trajectory".into(),
            ..Default::default()
        };
        let hits = || {
            vec![
                hit("r", "there", 2),
                hit("r", "here", 3),
                hit("older", "unknown", 7),
                // A task's instruction, which no attempt owns.
                SearchHit::default(),
            ]
        };
        let answer = |q: &str, hits| Msg::SearchHits {
            q: q.into(),
            run_id: None,
            hits,
        };
        fold(&mut app, [answer("zeb", hits())]);
        assert!(app.traj.find.rows.is_empty(), "an older query's answer");

        fold(&mut app, [answer("zebra", hits())]);
        let rows: Vec<&str> = (app.traj.find.rows.iter())
            .map(|r| r.trial_id.as_str())
            .collect();
        assert_eq!(rows, ["there", "unknown"]);
        assert_eq!(app.traj.step, 2, "moved to the hit in the open trace");

        // A run never fetched is fetched, and the result opens once it is here.
        let mut tx = Tx::default();
        trajectory::find::open(&mut app, 1, &mut tx);
        assert_eq!(open_trial_id(&app).unwrap(), "here");
        let asked: Vec<Req> = std::iter::from_fn(|| reqs.try_recv().ok()).collect();
        assert!(matches!(asked.last(), Some(Req::LoadRun(id)) if id == "older"));
        fold(
            &mut app,
            [
                Msg::Run(
                    detail("older", T0, RunStatus::Completed),
                    vec![record("older", "unknown", TrialStatus::Failed)],
                ),
                Msg::Trajectory {
                    trial_id: "unknown".into(),
                    steps: (1..=9).map(step).collect(),
                },
            ],
        );
        assert_eq!(open_trial_id(&app).unwrap(), "unknown");
        assert_eq!(app.traj.step, 6);
    }

    fn engines(resp: EngineStatusResponse) -> Msg {
        Msg::Engines(serde_json::to_value(resp).unwrap())
    }

    fn fixture(name: &str) -> Value {
        let body = match name {
            "core" => include_str!("../fixtures/engines-core.json"),
            _ => include_str!("../fixtures/engines-telemetry.json"),
        };
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn a_daemon_without_telemetry_leaves_every_extra_absent() {
        let mut app = app();
        fold(&mut app, [Msg::Engines(fixture("core"))]);
        let e = &app.data.engines;
        assert!(e.polled && !e.telemetry && e.fault.is_none());
        assert_eq!(e.rows.len(), 6);
        for r in &e.rows {
            assert_eq!((r.p50_ms, r.p99_ms), (Reading::Absent, Reading::Absent));
        }
        assert_eq!((e.slots(Slot::Empty), e.pool.len()), (16, 16));
        for r in [
            e.events_per_sec,
            e.search_p99_ms,
            e.pool_hit_rate,
            e.oracle_p50_ms,
            e.ns_spawn_p50_ms,
        ] {
            assert_eq!(r, Reading::Absent);
        }
        for r in [e.ns_snapshots, e.ns_free_bytes, e.synced_bytes] {
            assert_eq!(r, Reading::Absent);
        }
        assert_eq!(e.pool_checkouts, Reading::Absent);
        assert_eq!(e.ns_filesystem, Reading::Absent);
        assert_eq!(e.tigris_bucket, Reading::Absent);
        assert!(e.sandboxes.is_none() && e.layers.is_none());
        assert_eq!(e.tigris_configured, None);
    }

    #[test]
    fn telemetry_fills_every_reading() {
        let mut app = app();
        fold(&mut app, [Msg::Engines(fixture("telemetry"))]);
        let e = &app.data.engines;
        assert!(e.telemetry);
        assert_eq!(e.events_per_sec, Reading::Taken(12.4));
        assert_eq!(e.row("docker").unwrap().p50_ms, Reading::Taken(188.0));
        assert_eq!(e.row("docker").unwrap().p99_ms, Reading::Taken(16_359.0));
        assert_eq!(e.ns_isolated, Reading::Taken(true));
        assert_eq!(e.ns_reflink, Some(true));
        // Known to the daemon, and has not set anything up yet.
        assert_eq!(e.row("ssh").unwrap().p50_ms, Reading::Pending);
        let slots = [Slot::Busy, Slot::Idle, Slot::Booting, Slot::Empty].map(|s| e.slots(s));
        assert_eq!(slots, [5, 4, 2, 10]);
        assert_eq!(e.pool_checkouts, Reading::Taken((41, 47)));
        assert_eq!(e.oracle_p50_ms, Reading::Taken(231.0));
        assert_eq!(e.ns_filesystem.taken().unwrap(), "btrfs");
        assert_eq!(e.ns_snapshots, Reading::Taken(3));
        assert!(e.ns_free_bytes.taken().is_some() && e.ns_spawn_p50_ms.taken().is_some());
        let out = e.sandboxes.as_ref().unwrap();
        assert_eq!((out[0].age_secs, out[1].age_secs), (Some(412), None));
        assert_eq!(out[0].task, "speculative-kv-cache-divergence");
        assert_eq!(
            (e.tigris_configured, e.tigris_healthy),
            (Some(true), Some(true))
        );
        assert_eq!(e.tigris_bucket.taken().unwrap(), "tetrabench-artifacts");
        assert_eq!(e.synced_bytes, Reading::Taken(734_003_200));
        let layers = e.layers.as_ref().unwrap();
        assert_eq!(layers.len(), 4);
        assert!(layers[0].in_use && layers[0].built_unix.is_some() && layers[0].bytes.is_some());
    }

    #[test]
    fn garbage_telemetry_is_absent_and_spares_the_core() {
        let mut app = app();
        let core = fixture("core");
        let keys: Vec<String> = fixture("telemetry")["telemetry"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        for junk in [
            json!(null),
            json!("x"),
            json!(-1),
            json!([null, 7, "x", {}]),
            json!({ "x": [] }),
        ] {
            let mut whole = core.clone();
            whole["telemetry"] = junk.clone();
            let mut each = core.clone();
            each["telemetry"] = keys.iter().map(|k| (k.clone(), junk.clone())).collect();
            // And one level down, inside the groups.
            let mut deep = fixture("telemetry");
            for group in deep["telemetry"].as_object_mut().unwrap().values_mut() {
                for v in group
                    .as_object_mut()
                    .into_iter()
                    .flat_map(|g| g.values_mut())
                {
                    *v = junk.clone();
                }
            }
            for body in [whole, each, deep] {
                fold(&mut app, [Msg::Engines(body)]);
                let e = &app.data.engines;
                assert!(e.fault.is_none());
                assert_eq!(e.rows.len(), 6, "{junk}");
                assert!(e.events_per_sec.taken().is_none_or(|v| *v >= 0.0));
            }
        }
        // A core that does not parse is a fault, and the last good one stays.
        fold(&mut app, [Msg::Engines(core)]);
        for body in [json!([]), json!({ "engines": 7 }), json!(null)] {
            fold(&mut app, [Msg::Engines(body)]);
            let e = &app.data.engines;
            assert!(
                e.fault
                    .as_deref()
                    .unwrap()
                    .starts_with("unexpected response")
            );
            assert_eq!((e.rows.len(), e.pool.len()), (6, 16));
        }
        fold(&mut app, [Msg::EnginesFailed("500 oops".into())]);
        assert_eq!(app.data.engines.fault.as_deref(), Some("500 oops"));
        assert_eq!(app.data.engines.rows.len(), 6);
        assert!(app.ws.toasts.is_empty(), "a failed poll is not a toast");
    }

    #[test]
    fn unconfigured_engines_follow_the_usable_ones_and_are_never_a_fault() {
        use crate::data::EngineState;
        let status = |kind: &str, configured, available, error: Option<&str>| EngineStatus {
            kind: kind.into(),
            configured,
            available,
            error: error.map(str::to_owned),
            ..Default::default()
        };
        let mut app = app();
        fold(
            &mut app,
            [engines(EngineStatusResponse {
                engines: vec![
                    status("ssh", false, false, Some("invalid SSH host \"\"")),
                    status("local-ns", true, true, None),
                    status("plugin", false, false, None),
                    status(
                        "docker",
                        true,
                        false,
                        Some("docker.sock: Permission denied"),
                    ),
                    // A daemon from before `configured` says it this way.
                    status(
                        "legacy",
                        true,
                        false,
                        Some("could not start plugin tb-engine-plugin: No such file or directory"),
                    ),
                ],
                tigris_healthy: None,
                pending_uploads: 0,
            })],
        );
        let e = &app.data.engines;
        let kinds: Vec<&str> = e.rows.iter().map(|r| r.kind.as_str()).collect();
        assert_eq!(kinds, ["local-ns", "docker", "legacy", "ssh", "plugin"]);
        let state = |kind: &str| e.row(kind).unwrap().state();
        assert_eq!(state("ssh"), EngineState::Unconfigured);
        assert_eq!(state("plugin"), EngineState::Unconfigured);
        assert_eq!(state("docker"), EngineState::Down, "configured and broken");
        assert_eq!(state("legacy"), EngineState::Down);
        assert_eq!(state("local-ns"), EngineState::Ready);
        assert_eq!(e.in_state(EngineState::Down), 2);
    }

    #[test]
    fn probes_and_the_catalogue_fold_in() {
        let mut app = app();
        fold(&mut app, [Msg::Engines(fixture("telemetry"))]);
        fold(
            &mut app,
            [
                Msg::Probed(EngineProbeResponse {
                    kind: "local-ns".into(),
                    ok: true,
                    latency_ms: 38,
                    detail: "stage, exec true, teardown".into(),
                    error: None,
                }),
                Msg::ProbeFailed {
                    kind: "docker".into(),
                    error: "tbd is offline".into(),
                },
            ],
        );
        let probes = &app.data.engines.probes;
        assert!(matches!(&probes["local-ns"], Probe::Done(a) if a.ok && a.latency_ms == 38));
        assert!(probes["docker"].failed());
        // A poll replaces the rows and leaves what was measured by hand.
        fold(&mut app, [Msg::Engines(fixture("telemetry"))]);
        assert_eq!(app.data.engines.probes.len(), 2);

        assert!(!app.new_run.catalog.loaded);
        fold(&mut app, [Msg::CatalogFailed("404 Not Found".into())]);
        assert!(!app.new_run.catalog.loaded && app.new_run.catalog.fault.is_some());
        let mut body = crate::demo::catalog();
        body.defaults.engine = "local-ns".into();
        body.defaults.models = vec![
            "anthropic/claude-opus-5".into(),
            "openai/gpt-6.3-astra".into(),
        ];
        body.defaults.attempts = 3;
        fold(&mut app, [Msg::Catalog(Box::new(body))]);
        let n = &app.new_run;
        assert!(n.catalog.loaded && n.catalog.fault.is_none());
        assert_eq!(
            n.catalog.body.models.len(),
            crate::demo::catalog().models.len()
        );
        // The daemon's defaults fill what this window never chose.
        assert_eq!(n.engine, "local-ns");
        assert_eq!(n.models.len(), 2);
        assert_eq!(n.spec().k, 3);
        // Once composed by hand, a later answer changes the lists and nothing chosen.
        app.new_run.toggle_model("openai/gpt-6.3-astra");
        fold(&mut app, [Msg::Catalog(Box::new(crate::demo::catalog()))]);
        assert_eq!(app.new_run.models, ["anthropic/claude-opus-5"]);
        assert_eq!(app.new_run.engine, "local-ns");
    }

    #[test]
    fn malformed_data_does_not_panic() {
        let mut app = app();
        let bad_time = RunSummary {
            started_at: Some("yesterday".into()),
            ..summary("", T0, RunStatus::Completed)
        };
        fold(
            &mut app,
            [
                Msg::Trajectory {
                    trial_id: "?".into(),
                    steps: vec![],
                },
                Msg::VerifierLog {
                    trial_id: "?".into(),
                    log: String::new(),
                },
                Msg::Runs(vec![]),
                Msg::Runs(vec![bad_time, RunSummary::default()]),
                Msg::Run(Default::default(), vec![TrialRecord::default(); 2]),
                Msg::Run(Default::default(), vec![]),
                event(DaemonEvent::TrialFinished(Default::default())),
                event(DaemonEvent::RunFinished(Default::default())),
                Msg::Checked(vec![]),
                Msg::CheckFailed("check: 500 oops".into()),
                engines(Default::default()),
                Msg::Launched(String::new()),
                Msg::SearchHits {
                    q: String::new(),
                    run_id: None,
                    hits: vec![SearchHit::default()],
                },
                Msg::Failed("x".into()),
            ],
        );
        assert_eq!(app.data.runs.len(), 1);
    }
}
