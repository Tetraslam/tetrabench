use crate::{
    DockerEngine, EngineHealth, EngineKind, LocalNsEngine, ModalEngine, PluginEngine,
    SandboxEngine, SshEngine,
};
use anyhow::{Result, anyhow};
use std::{env, path::PathBuf, sync::Arc, time::Duration};

/// Commands are argv, never shell fragments. A registry lives for the lifetime
/// of the scheduler: replacing it per trial loses both pools and cancellation.
pub struct EngineConfig {
    pub ssh_host: String,
    pub plugin: PathBuf,
    pub plugin_args: Vec<String>,
    pub harbor: PathBuf,
    pub harbor_args: Vec<String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        let (harbor, harbor_args) = match env::var_os("TB_HARBOR_BRIDGE") {
            Some(program) => (program.into(), vec![]),
            None => (
                "uv".into(),
                vec![
                    "run".into(),
                    "--script".into(),
                    concat!(env!("CARGO_MANIFEST_DIR"), "/src/plugin/harbor_bridge.py").into(),
                ],
            ),
        };
        Self {
            ssh_host: env::var("TB_SSH_HOST").unwrap_or_default(),
            plugin: env::var_os("TB_ENGINE_PLUGIN").unwrap_or_default().into(),
            plugin_args: vec![],
            harbor,
            harbor_args,
        }
    }
}

#[derive(Clone)]
pub struct EngineRegistry {
    local_ns: Arc<LocalNsEngine>,
    docker: Arc<DockerEngine>,
    modal: Arc<ModalEngine>,
    ssh: Arc<SshEngine>,
    plugin: Arc<PluginEngine>,
    harbor: Arc<PluginEngine>,
}

impl Default for EngineRegistry {
    fn default() -> Self {
        Self::new(EngineConfig::default())
    }
}

impl EngineRegistry {
    pub fn new(config: EngineConfig) -> Self {
        Self::with_docker(config, DockerEngine::default().wait_on_destroy())
    }

    /// Enable background removal only for a lifecycle owner that calls
    /// `docker().shutdown()` before exiting the runtime.
    pub fn for_daemon() -> Self {
        Self::with_docker(EngineConfig::default(), DockerEngine::default())
    }

    fn with_docker(config: EngineConfig, docker: DockerEngine) -> Self {
        Self {
            local_ns: Arc::default(),
            docker: Arc::new(docker),
            modal: Arc::default(),
            ssh: Arc::new(SshEngine::new(config.ssh_host)),
            plugin: Arc::new(PluginEngine::new(config.plugin, config.plugin_args)),
            harbor: Arc::new(PluginEngine::harbor(config.harbor, config.harbor_args)),
        }
    }

    pub fn engines(&self) -> [Arc<dyn SandboxEngine>; 6] {
        [
            self.local_ns.clone(),
            self.docker.clone(),
            self.modal.clone(),
            self.ssh.clone(),
            self.plugin.clone(),
            self.harbor.clone(),
        ]
    }

    pub fn get(&self, name: &str) -> Result<Arc<dyn SandboxEngine>> {
        self.engines()
            .into_iter()
            .find(|engine| engine.kind() == name)
            .ok_or_else(|| anyhow!("unknown sandbox engine: {name}"))
    }

    /// An unreachable remote backend must not block the daemon's engines view.
    pub async fn health(&self, budget: Duration) -> Vec<EngineHealth> {
        futures_util::future::join_all(self.engines().into_iter().map(|engine| async move {
            let error = match tokio::time::timeout(budget, engine.health()).await {
                Ok(Ok(health)) => return health,
                Ok(Err(_)) => "engine health check failed",
                Err(_) => "engine health check timed out",
            };
            EngineHealth {
                kind: engine.kind().into(),
                error: Some(error.into()),
                ..Default::default()
            }
        }))
        .await
    }

    pub fn resolve(&self, kind: EngineKind) -> Result<Arc<dyn SandboxEngine>> {
        self.get(kind.as_str())
    }

    pub fn docker(&self) -> &DockerEngine {
        &self.docker
    }
    pub fn modal(&self) -> &ModalEngine {
        &self.modal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_ssh_host_needs_configuration() -> Result<()> {
        let health = SshEngine::new("").health().await?;
        let status: tb_core::EngineStatus = health.into();
        assert!(!status.configured && !status.available);
        assert_eq!(
            status.error.as_deref(),
            Some("Not configured — set TB_SSH_HOST=<user@host>")
        );
        Ok(())
    }

    #[test]
    fn routing_preserves_shared_lifecycle() -> Result<()> {
        let registry = EngineRegistry::default();
        for name in ["local-ns", "docker", "modal", "ssh", "plugin", "harbor"] {
            let engine = registry.get(name)?;
            assert_eq!(engine.kind(), name);
            assert!(Arc::ptr_eq(&engine, &registry.clone().get(name)?));
        }
        assert!(registry.get("typo").is_err());
        assert!(Arc::ptr_eq(
            &registry.resolve(EngineKind::Docker)?,
            &registry.get("docker")?
        ));
        Ok(())
    }
}
