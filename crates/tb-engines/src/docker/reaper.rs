//! Tracked container removal, and the tasks that boot and remove containers.
//!
//! Each runs in its own task, so a dropped caller cannot interrupt it. A removal
//! stays listed until the container is gone, and failures can be retried.

use std::{
    collections::HashMap,
    future::poll_fn,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Result, anyhow, ensure};
use futures_util::future::join_all;
use tokio::{
    runtime::Handle,
    sync::{OwnedRwLockReadGuard, RwLock, watch},
    task::JoinSet,
};

use super::api::Api;

/// One removal, which any number of callers can wait for.
#[derive(Clone)]
pub(super) struct Removal(watch::Receiver<Option<Result<(), String>>>);

impl Removal {
    pub async fn wait(mut self) -> Result<()> {
        let result = match self.0.wait_for(Option::is_some).await {
            Ok(result) => result.clone(),
            Err(_) => None,
        };
        result
            .unwrap_or_else(|| Err("container removal was interrupted".into()))
            .map_err(|error| anyhow!(error))
    }

    fn failed(&self) -> bool {
        match &*self.0.borrow() {
            Some(result) => result.is_err(),
            // The task died with its runtime.
            None => self.0.has_changed().is_err(),
        }
    }
}

pub(super) struct Reaper {
    api: Api,
    removals: Mutex<HashMap<String, Removal>>,
    /// Read-locked by each boot until its container is owned or listed here.
    boots: Arc<RwLock<()>>,
    closed: AtomicBool,
    /// Each task keeps the reaper alive, so this is never dropped with work in it.
    tasks: Mutex<JoinSet<()>>,
    /// A `JoinSet` remembers one waker, so only one caller may join at a time.
    joining: tokio::sync::Mutex<()>,
}

impl Reaper {
    pub fn new(api: Api) -> Self {
        Self {
            api,
            removals: Mutex::default(),
            boots: Arc::default(),
            closed: AtomicBool::new(false),
            tasks: Mutex::default(),
            joining: tokio::sync::Mutex::default(),
        }
    }

    /// Taken before a boot is spawned, so `drain` cannot overlook a queued one.
    pub async fn boot_permit(&self) -> Result<OwnedRwLockReadGuard<()>> {
        let permit = self.boots.clone().read_owned().await;
        ensure!(
            !self.closed.load(Ordering::Acquire),
            "docker engine is shut down"
        );
        Ok(permit)
    }

    /// `work` must hold the reaper, see `tasks`.
    pub fn spawn(&self, runtime: &Handle, work: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks.lock().expect("docker tasks");
        while tasks.try_join_next().is_some() {}
        tasks.spawn_on(work, runtime);
    }

    /// Starts removing a container, or joins the removal already under way.
    pub fn bury(self: &Arc<Self>, id: &str) -> Removal {
        let mut removals = self.removals.lock().expect("removals");
        if let Some(removal) = removals.get(id)
            && !removal.failed()
        {
            return removal.clone();
        }
        let (done, removal) = watch::channel(None);
        let removal = Removal(removal);
        removals.insert(id.to_owned(), removal.clone());
        drop(removals);

        let Ok(runtime) = Handle::try_current() else {
            tracing::warn!(%id, "container dropped outside the runtime");
            done.send_replace(Some(Err(format!(
                "container {id} was dropped outside the runtime"
            ))));
            return removal;
        };
        let (reaper, id) = (self.clone(), id.to_owned());
        self.spawn(&runtime, async move {
            let result = reaper.api.remove(&id).await;
            match &result {
                Ok(()) => {
                    reaper.removals.lock().expect("removals").remove(&id);
                }
                Err(error) => tracing::warn!(%id, "cannot remove container: {error:#}"),
            }
            done.send_replace(Some(
                result.map_err(|error| format!("remove container {id}: {error:#}")),
            ));
        });
        removal
    }

    /// Waits for a container handed over earlier, retrying if that removal failed.
    pub async fn settle(self: &Arc<Self>, id: &str) -> Result<()> {
        if !self.ids().iter().any(|listed| listed == id) {
            return Ok(());
        }
        self.bury(id).wait().await
    }

    pub fn has_failed(&self, id: &str) -> bool {
        let removals = self.removals.lock().expect("removals");
        removals.get(id).is_some_and(Removal::failed)
    }

    pub fn ids(&self) -> Vec<String> {
        let removals = self.removals.lock().expect("removals");
        removals.keys().cloned().collect()
    }

    #[cfg(test)]
    pub fn running(&self) -> usize {
        self.tasks.lock().expect("docker tasks").len()
    }

    pub fn len(&self) -> usize {
        self.removals.lock().expect("removals").len()
    }

    /// Waits for every removal listed now, including those of abandoned boots.
    pub async fn drain(self: &Arc<Self>) -> Result<()> {
        drop(self.boots.write().await);
        let ids = self.ids();
        let results = join_all(ids.iter().map(|id| self.bury(id).wait())).await;
        let errors: Vec<String> = results
            .into_iter()
            .filter_map(|result| result.err().map(|error| error.to_string()))
            .collect();
        ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(())
    }

    /// Refuses further boots, then waits until no removal or task is left.
    pub async fn close(self: &Arc<Self>) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        let drained = self.drain().await;
        let _turn = self.joining.lock().await;
        // Joined in place: taking the set out would abort it if we were dropped.
        while poll_fn(|cx| self.tasks.lock().expect("docker tasks").poll_join_next(cx))
            .await
            .is_some()
        {}
        drained
    }
}
