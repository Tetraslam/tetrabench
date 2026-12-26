//! Local background daemon (`tbd`) with Axum HTTP + SSE API, SQLite WAL + FTS5,
//! parallel trial scheduler, Tigris/S3 sync, eventsd emitter, runs bridge, and ntfy alerts.

pub mod db;
mod integrations;
mod mod_wire;
// Share the offline launch contract without linking either executable to the other.
#[path = "../../tb-cli/src/preamble.rs"]
mod preamble;
pub mod routes;
mod scan;
pub mod scheduler;
pub mod sync;
mod trial;

use std::{
    collections::HashMap,
    fs::DirBuilder,
    os::unix::fs::DirBuilderExt,
    sync::{Arc, RwLock},
    time::Instant,
};

use anyhow::Result;
pub use routes::router;
use tb_core::{AtifStep, DaemonEvent, DiscoverOptions, RunRecord, TbConfig};
use tb_engines::EngineRegistry;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub type AppState = Arc<Daemon>;

pub struct Daemon {
    pub config: TbConfig,
    pub discovery: DiscoverOptions,
    pub db: db::Db,
    pub engines: EngineRegistry,
    pub events: broadcast::Sender<DaemonEvent>,
    pub shutdown: CancellationToken,
    pub scheduler: scheduler::Scheduler,
    live_steps: RwLock<HashMap<String, Vec<AtifStep>>>,
    started: Instant,
    sync: sync::SyncService,
    notifications: TaskTracker,
}

impl Daemon {
    /// Open and reconcile on a blocking thread, before accepting requests.
    pub fn open(config: TbConfig, mut discovery: DiscoverOptions) -> Result<AppState> {
        config.validate()?;
        if discovery.roots.is_empty() {
            discovery.roots = DiscoverOptions::from_config(&config, discovery.cwd.clone()).roots;
        }
        let started = Instant::now();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(config.runs_dir())?;
        let db = db::Db::open(&config.paths.data_dir.join("index.sqlite3"))?;
        scan::index(&db, &config.runs_dir(), &discovery)?;
        Ok(Arc::new(Self {
            config,
            discovery,
            db,
            engines: EngineRegistry::for_daemon(),
            events: broadcast::channel(2048).0,
            shutdown: CancellationToken::new(),
            scheduler: scheduler::Scheduler::default(),
            live_steps: RwLock::default(),
            started,
            sync: sync::SyncService::default(),
            notifications: TaskTracker::new(),
        }))
    }

    pub fn emit(&self, event: DaemonEvent) {
        integrations::emit(&self.notifications, &self.config, &event);
        // No live subscribers is normal for detached runs.
        let _ = self.events.send(event);
    }

    fn finished(&self, run: &RunRecord) {
        if run.spec.notify {
            integrations::notify(&self.notifications, &self.config, run);
        }
        if self.config.storage.is_enabled() {
            self.sync.upload(&self.config, run);
        }
    }

    fn sync_status(&self) -> (Option<bool>, u64) {
        self.sync.status()
    }

    pub async fn drain(&self) {
        self.notifications.close();
        tokio::join!(self.notifications.wait(), self.sync.drain());
    }
}
