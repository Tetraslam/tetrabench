//! Container lifecycle and the single-use warm pool.
//!
//! Docker labels, mounts and networks are fixed at creation, so an idle container
//! is booted for one exact trial phase. Checkout removes it from the pool for good.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use hyper::{Method, StatusCode};
use serde_json::{Value, json};
use tb_core::UserSpec;
use tokio::sync::OwnedMutexGuard;

use super::{
    LABEL_MANAGED, LABEL_PHASE, LABEL_RUN, LABEL_TRIAL,
    api::{Api, has_status},
    archive, image,
    reaper::{Reaper, Removal},
};
use crate::traits::{MountSpec, NetworkPolicy, SandboxPhase, SandboxRequest};

const LOG_DIRS: [&str; 4] = ["/logs", "/logs/agent", "/logs/verifier", "/logs/artifacts"];

/// PID 1 respawns its sleep, so killing every other process leaves the box usable.
const KEEPALIVE: &str = "while :; do sleep 86400 & wait $!; done";

/// Everything that is baked into a container at creation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub image: String,
    network: &'static str,
    mounts: Vec<MountSpec>,
    user: Option<String>,
    nano_cpus: u64,
    memory: u64,
    gpus: u64,
    phase: SandboxPhase,
    pub run_id: String,
    trial_id: String,
}

impl Key {
    pub fn new(req: &SandboxRequest, image: String) -> Result<Self> {
        let network = match (&req.phase, &req.network) {
            (SandboxPhase::Verifier, _) | (_, NetworkPolicy::None) => "none",
            (_, NetworkPolicy::Public) => "bridge",
            (_, NetworkPolicy::Allowlist(_)) => {
                anyhow::bail!("docker engine cannot enforce a network allowlist")
            }
        };
        ensure!(
            req.phase == SandboxPhase::Agent || !req.mounts.iter().any(|m| m.secret),
            "verifiers never receive secrets"
        );
        let user = match req.phase {
            SandboxPhase::Agent => &req.task.config.agent.user,
            SandboxPhase::Verifier => &req.task.config.verifier.user,
        };
        let mut mounts = req.mounts.clone();
        mounts.sort_by(|a, b| a.dst.cmp(&b.dst));
        Ok(Self {
            image,
            network,
            mounts,
            user: user.as_ref().map(|user| match user {
                UserSpec::Uid(uid) => uid.to_string(),
                UserSpec::Name(name) => name.clone(),
            }),
            nano_cpus: (req.resources.cpu.unwrap_or(0.0) * 1e9) as u64,
            memory: req.resources.memory_mb.unwrap_or(0) * 1024 * 1024,
            gpus: image::environment(req).gpus.unwrap_or(0),
            phase: req.phase,
            run_id: req.run_id.clone(),
            trial_id: req.trial_id.clone(),
        })
    }

    fn spec(&self) -> Value {
        let mounts: Vec<Value> = self
            .mounts
            .iter()
            .map(|m| {
                json!({"Type": "bind", "Source": m.src, "Target": m.dst, "ReadOnly": m.read_only})
            })
            .collect();
        let mut host = json!({
            "NetworkMode": self.network,
            "Mounts": mounts,
            "NanoCpus": self.nano_cpus,
            "Memory": self.memory,
            // Equal to Memory means no swap; zero keeps Docker's default.
            "MemorySwap": self.memory,
            "PidsLimit": 8192,
            "Ulimits": [{"Name": "core", "Soft": 0, "Hard": 0}],
            "LogConfig": {"Type": "none"},
        });
        if self.gpus > 0 {
            host["DeviceRequests"] = json!([{"Count": self.gpus, "Capabilities": [["gpu"]]}]);
        }
        json!({
            "Image": self.image,
            // Like Harbor, the image's ENTRYPOINT still runs and wraps this command.
            "Cmd": ["/bin/sh", "-c", KEEPALIVE],
            "User": self.user.as_deref().unwrap_or(""),
            "Healthcheck": {"Test": ["NONE"]},
            "Labels": {
                LABEL_MANAGED: "true",
                LABEL_RUN: self.run_id,
                LABEL_TRIAL: self.trial_id,
                LABEL_PHASE: match self.phase {
                    SandboxPhase::Agent => "agent",
                    SandboxPhase::Verifier => "verifier",
                },
            },
            "HostConfig": host,
        })
    }

    /// Log directories to create, leaving anything the caller mounted alone.
    fn log_dirs(&self) -> Vec<&'static str> {
        LOG_DIRS
            .into_iter()
            .filter(|dir| {
                !self
                    .mounts
                    .iter()
                    .any(|m| std::path::Path::new(dir).starts_with(&m.dst))
            })
            .collect()
    }
}

/// Owns one container. Dropping it hands it to the reaper.
pub(super) struct Container {
    api: Api,
    reaper: Arc<Reaper>,
    pub id: String,
    buried: AtomicBool,
}

impl Container {
    pub async fn boot(api: &Api, reaper: &Arc<Reaper>, key: &Key) -> Result<Self> {
        let created: Value = api
            .json(Method::POST, "/containers/create", Some(&key.spec()))
            .await
            .context("create container")?;
        let container = Self {
            api: api.clone(),
            reaper: reaper.clone(),
            id: created["Id"]
                .as_str()
                .context("container has no Id")?
                .to_owned(),
            buried: AtomicBool::new(false),
        };
        let started = async {
            let dirs = key.log_dirs();
            if !dirs.is_empty() {
                archive::make_dirs(api, &container.id, &dirs).await?;
            }
            let path = format!("/containers/{}/start", container.id);
            api.call(Method::POST, &path, None).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = started {
            container.remove().await?;
            return Err(error.context("start container"));
        }
        Ok(container)
    }

    pub async fn is_running(&self) -> Result<bool> {
        match self.api.get(&format!("/containers/{}/json", self.id)).await {
            Ok(state) => Ok(state["State"]["Running"] == true),
            Err(e) if has_status(&e, StatusCode::NOT_FOUND) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Starts the removal without waiting for it.
    pub fn bury(&self) -> Removal {
        self.buried.store(true, Ordering::Release);
        self.reaper.bury(&self.id)
    }

    /// Returns once the container is gone.
    pub async fn remove(&self) -> Result<()> {
        if self.buried.load(Ordering::Acquire) {
            return self.reaper.settle(&self.id).await;
        }
        self.bury().wait().await
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if !*self.buried.get_mut() || self.reaper.has_failed(&self.id) {
            self.reaper.bury(&self.id);
        }
    }
}

#[test]
fn containers_disable_core_dumps_in_both_phases() {
    for phase in [SandboxPhase::Agent, SandboxPhase::Verifier] {
        let request = SandboxRequest {
            phase,
            network: NetworkPolicy::None,
            ..Default::default()
        };
        let spec = Key::new(&request, "image".into()).unwrap().spec();
        assert_eq!(
            spec["HostConfig"]["Ulimits"],
            json!([{"Name": "core", "Soft": 0, "Hard": 0}])
        );
    }
}

pub(super) type Slot = Arc<tokio::sync::Mutex<Option<Container>>>;

/// Idle containers, at most one per key. A slot's lock is held while it boots, so
/// a checkout that arrives early waits for that boot instead of starting another.
pub(super) struct WarmPool {
    slots: Mutex<HashMap<Key, Slot>>,
    pub capacity: usize,
}

impl WarmPool {
    pub fn new(capacity: usize) -> Self {
        Self {
            slots: Mutex::default(),
            capacity,
        }
    }

    /// Reserves a slot to boot into, or `None` when full or already warm. It comes
    /// locked, so nobody can see it before its boot has ended.
    pub fn reserve(&self, key: &Key) -> Option<(Slot, OwnedMutexGuard<Option<Container>>)> {
        let mut slots = self.slots.lock().expect("warm pool");
        if slots.len() >= self.capacity || slots.contains_key(key) {
            return None;
        }
        let slot = Slot::default();
        let guard = slot.clone().try_lock_owned().expect("new slot");
        slots.insert(key.clone(), slot.clone());
        Some((slot, guard))
    }

    pub fn take(&self, key: &Key) -> Option<Slot> {
        self.slots.lock().expect("warm pool").remove(key)
    }

    /// Forgets one reservation, unless the key was reserved again since.
    pub fn release(&self, key: &Key, slot: &Slot) {
        let mut slots = self.slots.lock().expect("warm pool");
        if slots.get(key).is_some_and(|s| Arc::ptr_eq(s, slot)) {
            slots.remove(key);
        }
    }

    pub fn drain(&self, matches: impl Fn(&Key) -> bool) -> Vec<Slot> {
        let mut slots = self.slots.lock().expect("warm pool");
        slots
            .extract_if(|key, _| matches(key))
            .map(|(_, slot)| slot)
            .collect()
    }

    /// Slots that hold a container, and slots that are still waiting for one.
    pub fn idle_and_booting(&self) -> (u64, u64) {
        let slots = self.slots.lock().expect("warm pool");
        let idle = slots
            .values()
            .filter(|slot| slot.try_lock().is_ok_and(|held| held.is_some()))
            .count();
        (idle as u64, (slots.len() - idle) as u64)
    }
}
