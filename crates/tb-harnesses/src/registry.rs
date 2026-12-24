//! Pinned harness identities shared by invocation builders and the layer cache.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use tb_core::AtifTrajectory;

use crate::{
    adapters,
    auth::{Provider, ProviderAuth},
    mods::SecretStaging,
    parsers::{self, StreamParser, TokenUsage},
};

/// Paths refer to the agent's filesystem. Never put credentials into `env`;
/// the engine adds secret bindings separately at spawn.
#[derive(Clone)]
pub struct HarnessRunContext {
    pub model: String,
    pub instruction: String,
    pub instruction_file: PathBuf,
    pub workdir: PathBuf,
    pub custom_command: Option<String>,
    pub binary: Option<PathBuf>,
    pub config_root: Option<PathBuf>,
    /// Public config files keyed relative to `config_root`, never host paths.
    pub config_files: BTreeMap<PathBuf, Vec<u8>>,
    pub env: BTreeMap<String, String>,
    pub extra_args: Vec<String>,
}

impl HarnessRunContext {
    /// Bind routing before building an invocation. Only the endpoint goes
    /// into public config. The engine injects `secrets.env` at agent spawn.
    pub fn bind_provider(
        &mut self,
        harness: &dyn AgentHarness,
        route: &ProviderAuth,
        secrets: &mut SecretStaging,
    ) -> Result<()> {
        let (provider, model) = crate::auth::split_model(&self.model);
        anyhow::ensure!(
            provider == route.provider.id() && model == route.model,
            "provider binding does not match the requested model"
        );
        let endpoint = match route.provider {
            Provider::LiteLlm => Some("LITELLM_BASE_URL"),
            Provider::Llama => Some("LLAMA_BASE_URL"),
            _ => None,
        };
        if let Some(name) = endpoint {
            crate::auth::validate_endpoint(&route.base_url)?;
            self.env.insert(name.into(), route.base_url.clone());
        }
        let key = match (harness.name(), route.provider) {
            ("codex", Provider::OpenAi) => Some("CODEX_API_KEY"),
            _ => route.provider.key_env(),
        };
        if let (Some(key), Some(secret)) = (key, &route.api_key) {
            secrets.env.insert(key.into(), secret.clone());
        }
        Ok(())
    }
}

impl Default for HarnessRunContext {
    fn default() -> Self {
        Self {
            model: String::new(),
            instruction: String::new(),
            instruction_file: "/instruction.md".into(),
            workdir: "/workspace".into(),
            custom_command: None,
            binary: None,
            config_root: None,
            config_files: BTreeMap::new(),
            env: BTreeMap::new(),
            extra_args: vec![],
        }
    }
}

#[derive(Clone, Default)]
pub struct HarnessInvocation {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub files: BTreeMap<PathBuf, Vec<u8>>,
    pub workdir: PathBuf,
}

pub trait AgentHarness: Send + Sync {
    fn name(&self) -> &'static str;
    fn default_version(&self) -> &'static str;
    fn binary(&self) -> &'static str {
        self.name()
    }
    fn package(&self) -> Option<&'static str> {
        None
    }
    fn build_invocation(&self, ctx: &HarnessRunContext) -> Result<HarnessInvocation>;
    fn create_stream_parser(&self) -> Box<dyn StreamParser + Send> {
        parsers::create_parser(self.name())
    }
    fn finalize_trajectory(
        &self,
        raw_log: &str,
        extra_files: &Path,
    ) -> Result<(AtifTrajectory, TokenUsage)> {
        parsers::finalize(self.name(), self.default_version(), raw_log, extra_files)
    }
}

struct Builtin {
    name: &'static str,
    version: &'static str,
    binary: &'static str,
    package: Option<&'static str>,
}

impl AgentHarness for Builtin {
    fn name(&self) -> &'static str {
        self.name
    }
    fn default_version(&self) -> &'static str {
        self.version
    }
    fn binary(&self) -> &'static str {
        self.binary
    }
    fn package(&self) -> Option<&'static str> {
        self.package
    }
    fn build_invocation(&self, ctx: &HarnessRunContext) -> Result<HarnessInvocation> {
        for name in ["LLAMA_BASE_URL", "LITELLM_BASE_URL"] {
            if let Some(url) = ctx.env.get(name).filter(|url| !url.is_empty()) {
                crate::auth::validate_endpoint(url)?;
            }
        }
        let mut invocation = adapters::build(self.name, ctx)?;
        if !ctx.config_files.is_empty() {
            let root = ctx
                .config_root
                .as_deref()
                .filter(|p| p.is_absolute())
                .ok_or_else(|| anyhow!("config files require an absolute sandbox config root"))?;
            for (name, bytes) in &ctx.config_files {
                crate::mods::relative(name)?;
                invocation
                    .files
                    .entry(root.join(name))
                    .or_insert_with(|| bytes.clone());
            }
        }
        Ok(invocation)
    }
}

static BUILTINS: &[Builtin] = &[
    Builtin {
        name: "opencode",
        version: "2.6.7",
        binary: "opencode",
        package: Some("@opencode/cli"),
    },
    Builtin {
        name: "claude-code",
        version: "2.1.358",
        binary: "claude",
        package: Some("@anthropic-ai/claude-code"),
    },
    Builtin {
        name: "codex",
        version: "0.180.0",
        binary: "codex",
        package: Some("@openai/codex"),
    },
    Builtin {
        name: "pi",
        version: "1.11.0",
        binary: "pi",
        package: Some("@earendil-works/pi-coding-agent"),
    },
    Builtin {
        name: "oracle",
        version: "builtin",
        binary: "bash",
        package: None,
    },
    Builtin {
        name: "custom",
        version: "builtin",
        binary: "bash",
        package: None,
    },
];

pub fn harnesses() -> impl Iterator<Item = &'static dyn AgentHarness> {
    BUILTINS.iter().map(|h| h as &dyn AgentHarness)
}

pub fn lookup(name: &str) -> Result<&'static dyn AgentHarness> {
    harnesses()
        .find(|h| h.name() == name)
        .ok_or_else(|| anyhow!("unknown harness: {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SecretString;

    #[test]
    fn codex_openai_credentials_are_spawn_only() -> Result<()> {
        let mut ctx = HarnessRunContext {
            model: "openai/gpt-6.3-astra".into(),
            ..Default::default()
        };
        let route = ProviderAuth {
            provider: Provider::OpenAi,
            model: "gpt-6.3-astra".into(),
            base_url: Provider::OpenAi.default_base_url().into(),
            api_key: Some(SecretString::new("private".into())),
        };
        let mut secrets = SecretStaging::default();
        let codex = lookup("codex")?;
        ctx.bind_provider(codex, &route, &mut secrets)?;
        assert_eq!(secrets.env["CODEX_API_KEY"].expose(), "private");
        assert!(
            !codex
                .build_invocation(&ctx)?
                .env
                .contains_key("CODEX_API_KEY")
        );
        ctx.model = "litellm/other".into();
        assert!(ctx.bind_provider(codex, &route, &mut secrets).is_err());
        Ok(())
    }
}
