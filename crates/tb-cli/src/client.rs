use anyhow::{Context as _, Result, ensure};
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tb_core::{RunLayout, RunStatus, TbConfig};
use tokio::{
    sync::OnceCell,
    time::{sleep, timeout},
};

pub struct Context {
    pub json: bool,
    pub runs_dir: PathBuf,
    pub config: TbConfig,
    pub offline: bool,
    pub url: String,
    socket: Option<PathBuf>,
    daemon: OnceCell<Option<Daemon>>,
}
impl Context {
    pub(super) fn new(cli: &super::Cli) -> Result<Self> {
        let config = TbConfig::load(Some(&std::env::current_dir()?))?;
        let url = cli
            .daemon
            .clone()
            .unwrap_or_else(|| format!("http://{}", config.daemon.bind));
        let socket = cli.daemon.is_none().then(|| config.daemon.socket.clone());
        Ok(Self {
            json: cli.json,
            runs_dir: cli.runs_dir.clone().unwrap_or_else(|| config.runs_dir()),
            config,
            offline: cli.offline,
            url,
            socket,
            daemon: OnceCell::new(),
        })
    }
    pub async fn daemon(&self) -> Option<&Daemon> {
        self.daemon
            .get_or_init(|| async {
                if self.offline {
                    return None;
                }
                if let Some(socket) = &self.socket
                    && socket.exists()
                    && let Some(d) = Daemon::probe("http://localhost", Some(socket)).await
                {
                    return Some(d);
                }
                match self.url.strip_prefix("unix://") {
                    Some(path) => Daemon::probe("http://localhost", Some(Path::new(path))).await,
                    None => Daemon::probe(&self.url, None).await,
                }
            })
            .await
            .as_ref()
    }
}

pub struct Daemon {
    http: Client,
    base: String,
    pub endpoint: String,
    pub health: Value,
}
impl Daemon {
    async fn probe(url: &str, socket: Option<&Path>) -> Option<Self> {
        let budget = Duration::from_millis(100);
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(budget);
        if let Some(path) = socket {
            builder = builder.unix_socket(path.to_owned());
        }
        let mut client = Self {
            http: builder.build().ok()?,
            base: url.trim_end_matches('/').to_owned(),
            endpoint: socket.map_or_else(
                || url.to_owned(),
                |path| format!("unix://{}", path.display()),
            ),
            health: Value::Null,
        };
        client.health = timeout(budget, client.get("/api/health"))
            .await
            .ok()?
            .ok()?;
        client.health.as_object()?;
        Some(client)
    }
    async fn request(&self, request: RequestBuilder) -> Result<Value> {
        let res = request.timeout(Duration::from_secs(120)).send().await?;
        if !res.status().is_success() {
            let status = res.status();
            let error = res.json::<Value>().await.unwrap_or_default();
            let message = error["error"].as_str().unwrap_or("request failed");
            anyhow::bail!("tbd {status}: {}", message.replace(char::is_control, " "));
        }
        let text = res
            .headers()
            .get("content-type")
            .is_some_and(|s| s.as_bytes().starts_with(b"text/"));
        let body = res.bytes().await?;
        let mut value = if text {
            Value::String(String::from_utf8_lossy(&body).into_owned())
        } else if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body)?
        };
        crate::credentials().json(&mut value);
        Ok(value)
    }
    pub async fn get(&self, path: &str) -> Result<Value> {
        self.request(self.http.get(format!("{}{path}", self.base)))
            .await
    }
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        self.request(self.http.post(format!("{}{path}", self.base)).json(body))
            .await
    }

    /// Subscribe first, then take a snapshot. A short run may already have finished.
    pub async fn follow(&self, id: &str, json: bool, stream_json: bool) -> Result<Value> {
        let path = format!("/api/runs/{}", urlencoding::encode(id));
        let stream = timeout(
            Duration::from_secs(3),
            self.http.get(format!("{}/api/events", self.base)).send(),
        )
        .await;
        let mut detail = self.get(&path).await?;
        if !terminal(&detail) {
            let mut res = stream
                .context("timed out opening event stream")??
                .error_for_status()?;
            let mut pending = Vec::new();
            let mut data = Vec::new();
            'stream: loop {
                let chunk = match timeout(Duration::from_secs(15), res.chunk()).await {
                    Ok(Ok(Some(bytes))) => bytes,
                    other => {
                        detail = self.get(&path).await?;
                        if terminal(&detail) {
                            break;
                        }
                        ensure!(
                            other.is_err(),
                            "event stream interrupted; reconnect with tb watch {id}"
                        );
                        continue;
                    }
                };
                for part in chunk.split_inclusive(|b| *b == b'\n') {
                    pending.extend_from_slice(part);
                    ensure!(
                        pending.len() + data.len() <= 32 << 20,
                        "oversized SSE event"
                    );
                    if !part.ends_with(b"\n") {
                        continue;
                    }
                    pending.pop();
                    if pending.last() == Some(&b'\r') {
                        pending.pop();
                    }
                    if let Some(line) = pending.strip_prefix(b"data:") {
                        data.extend_from_slice(line);
                        data.push(b'\n');
                    } else if pending.is_empty() && !data.is_empty() {
                        let mut event: Value = serde_json::from_slice(&data)?;
                        crate::credentials().json(&mut event);
                        data.clear();
                        if event["data"]["run_id"] == id {
                            if stream_json {
                                println!("{event}");
                            }
                            if !json {
                                print_event(&event);
                            }
                            if event["event"] == "run.finished" {
                                detail = self.get(&path).await?;
                                break 'stream;
                            }
                        }
                    }
                    pending.clear();
                }
            }
        }
        if let Some(obj) = detail.as_object_mut() {
            obj.insert("run_id".into(), id.into());
            if let Some(status) = obj.get("run").and_then(|r| r.get("status")).cloned() {
                obj.insert("status".into(), status);
            }
        }
        Ok(detail)
    }
}
fn terminal(detail: &Value) -> bool {
    detail["run"]["status"]
        .as_str()
        .or_else(|| detail["status"].as_str())
        .and_then(|s| s.parse::<RunStatus>().ok())
        .is_some_and(|s| s.is_terminal())
}
fn print_event(event: &Value) {
    let d = &event["data"];
    let kind = event["event"].as_str().unwrap_or("event");
    let label = d["task_id"]
        .as_str()
        .or(d["trial_id"].as_str())
        .unwrap_or("");
    let text = d["line"]
        .as_str()
        .or(d["step"]["message"].as_str())
        .or(d["status"].as_str())
        .unwrap_or("");
    eprintln!(
        "{kind:<15} {}  {}",
        label.replace(char::is_control, " "),
        text.replace(char::is_control, " ")
    );
}
pub async fn watch(ctx: &Context, id: &str) -> Result<Value> {
    let layout = RunLayout::new(&ctx.runs_dir, id)?;
    if !layout.dir().join("offline.lock").exists()
        && let Some(d) = ctx.daemon().await
    {
        let detail = d.follow(id, ctx.json, ctx.json).await?;
        if !ctx.json {
            println!(
                "{id}  {}",
                detail["run"]["status"].as_str().unwrap_or("finished")
            );
        }
        return Ok(detail);
    }
    let mut offset = 0;
    loop {
        let mut run = layout.read_run()?;
        if !run.status.is_terminal()
            && let Ok(lock) = std::fs::File::open(layout.dir().join("offline.lock"))
            && lock.try_lock().is_ok()
        {
            run = layout.read_run()?;
            ensure!(
                run.status.is_terminal(),
                "worker exited; retry with tb resume {id}"
            );
        }
        if let Ok(mut file) = std::fs::File::open(layout.metrics_jsonl()) {
            use std::io::{BufRead, BufReader, Seek, SeekFrom};
            file.seek(SeekFrom::Start(offset))?;
            let mut file = BufReader::new(file);
            let mut line = String::new();
            while file.read_line(&mut line)? != 0 && line.ends_with('\n') {
                offset += line.len() as u64;
                if let Ok(data) = serde_json::from_str::<Value>(&line) {
                    let event = json!({"event":"trial.finished","data":data});
                    if ctx.json {
                        println!("{event}");
                    } else {
                        print_event(&event);
                    }
                }
                line.clear();
            }
        }
        if run.status.is_terminal() {
            if !ctx.json {
                println!("{id}  {}", run.status);
            }
            return Ok(serde_json::to_value(run)?);
        }
        sleep(Duration::from_millis(200)).await;
    }
}
