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

use super::{
    LABEL_MANAGED, LABEL_PHASE, LABEL_RUN, LABEL_TRIAL,
    api::{Api, has_status},
    archive, image,
};
use crate::traits::{MountSpec, NetworkPolicy, SandboxPhase, SandboxRequest};

const LOG_DIRS: [&str; 4] = ["/logs", "/logs/agent", "/logs/verifier", "/logs/artifacts"];

/// PID 1 respawns its sleep, so killing every other process leaves the box usable.
const KEEPALIVE: &str = "while :; do sleep 86400 & wait $!; done";

/// Everything that is baked into a container at creation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    image: String,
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

/// Owns one container: dropping it without `remove` still deletes it.
pub(super) struct Container {
    api: Api,
    pub id: String,
    removed: AtomicBool,
}

impl Container {
    pub async fn boot(api: &Api, key: &Key) -> Result<Self> {
        let created: Value = api
            .json(Method::POST, "/containers/create", Some(&key.spec()))
            .await
            .context("create container")?;
        let container = Self {
            api: api.clone(),
            id: created["Id"]
                .as_str()
                .context("container has no Id")?
                .to_owned(),
            removed: AtomicBool::new(false),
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

    pub async fn remove(&self) -> Result<()> {
        if !self.removed.load(Ordering::Acquire) {
            self.api.remove(&self.id).await?;
            self.removed.store(true, Ordering::Release);
        }
        Ok(())
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if *self.removed.get_mut() {
            return;
        }
        let (api, id) = (self.api.clone(), std::mem::take(&mut self.id));
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Err(error) = api.remove(&id).await {
                        tracing::warn!(%id, %error, "failed to remove dropped container");
                    }
                });
            }
            Err(_) => tracing::warn!(%id, "container leaked: dropped outside the runtime"),
        }
    }
}

type Slot = Arc<tokio::sync::Mutex<Option<Container>>>;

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

    /// Reserves a slot to boot into, or `None` when full or already warm.
    pub fn reserve(&self, key: &Key) -> Option<Slot> {
        let mut slots = self.slots.lock().expect("warm pool");
        if slots.len() >= self.capacity || slots.contains_key(key) {
            return None;
        }
        let slot = Slot::default();
        slots.insert(key.clone(), slot.clone());
        Some(slot)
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

    pub fn len(&self) -> usize {
        self.slots.lock().expect("warm pool").len()
    }
}
