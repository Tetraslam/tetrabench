//! Task directories: `task.toml` parsing, discovery, and validation.
//!
//! The Harbor half of the schema mirrors `harbor.models.task.config` 0.22 (schema 1.4),
//! including its legacy spellings (`version`, `memory`, `storage`, `allow_internet`).
//! Fields we do not know are kept in each table's `extra` map and survive a round trip.
//! Tetrabench adds `[grader]`, `[perf_gates]`, `[local_ns]`, and `[mutants]`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use rayon::prelude::*;
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::config::EngineKind;

pub const TASK_FILE: &str = "task.toml";
pub const INSTRUCTION_FILE: &str = "instruction.md";
pub const SUITE_FILE: &str = "suite.toml";
pub const DEFAULT_SCHEMA_VERSION: &str = "1.4";

const MAIN_SERVICE: &str = "main";
const COMPOSE_FILES: [&str; 2] = ["docker-compose.yaml", "docker-compose.yml"];
const HASH_IGNORED: [&str; 3] = [".git", "__pycache__", ".DS_Store"];

/// The task directory's name. Safe to use as a single path component.
pub type TaskId = String;

/// Fields present in the file that this version does not model.
pub type Extra = BTreeMap<String, toml::Value>;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskError {
    #[error("{}: {message}", .path.display())]
    Io { path: PathBuf, message: String },
    #[error("{}: {message}", .path.display())]
    Parse { path: PathBuf, message: String },
    #[error("{}: missing instruction.md", .path.display())]
    MissingInstruction { path: PathBuf },
    #[error("no task matches `{selector}`")]
    NotFound { selector: String },
    #[error("unknown suite `@{name}`")]
    SuiteNotFound { name: String },
    #[error("invalid glob `{pattern}`: {message}")]
    InvalidGlob { pattern: String, message: String },
    #[error("duplicate task id `{id}`: {} and {}", .first.display(), .second.display())]
    DuplicateId {
        id: TaskId,
        first: PathBuf,
        second: PathBuf,
    },
}

impl TaskError {
    fn io(path: &Path, error: impl fmt::Display) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        }
    }

    fn parse(path: &Path, error: impl fmt::Display) -> Self {
        Self::Parse {
            path: path.to_path_buf(),
            message: error.to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Harbor schema
// ---------------------------------------------------------------------------

/// The full contents of a `task.toml`.
///
/// Use [`TaskConfig::parse`] rather than raw serde so legacy fields are migrated.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_step_reward_strategy: Option<MultiStepRewardStrategy>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<PackageInfo>,
    /// Free-form in Harbor, so it stays untyped here. See [`TaskConfig::tags`].
    #[serde(skip_serializing_if = "toml::Table::is_empty")]
    pub metadata: toml::Table,
    pub agent: AgentConfig,
    pub verifier: VerifierConfig,
    pub environment: EnvironmentConfig,
    pub solution: SolutionConfig,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<StepConfig>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub grader: Option<GraderSpec>,
    /// `[[perf_gates]]`, or a `[perf_gates]` table keyed by metric.
    #[serde(deserialize_with = "keyed_list", skip_serializing_if = "Vec::is_empty")]
    pub perf_gates: Vec<PerfGate>,
    #[serde(alias = "local-ns", skip_serializing_if = "Option::is_none")]
    pub local_ns: Option<LocalNsSpec>,
    /// `[[mutants]]`, or a `[mutants]` table keyed by id. A bare string is a patch path.
    #[serde(deserialize_with = "keyed_list", skip_serializing_if = "Vec::is_empty")]
    pub mutants: Vec<MutantSpec>,

    #[serde(flatten)]
    pub extra: Extra,
}

impl TaskConfig {
    /// Parses `task.toml` text and migrates Harbor's legacy fields.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut config: Self = toml::from_str(text).map_err(|error| error.to_string())?;
        if let Some(version) = config.extra.remove("version")
            && config.schema_version.is_none()
        {
            config.schema_version = Some(match version {
                toml::Value::String(version) => version,
                other => other.to_string(),
            });
        }
        config.environment.migrate("environment")?;
        if let Some(environment) = &mut config.verifier.environment {
            environment.migrate("verifier.environment")?;
        }
        for step in &mut config.steps {
            if let Some(environment) = &mut step.verifier.environment {
                environment.migrate(&format!("steps.{}.verifier.environment", step.name))?;
            }
        }
        Ok(config)
    }

    pub fn schema_version(&self) -> &str {
        self.schema_version
            .as_deref()
            .unwrap_or(DEFAULT_SCHEMA_VERSION)
    }

    /// `metadata.tags` followed by `task.keywords`, without repeats.
    pub fn tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = Vec::new();
        let mut push = |tag: &str| {
            let tag = tag.trim();
            if !tag.is_empty() && !tags.iter().any(|seen| seen.eq_ignore_ascii_case(tag)) {
                tags.push(tag.to_owned());
            }
        };
        match self.metadata.get("tags") {
            Some(toml::Value::Array(values)) => {
                values
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .for_each(&mut push);
            }
            Some(toml::Value::String(tag)) => push(tag),
            _ => {}
        }
        if let Some(task) = &self.task {
            task.keywords.iter().for_each(|tag| push(tag));
        }
        tags
    }

    /// The grader to run: `[grader]` or the default script grader, with top-level
    /// `perf_gates` appended to its own gates.
    pub fn effective_grader(&self) -> GraderSpec {
        let mut grader = self.grader.clone().unwrap_or_default();
        grader.perf_gates.extend(self.perf_gates.iter().cloned());
        grader
    }

    /// The environment for a dedicated verifier, or `None` when it shares the agent's.
    /// Steps inherit from the task the same way Harbor does.
    pub fn verifier_environment<'a>(
        &'a self,
        step: Option<&'a StepConfig>,
    ) -> Option<&'a EnvironmentConfig> {
        let mode = step
            .and_then(|step| step.verifier.declared_mode())
            .or_else(|| self.verifier.declared_mode())
            .unwrap_or_default();
        if mode == VerifierEnvironmentMode::Shared {
            return None;
        }
        step.and_then(|step| step.verifier.environment.as_ref())
            .or(self.verifier.environment.as_ref())
            .or(Some(&self.environment))
    }

    fn metadata_str(&self, key: &str) -> Option<String> {
        self.metadata
            .get(key)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkMode {
    NoNetwork,
    #[default]
    Public,
    Allowlist,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskOs {
    #[default]
    Linux,
    Windows,
}

impl<'de> Deserialize<'de> for TaskOs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.to_ascii_lowercase().as_str() {
            "linux" => Ok(Self::Linux),
            "windows" => Ok(Self::Windows),
            _ => Err(D::Error::custom(format!(
                "unknown os `{value}`, expected `linux` or `windows`"
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerifierEnvironmentMode {
    #[default]
    Shared,
    Separate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MultiStepRewardStrategy {
    #[default]
    Mean,
    Final,
}

/// A username or numeric uid.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserSpec {
    Uid(u32),
    Name(String),
}

/// Minimum step reward: one number for `reward`, or a threshold per key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MinReward {
    Reward(f64),
    Keys(BTreeMap<String, f64>),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Author {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PackageInfo {
    /// Registry name in `org/name` form.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<Author>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SolutionConfig {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<UserSpec>,
    /// Overrides the environment's policy during the agent phase.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_mode: Option<NetworkMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VerifierConfig {
    pub timeout_sec: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<UserSpec>,
    /// Overrides the environment's policy during the verifier phase.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_mode: Option<NetworkMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_mode: Option<VerifierEnvironmentMode>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<EnvironmentConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub collect: Vec<CollectHook>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for VerifierConfig {
    fn default() -> Self {
        Self {
            timeout_sec: 600.0,
            user: None,
            network_mode: None,
            allowed_hosts: None,
            environment_mode: None,
            env: BTreeMap::new(),
            environment: None,
            collect: Vec::new(),
            extra: Extra::new(),
        }
    }
}

impl VerifierConfig {
    fn declared_mode(&self) -> Option<VerifierEnvironmentMode> {
        self.environment_mode.or(self
            .environment
            .as_ref()
            .map(|_| VerifierEnvironmentMode::Separate))
    }
}

/// A command run in a compose service after the agent finishes, before artifacts are copied.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectHook {
    pub command: String,
    #[serde(default = "main_service")]
    pub service: String,
    #[serde(default = "sixty")]
    pub timeout_sec: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<UserSpec>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for CollectHook {
    fn default() -> Self {
        Self {
            command: String::new(),
            service: main_service(),
            timeout_sec: sixty(),
            user: None,
            extra: Extra::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvironmentConfig {
    pub build_timeout_sec: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docker_image: Option<String>,
    pub os: TaskOs,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(
        deserialize_with = "whole_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory_mb: Option<u64>,
    #[serde(
        deserialize_with = "whole_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub storage_mb: Option<u64>,
    #[serde(
        deserialize_with = "whole_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub gpus: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_types: Option<Vec<String>>,
    /// `None` means unset. Use [`EnvironmentConfig::network`] for the effective policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_mode: Option<NetworkMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills_dir: Option<String>,
    /// Deprecated in Harbor; migrated to `network_mode`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_internet: Option<bool>,
    /// Deprecated in Harbor; migrated to `memory_mb`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<toml::Value>,
    /// Deprecated in Harbor; migrated to `storage_mb`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<toml::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tpu: Option<TpuSpec>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<HealthcheckConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for EnvironmentConfig {
    fn default() -> Self {
        Self {
            build_timeout_sec: 600.0,
            docker_image: None,
            os: TaskOs::Linux,
            cpus: None,
            memory_mb: None,
            storage_mb: None,
            gpus: None,
            gpu_types: None,
            network_mode: None,
            allowed_hosts: None,
            workdir: None,
            skills_dir: None,
            allow_internet: None,
            memory: None,
            storage: None,
            tpu: None,
            env: BTreeMap::new(),
            healthcheck: None,
            mcp_servers: Vec::new(),
            extra: Extra::new(),
        }
    }
}

impl EnvironmentConfig {
    pub fn network(&self) -> NetworkMode {
        self.network_mode.unwrap_or_default()
    }

    fn migrate(&mut self, field: &str) -> Result<(), String> {
        if self.network_mode.is_none() && self.allowed_hosts.is_none() {
            self.network_mode = self.allow_internet.map(|allowed| {
                if allowed {
                    NetworkMode::Public
                } else {
                    NetworkMode::NoNetwork
                }
            });
        }
        migrate_size(field, "memory", self.memory.as_ref(), &mut self.memory_mb)?;
        migrate_size(
            field,
            "storage",
            self.storage.as_ref(),
            &mut self.storage_mb,
        )
    }
}

fn migrate_size(
    table: &str,
    name: &str,
    legacy: Option<&toml::Value>,
    current: &mut Option<u64>,
) -> Result<(), String> {
    // Harbor ignores non-string values here.
    let Some(text) = legacy.and_then(toml::Value::as_str) else {
        return Ok(());
    };
    let megabytes = parse_size_mb(text)
        .ok_or_else(|| format!("{table}.{name}: invalid size `{text}`, expected `1G` or `512M`"))?;
    match *current {
        Some(existing) if existing != megabytes => Err(format!(
            "{table}: `{name} = \"{text}\"` conflicts with `{name}_mb = {existing}`"
        )),
        _ => {
            *current = Some(megabytes);
            Ok(())
        }
    }
}

fn parse_size_mb(text: &str) -> Option<u64> {
    let text = text.trim();
    let unit = text.chars().next_back()?;
    let scale = match unit.to_ascii_uppercase() {
        'G' => 1024.0,
        'M' => 1.0,
        'K' => 1.0 / 1024.0,
        _ => return None,
    };
    let value: f64 = text[..text.len() - 1].trim().parse().ok()?;
    let megabytes = value * scale;
    (megabytes.is_finite() && megabytes >= 0.0).then_some(megabytes as u64)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TpuSpec {
    #[serde(rename = "type")]
    pub kind: String,
    /// `NxM` or `NxMxK`.
    pub topology: String,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HealthcheckConfig {
    pub command: String,
    #[serde(default = "five")]
    pub interval_sec: f64,
    #[serde(default = "thirty")]
    pub timeout_sec: f64,
    #[serde(default)]
    pub start_period_sec: f64,
    #[serde(default = "five")]
    pub start_interval_sec: f64,
    #[serde(default = "three")]
    pub retries: u32,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for HealthcheckConfig {
    fn default() -> Self {
        Self {
            command: String::new(),
            interval_sec: five(),
            timeout_sec: thirty(),
            start_period_sec: 0.0,
            start_interval_sec: five(),
            retries: three(),
            extra: Extra::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpTransport {
    Stdio,
    #[default]
    Sse,
    #[serde(alias = "http")]
    StreamableHttp,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// An extra file or directory to keep. A bare string in TOML sets only `source`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "ArtifactRepr")]
pub struct ArtifactConfig {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ArtifactRepr {
    Source(String),
    Table {
        source: String,
        #[serde(default)]
        destination: Option<String>,
        #[serde(default)]
        exclude: Vec<String>,
        #[serde(default)]
        service: Option<String>,
        #[serde(flatten)]
        extra: Extra,
    },
}

impl From<ArtifactRepr> for ArtifactConfig {
    fn from(repr: ArtifactRepr) -> Self {
        match repr {
            ArtifactRepr::Source(source) => Self {
                source,
                ..Self::default()
            },
            ArtifactRepr::Table {
                source,
                destination,
                exclude,
                service,
                extra,
            } => Self {
                source,
                destination,
                exclude,
                service,
                extra,
            },
        }
    }
}

/// One `[[steps]]` entry. Its files live in `steps/<name>/`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StepConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_reward: Option<MinReward>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactConfig>,
    #[serde(default)]
    pub agent: AgentConfig,
    #[serde(default)]
    pub verifier: VerifierConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<HealthcheckConfig>,
    #[serde(flatten)]
    pub extra: Extra,
}

// ---------------------------------------------------------------------------
// Tetrabench extensions
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GraderKind {
    /// Runs `tests/test.sh`, which writes `reward.json`.
    #[default]
    Script,
    /// Runs an inline command; exit status decides.
    Command,
    /// Applies [`PerfGate`]s to structured JSON output.
    Perf,
    /// Rubric scored by a model. Not deterministic.
    #[serde(alias = "llm_judge")]
    LlmJudge,
    /// Combines child graders.
    Composite,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GraderSpec {
    #[serde(alias = "type")]
    pub kind: GraderKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Shell command for `command` graders, and the benchmark command for `perf`.
    /// Accepts either a shell command string or an argv array (shell-quoted on load).
    #[serde(
        default,
        deserialize_with = "opt_string_or_argv",
        skip_serializing_if = "Option::is_none"
    )]
    pub command: Option<String>,
    /// JSON file holding metrics. Without it, `perf` reads the command's stdout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Falls back to `verifier.timeout_sec`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<f64>,
    /// In a composite, whether failing this child fails the trial.
    pub required: bool,
    /// In a composite, this child's share of the reward.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
    /// Rubric text for `llm-judge`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rubric: Option<String>,
    /// Rubric file for `llm-judge`, relative to the task directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rubric_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub samples: Option<u32>,
    /// Passing score for `llm-judge`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(
        alias = "gates",
        deserialize_with = "keyed_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub perf_gates: Vec<PerfGate>,
    /// Children of a `composite`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub graders: Vec<GraderSpec>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for GraderSpec {
    fn default() -> Self {
        Self {
            kind: GraderKind::Script,
            name: None,
            command: None,
            output: None,
            timeout_sec: None,
            required: true,
            weight: None,
            rubric: None,
            rubric_path: None,
            model: None,
            samples: None,
            threshold: None,
            env: BTreeMap::new(),
            perf_gates: Vec::new(),
            graders: Vec::new(),
            extra: Extra::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GateOp {
    #[serde(alias = "<")]
    Lt,
    #[default]
    #[serde(alias = "<=", alias = "le")]
    Lte,
    #[serde(alias = ">")]
    Gt,
    #[serde(alias = ">=", alias = "ge")]
    Gte,
}

impl GateOp {
    /// Always false when either side is NaN.
    pub fn compare(self, value: f64, threshold: f64) -> bool {
        match self {
            Self::Lt => value < threshold,
            Self::Lte => value <= threshold,
            Self::Gt => value > threshold,
            Self::Gte => value >= threshold,
        }
    }
}

impl fmt::Display for GateOp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Lt => "<",
            Self::Lte => "<=",
            Self::Gt => ">",
            Self::Gte => ">=",
        })
    }
}

/// A pass/fail bound on one metric. Misspelled keys are rejected, so a gate cannot
/// quietly lose its threshold.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerfGate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub metric: String,
    pub op: GateOp,
    pub threshold: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

impl PerfGate {
    pub fn passes(&self, value: f64) -> bool {
        self.op.compare(value, self.threshold)
    }
}

impl fmt::Display for PerfGate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} {} {}", self.metric, self.op, self.threshold)?;
        match &self.unit {
            Some(unit) => write!(formatter, " {unit}"),
            None => Ok(()),
        }
    }
}

/// Settings for the `local-ns` engine. Its presence marks the task as runnable there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalNsSpec {
    pub enabled: bool,
    /// Initial workspace, relative to the task. Defaults to `environment/workspace`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Root filesystem, relative to the task. Defaults to the host's, read-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rootfs: Option<String>,
    /// Working directory inside the sandbox.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// Commands run before the agent starts. A single string is accepted.
    #[serde(
        deserialize_with = "one_or_many",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub setup: Vec<String>,
    /// Host programs that must be on `PATH`.
    #[serde(
        deserialize_with = "one_or_many",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub requires: Vec<String>,
    /// Absolute host paths mounted read-only.
    #[serde(
        deserialize_with = "one_or_many",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub ro_binds: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for LocalNsSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            workspace: None,
            rootfs: None,
            workdir: None,
            setup: Vec::new(),
            requires: Vec::new(),
            ro_binds: Vec::new(),
            env: BTreeMap::new(),
            extra: Extra::new(),
        }
    }
}

/// A deliberately wrong solution the grader must reject, applied on top of the oracle.
///
/// Set exactly one of `patch`, `script`, or the `file` + `old` + `new` replacement.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MutantSpec {
    #[serde(alias = "name")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The gate expected to catch this mutant.
    #[serde(default, alias = "gate_id", skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// Unified diff, relative to the task directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    /// Shell script, relative to the task directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// Workspace-relative file to edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<String>,
    #[serde(default)]
    pub replace_all: bool,
}

/// List items that may also be written as a table keyed by name.
trait Keyed: DeserializeOwned {
    fn from_keyed(key: String, value: toml::Value) -> Result<Self, String>;
}

impl Keyed for PerfGate {
    fn from_keyed(key: String, value: toml::Value) -> Result<Self, String> {
        let toml::Value::Table(mut table) = value else {
            return Err(format!("perf gate `{key}` must be a table"));
        };
        let field = if table.contains_key("metric") {
            "name"
        } else {
            "metric"
        };
        if !table.contains_key(field) {
            table.insert(field.to_owned(), toml::Value::String(key.clone()));
        }
        table
            .try_into()
            .map_err(|error| format!("perf gate `{key}`: {error}"))
    }
}

impl Keyed for MutantSpec {
    fn from_keyed(key: String, value: toml::Value) -> Result<Self, String> {
        let mut table = match value {
            toml::Value::Table(table) => table,
            toml::Value::String(patch) => {
                return Ok(Self {
                    id: key,
                    patch: Some(patch),
                    ..Self::default()
                });
            }
            _ => {
                return Err(format!("mutant `{key}` must be a table or a patch path"));
            }
        };
        if !table.contains_key("id") && !table.contains_key("name") {
            table.insert("id".to_owned(), toml::Value::String(key.clone()));
        }
        table
            .try_into()
            .map_err(|error| format!("mutant `{key}`: {error}"))
    }
}

fn keyed_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Keyed,
{
    match toml::Value::deserialize(deserializer)? {
        toml::Value::Array(items) => items
            .into_iter()
            .map(|item| item.try_into().map_err(D::Error::custom))
            .collect(),
        toml::Value::Table(table) => table
            .into_iter()
            .map(|(key, value)| T::from_keyed(key, value).map_err(D::Error::custom))
            .collect(),
        other => Err(D::Error::custom(format!(
            "expected an array or table, found {}",
            other.type_str()
        ))),
    }
}

fn one_or_many<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Repr::deserialize(deserializer)? {
        Repr::One(value) => vec![value],
        Repr::Many(values) => values,
    })
}

fn shell_quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'/' | b'.' | b'_' | b'-' | b':' | b'=' | b'+' | b'@' | b','
                )
        })
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

fn opt_string_or_argv<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Shell(String),
        Argv(Vec<String>),
    }
    match Option::<Repr>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Repr::Shell(cmd)) => Ok(Some(cmd)),
        Some(Repr::Argv(argv)) => {
            if argv.is_empty() {
                return Err(D::Error::custom("grader command array must not be empty"));
            }
            let quoted = argv
                .iter()
                .map(|a| shell_quote_arg(a))
                .collect::<Vec<_>>()
                .join(" ");
            Ok(Some(quoted))
        }
    }
}

/// Accepts `2048` and `2048.0`, as Harbor's integer fields do.
fn whole_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    match Option::<toml::Value>::deserialize(deserializer)? {
        None => Ok(None),
        Some(toml::Value::Integer(value)) => u64::try_from(value)
            .map(Some)
            .map_err(|_| D::Error::custom("expected a non-negative integer")),
        Some(toml::Value::Float(value)) if value >= 0.0 && value.fract() == 0.0 && value < 9e15 => {
            Ok(Some(value as u64))
        }
        Some(_) => Err(D::Error::custom("expected a non-negative integer")),
    }
}

fn main_service() -> String {
    MAIN_SERVICE.to_owned()
}
fn three() -> u32 {
    3
}
fn five() -> f64 {
    5.0
}
fn thirty() -> f64 {
    30.0
}
fn sixty() -> f64 {
    60.0
}

// ---------------------------------------------------------------------------
// Loaded tasks
// ---------------------------------------------------------------------------

/// A parsed task directory.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskSpec {
    pub id: TaskId,
    /// `[task].name` when declared, otherwise the id.
    pub name: String,
    /// Canonical task directory.
    pub path: PathBuf,
    pub description: String,
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Prompt with leading canary lines removed. Empty for multi-step tasks, whose
    /// prompts come from [`TaskSpec::step_instruction`].
    pub instruction: String,
    pub config: TaskConfig,
}

impl TaskSpec {
    /// Loads a task from its directory or its `task.toml`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, TaskError> {
        Self::load_canonical(&task_dir(path.as_ref())?)
    }

    fn load_canonical(dir: &Path) -> Result<Self, TaskError> {
        let config = read_config(dir)?;
        let instruction = if config.steps.is_empty() {
            read_instruction(dir)?
        } else {
            String::new()
        };
        let id = dir_name(dir);
        let package = config.task.as_ref();
        Ok(Self {
            name: package.map_or_else(|| id.clone(), |package| package.name.clone()),
            description: package
                .map(|package| package.description.clone())
                .filter(|description| !description.is_empty())
                .or_else(|| config.metadata_str("description"))
                .unwrap_or_default(),
            tags: config.tags(),
            difficulty: config.metadata_str("difficulty"),
            category: config.metadata_str("category"),
            path: dir.to_path_buf(),
            id,
            instruction,
            config,
        })
    }

    pub fn step_instruction(&self, step: &str) -> Result<String, TaskError> {
        if !is_plain_name(step) || !self.config.steps.iter().any(|known| known.name == step) {
            return Err(TaskError::NotFound {
                selector: format!("{}/steps/{step}", self.id),
            });
        }
        read_instruction(&self.path.join("steps").join(step))
    }

    /// Validates against the files on disk without reparsing `task.toml`.
    pub fn validate(&self) -> TaskValidation {
        validate_config(&self.path, &self.config)
    }
}

/// Shorthand for [`TaskSpec::load`].
pub fn load_task(path: impl AsRef<Path>) -> Result<TaskSpec, TaskError> {
    TaskSpec::load(path)
}

fn task_dir(path: &Path) -> Result<PathBuf, TaskError> {
    let real = path
        .canonicalize()
        .map_err(|error| TaskError::io(path, error))?;
    if real.is_file()
        && real.file_name().is_some_and(|name| name == TASK_FILE)
        && let Some(parent) = real.parent()
    {
        return Ok(parent.to_path_buf());
    }
    Ok(real)
}

fn read_config(dir: &Path) -> Result<TaskConfig, TaskError> {
    let path = dir.join(TASK_FILE);
    let text = fs::read_to_string(&path).map_err(|error| TaskError::io(&path, error))?;
    TaskConfig::parse(&text).map_err(|error| TaskError::parse(&path, error))
}

fn read_instruction(dir: &Path) -> Result<String, TaskError> {
    let path = dir.join(INSTRUCTION_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => Ok(strip_canary(&text).to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(TaskError::MissingInstruction {
                path: dir.to_path_buf(),
            })
        }
        Err(error) => Err(TaskError::io(&path, error)),
    }
}

/// Drops leading benchmark canary comments and the blank lines after them.
fn strip_canary(text: &str) -> &str {
    let mut offset = 0;
    let mut in_canaries = true;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        in_canaries = in_canaries && is_canary(trimmed);
        if !in_canaries && !trimmed.is_empty() {
            break;
        }
        offset += line.len();
    }
    &text[offset..]
}

fn is_canary(line: &str) -> bool {
    let comment = line.starts_with('#') || (line.starts_with("<!--") && line.ends_with("-->"));
    comment && line.to_ascii_lowercase().contains("canary")
}

fn dir_name(dir: &Path) -> String {
    dir.file_name().map_or_else(
        || "task".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

// ---------------------------------------------------------------------------
// Suites
// ---------------------------------------------------------------------------

/// A named set of tasks: a directory, optionally narrowed by `suite.toml`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SuiteSpec {
    /// Defaults to the directory name.
    pub name: String,
    pub description: String,
    /// Suite directory; set on load.
    pub path: PathBuf,
    /// Paths, globs, or ids relative to the suite directory. Empty means every task in it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<String>,
    /// Globs matched against the task's id or path relative to the suite.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Keep tasks with any of these tags.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Drop tasks with any of these tags.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_tags: Vec<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl SuiteSpec {
    /// Loads a suite from its directory or its `suite.toml`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, TaskError> {
        let path = path.as_ref();
        let mut dir = path
            .canonicalize()
            .map_err(|error| TaskError::io(path, error))?;
        if dir.is_file() {
            dir.pop();
        }
        let file = dir.join(SUITE_FILE);
        let mut suite = match fs::read_to_string(&file) {
            Ok(text) => {
                toml::from_str::<Self>(&text).map_err(|error| TaskError::parse(&file, error))?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(TaskError::io(&file, error)),
        };
        if suite.name.is_empty() {
            suite.name = dir_name(&dir);
        }
        suite.path = dir;
        Ok(suite)
    }

    fn walk(&self) -> Result<Walk, TaskError> {
        let mut walk = Walk::default();
        if self.tasks.is_empty() {
            walk = walk_tasks(&self.path, None);
        }
        for entry in &self.tasks {
            let mut matched = if is_glob(entry) && !self.path.join(entry).exists() {
                walk_glob(entry, &self.path)?
            } else {
                match self.path.join(entry).canonicalize() {
                    Ok(path) => walk_tasks(&task_dir(&path)?, None),
                    Err(_) => walk_id(entry, &self.path),
                }
            };
            if matched.is_empty() {
                matched = walk_id(entry, &self.path);
            }
            if matched.is_empty() {
                return Err(TaskError::NotFound {
                    selector: format!("@{}/{entry}", self.name),
                });
            }
            walk.merge(matched);
        }
        for pattern in &self.exclude {
            let matcher = compile_glob(pattern)?;
            walk.tasks
                .retain(|task| !task.matches(&matcher, &self.path));
        }
        Ok(walk)
    }

    fn filter(&self) -> TagFilter {
        TagFilter {
            include: self.tags.clone(),
            exclude: self.exclude_tags.clone(),
        }
    }
}

/// Lists suites found directly under the task roots, sorted by name.
pub fn discover_suites(options: &DiscoverOptions) -> Result<Vec<SuiteSpec>, TaskError> {
    let mut suites = Vec::new();
    let mut seen = HashSet::new();
    for root in options.resolved_roots()? {
        let entries = fs::read_dir(&root).map_err(|error| TaskError::io(&root, error))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if is_hidden(&entry.file_name()) || !path.is_dir() || path.join(TASK_FILE).is_file() {
                continue;
            }
            if path.join(SUITE_FILE).is_file() || !walk_tasks(&path, None).tasks.is_empty() {
                let suite = SuiteSpec::load(&path)?;
                if seen.insert(suite.path.clone()) {
                    suites.push(suite);
                }
            }
        }
    }
    suites.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    Ok(suites)
}

fn find_suite(name: &str, roots: &[PathBuf]) -> Result<SuiteSpec, TaskError> {
    if is_plain_name(name) {
        for root in roots {
            let dir = root.join(name);
            if dir.is_dir() && !dir.join(TASK_FILE).is_file() {
                return SuiteSpec::load(dir);
            }
        }
        for root in roots {
            let files = WalkDir::new(root)
                .max_depth(3)
                .sort_by_file_name()
                .into_iter()
                .filter_entry(|entry| entry.depth() == 0 || !is_hidden(entry.file_name()))
                .flatten()
                .filter(|entry| entry.file_name() == SUITE_FILE);
            for file in files {
                let suite = SuiteSpec::load(file.path())?;
                if suite.name == name {
                    return Ok(suite);
                }
            }
        }
    }
    Err(TaskError::SuiteNotFound {
        name: name.to_owned(),
    })
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Where to look for tasks and how to filter them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverOptions {
    /// Base for relative selectors. Defaults to the process's working directory.
    pub cwd: Option<PathBuf>,
    /// Directories holding suites. Defaults to [`default_task_roots`].
    pub roots: Vec<PathBuf>,
    /// Keep tasks with any of these tags.
    pub tags: Vec<String>,
    /// Drop tasks with any of these tags.
    pub exclude_tags: Vec<String>,
}

impl DiscoverOptions {
    /// Builds discovery options combining the nearest local `benchmarks/` root,
    /// the user data benchmarks root, and any configured `paths.task_dirs`.
    pub fn from_config(config: &crate::TbConfig, cwd: Option<PathBuf>) -> Self {
        let base_cwd = cwd
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let mut roots = default_task_roots(&base_cwd);
        for dir in &config.paths.task_dirs {
            if dir.is_dir()
                && let Ok(canon) = dir.canonicalize()
                && !roots.contains(&canon)
            {
                roots.push(canon);
            }
        }
        Self {
            cwd,
            roots,
            tags: Vec::new(),
            exclude_tags: Vec::new(),
        }
    }

    fn resolved_cwd(&self) -> Result<PathBuf, TaskError> {
        match &self.cwd {
            Some(cwd) => Ok(cwd.clone()),
            None => std::env::current_dir().map_err(|error| TaskError::io(Path::new("."), error)),
        }
    }

    fn resolved_roots(&self) -> Result<Vec<PathBuf>, TaskError> {
        let cwd = self.resolved_cwd()?;
        if self.roots.is_empty() {
            return Ok(default_task_roots(&cwd));
        }
        self.roots
            .iter()
            .map(|root| {
                let root = cwd.join(root);
                root.canonicalize()
                    .map_err(|error| TaskError::io(&root, error))
            })
            .collect()
    }
}

/// The nearest `benchmarks/` at or above `cwd`, then the user's data directory.
pub fn default_task_roots(cwd: &Path) -> Vec<PathBuf> {
    let project = cwd
        .ancestors()
        .map(|dir| dir.join("benchmarks"))
        .find(|dir| dir.is_dir());
    let user = dirs::data_dir()
        .map(|dir| dir.join("tetrabench").join("benchmarks"))
        .filter(|dir| dir.is_dir());
    let mut roots: Vec<PathBuf> = project
        .into_iter()
        .chain(user)
        .filter_map(|dir| dir.canonicalize().ok())
        .collect();
    roots.dedup();
    roots
}

/// Tasks found, plus the ones that could not be loaded.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskDiscovery {
    /// Sorted by path.
    pub tasks: Vec<TaskSpec>,
    pub errors: Vec<TaskError>,
}

/// Finds and loads tasks, failing on the first broken one.
///
/// Selectors:
/// - a task directory, its `task.toml`, or a directory of tasks
/// - `@suite`, or `@suite/glob` for part of one
/// - a glob over task paths, or over ids
/// - a bare task id
/// - `tag:name` / `!tag:name`, which filter everything else selected
///
/// With no selectors, or only tag filters, every task under the roots is considered.
/// A selector that matches nothing is an error; filtering everything out is not.
pub fn discover_tasks<S: AsRef<str>>(
    selectors: &[S],
    options: &DiscoverOptions,
) -> Result<Vec<TaskSpec>, TaskError> {
    let found = discover_tasks_lenient(selectors, options)?;
    match found.errors.into_iter().next() {
        Some(error) => Err(error),
        None => Ok(found.tasks),
    }
}

/// Like [`discover_tasks`], but reports unloadable and duplicate tasks alongside the
/// good ones. Bad selectors still fail.
pub fn discover_tasks_lenient<S: AsRef<str>>(
    selectors: &[S],
    options: &DiscoverOptions,
) -> Result<TaskDiscovery, TaskError> {
    let cwd = options.resolved_cwd()?;
    let roots = options.resolved_roots()?;
    let mut global = TagFilter {
        include: options.tags.clone(),
        exclude: options.exclude_tags.clone(),
    };

    let mut groups: Vec<(Walk, TagFilter)> = Vec::new();
    for selector in selectors {
        let selector = selector.as_ref().trim();
        if let Some(tag) = selector.strip_prefix("tag:") {
            global.include.push(tag.to_owned());
        } else if let Some(tag) = selector.strip_prefix("!tag:") {
            global.exclude.push(tag.to_owned());
        } else {
            groups.push(resolve_selector(selector, &cwd, &roots)?);
        }
    }
    if groups.is_empty() {
        for root in &roots {
            groups.push((walk_tasks(root, None), TagFilter::default()));
        }
    }

    // A task may be selected more than once; load it once and keep it if any
    // selecting group accepts it.
    let mut errors = Vec::new();
    let mut selected: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    let mut filters = Vec::with_capacity(groups.len());
    for (index, (walk, filter)) in groups.into_iter().enumerate() {
        errors.extend(walk.errors);
        filters.push(filter);
        for task in walk.tasks {
            selected.entry(task.real).or_default().push(index);
        }
    }

    let selected: Vec<(PathBuf, Vec<usize>)> = selected.into_iter().collect();
    let loaded: Vec<Result<TaskSpec, TaskError>> = selected
        .par_iter()
        .map(|(dir, _)| TaskSpec::load_canonical(dir))
        .collect();

    let mut tasks: Vec<TaskSpec> = Vec::with_capacity(loaded.len());
    let mut ids: HashMap<TaskId, PathBuf> = HashMap::with_capacity(loaded.len());
    for ((_, group_ids), result) in selected.iter().zip(loaded) {
        let task = match result {
            Ok(task) => task,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        if !global.accepts(&task.tags)
            || !group_ids
                .iter()
                .any(|&index| filters[index].accepts(&task.tags))
        {
            continue;
        }
        if let Some(first) = ids.get(&task.id) {
            errors.push(TaskError::DuplicateId {
                id: task.id,
                first: first.clone(),
                second: task.path,
            });
            continue;
        }
        ids.insert(task.id.clone(), task.path.clone());
        tasks.push(task);
    }
    Ok(TaskDiscovery { tasks, errors })
}

#[derive(Clone, Debug, Default)]
struct TagFilter {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl TagFilter {
    fn accepts(&self, tags: &[String]) -> bool {
        let has = |wanted: &String| tags.iter().any(|tag| tag.eq_ignore_ascii_case(wanted));
        (self.include.is_empty() || self.include.iter().any(has)) && !self.exclude.iter().any(has)
    }
}

fn resolve_selector(
    selector: &str,
    cwd: &Path,
    roots: &[PathBuf],
) -> Result<(Walk, TagFilter), TaskError> {
    let mut filter = TagFilter::default();
    let mut walk = Walk::default();

    if let Some(reference) = selector.strip_prefix('@') {
        let (name, rest) = reference.split_once('/').unwrap_or((reference, ""));
        let suite = find_suite(name, roots)?;
        walk = suite.walk()?;
        let rest = rest.trim_end_matches('/');
        if !rest.is_empty() {
            let matcher = compile_glob(rest)?;
            walk.tasks
                .retain(|task| task.matches(&matcher, &suite.path));
        }
        filter = suite.filter();
    } else if !selector.is_empty() {
        let expanded = expand_home(selector);
        let path = cwd.join(&expanded);
        if path.exists() {
            let is_task_file = path.is_file();
            let suite_file =
                is_task_file && path.file_name().is_some_and(|name| name == SUITE_FILE);
            if suite_file || (path.join(SUITE_FILE).is_file() && !path.join(TASK_FILE).is_file()) {
                let suite = SuiteSpec::load(&path)?;
                walk = suite.walk()?;
                filter = suite.filter();
            } else {
                let dir = task_dir(&path)?;
                if dir.is_dir() {
                    walk = walk_tasks(&dir, None);
                }
            }
        } else if is_glob(&expanded) {
            walk = walk_glob(&expanded, cwd)?;
            let matcher = compile_glob(&expanded)?;
            for root in roots {
                let mut in_root = walk_tasks(root, None);
                in_root.tasks.retain(|task| task.matches(&matcher, root));
                walk.merge(in_root);
            }
        }
        if walk.is_empty() && !is_glob(&expanded) {
            for root in roots {
                walk.merge(walk_id(&expanded, root));
            }
        }
    }

    if walk.is_empty() {
        return Err(TaskError::NotFound {
            selector: selector.to_owned(),
        });
    }
    Ok((walk, filter))
}

struct FoundTask {
    /// Path as walked, used for matching.
    logical: PathBuf,
    /// Path with symlinks resolved, used for loading and deduplication.
    real: PathBuf,
}

impl FoundTask {
    /// Matches the id, the path below `base`, or any directory between the two.
    fn matches(&self, matcher: &GlobMatcher, base: &Path) -> bool {
        self.logical
            .file_name()
            .is_some_and(|name| matcher.is_match(name))
            || self.matches_path(matcher, base)
    }

    fn matches_path(&self, matcher: &GlobMatcher, base: &Path) -> bool {
        self.logical.strip_prefix(base).is_ok_and(|relative| {
            relative
                .ancestors()
                .any(|path| !path.as_os_str().is_empty() && matcher.is_match(path))
        })
    }
}

#[derive(Default)]
struct Walk {
    tasks: Vec<FoundTask>,
    errors: Vec<TaskError>,
}

impl Walk {
    fn is_empty(&self) -> bool {
        self.tasks.is_empty() && self.errors.is_empty()
    }

    fn merge(&mut self, other: Self) {
        self.tasks.extend(other.tasks);
        self.errors.extend(other.errors);
    }
}

/// Finds task directories at or below `dir`, in parallel. Never descends into a task.
///
/// Hidden, cache-tagged, and `node_modules` directories are skipped. A symlink is
/// followed only when it points straight at a task, so link cycles cannot loop.
/// `first` restricts which of `dir`'s immediate children are visited.
fn walk_tasks(dir: &Path, first: Option<&GlobMatcher>) -> Walk {
    let mut walk = Walk::default();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            walk.errors.push(TaskError::io(dir, error));
            return walk;
        }
    };
    let mut children = Vec::new();
    for entry in entries {
        let (name, file_type, path) = match entry
            .and_then(|entry| Ok((entry.file_name(), entry.file_type()?, entry.path())))
        {
            Ok(entry) => entry,
            Err(error) => {
                walk.errors.push(TaskError::io(dir, error));
                continue;
            }
        };
        if name == TASK_FILE && !file_type.is_dir() {
            return Walk {
                tasks: vec![FoundTask {
                    logical: dir.to_path_buf(),
                    real: dir.to_path_buf(),
                }],
                errors: Vec::new(),
            };
        }
        if name == "CACHEDIR.TAG" {
            return Walk::default();
        }
        if is_hidden(&name)
            || name == "node_modules"
            || first.is_some_and(|matcher| !matcher.is_match(&name))
        {
            continue;
        }
        if file_type.is_dir() {
            children.push(path);
        } else if file_type.is_symlink()
            && path.join(TASK_FILE).is_file()
            && let Ok(real) = path.canonicalize()
        {
            walk.tasks.push(FoundTask {
                logical: path,
                real,
            });
        }
    }
    let below: Vec<Walk> = children
        .par_iter()
        .map(|child| walk_tasks(child, None))
        .collect();
    for child in below {
        walk.merge(child);
    }
    walk
}

fn walk_id(id: &str, base: &Path) -> Walk {
    let mut walk = Walk::default();
    if is_plain_name(id) {
        walk.tasks = walk_tasks(base, None).tasks;
        walk.tasks
            .retain(|task| task.logical.file_name().is_some_and(|name| name == id));
    } else if is_safe_relative(id)
        && let Ok(dir) = base.join(id).canonicalize()
        && dir.is_dir()
    {
        walk = walk_tasks(&dir, None);
    }
    walk
}

fn walk_glob(pattern: &str, base: &Path) -> Result<Walk, TaskError> {
    let (prefix, rest) = split_glob(pattern);
    let rest = rest.trim_end_matches('/');
    let matcher = compile_glob(rest)?;
    let Ok(start) = base.join(prefix).canonicalize() else {
        return Ok(Walk::default());
    };
    if !start.is_dir() {
        return Ok(Walk::default());
    }
    // Matching the first component up front keeps `foo*` from walking all of `base`.
    // Alternations spanning a `/` do not compile on their own and skip this.
    let head = rest.split('/').next().unwrap_or(rest);
    let first = if head.contains("**") {
        None
    } else {
        compile_glob(head).ok()
    };
    let mut walk = walk_tasks(&start, first.as_ref());
    walk.tasks
        .retain(|task| task.matches_path(&matcher, &start));
    Ok(walk)
}

fn is_glob(text: &str) -> bool {
    text.contains(['*', '?', '[', '{'])
}

/// Splits after the last `/` that precedes any glob syntax.
fn split_glob(pattern: &str) -> (&str, &str) {
    let meta = pattern.find(['*', '?', '[', '{']).unwrap_or(pattern.len());
    match pattern[..meta].rfind('/') {
        Some(slash) => pattern.split_at(slash + 1),
        None => ("", pattern),
    }
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, TaskError> {
    let normalized = pattern.trim_start_matches("./").trim_end_matches('/');
    GlobBuilder::new(normalized)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|error| TaskError::InvalidGlob {
            pattern: pattern.to_owned(),
            message: error.to_string(),
        })
}

fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    path.to_owned()
}

fn is_hidden(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
}

/// True for a single ordinary path component.
fn is_plain_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(only)) if only == name)
        && components.next().is_none()
}

/// True for a non-empty relative path that cannot leave its base.
fn is_safe_relative(path: &str) -> bool {
    let mut named = false;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(_) => named = true,
            Component::CurDir => {}
            _ => return false,
        }
    }
    named
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    /// Stable snake_case identifier.
    pub code: String,
    /// Dotted `task.toml` key or relative file the issue is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub message: String,
}

impl fmt::Display for ValidationIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.field {
            Some(field) => write!(formatter, "{field}: {}", self.message),
            None => formatter.write_str(&self.message),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskValidation {
    pub id: TaskId,
    pub path: PathBuf,
    /// True when `errors` is empty.
    pub valid: bool,
    pub errors: Vec<ValidationIssue>,
    pub warnings: Vec<ValidationIssue>,
    /// Engines whose capabilities cover what the task declares. Says nothing about
    /// whether the engine is installed. Never lists `plugin`, which decides for itself.
    pub supported_engines: Vec<EngineKind>,
    /// Content hash from [`hash_task_dir`]; `None` if the tree could not be read.
    pub sha256: Option<String>,
}

/// Validates a task directory. Problems, including unparseable TOML, become `errors`.
pub fn validate_task(path: impl AsRef<Path>) -> TaskValidation {
    let path = path.as_ref();
    let result = task_dir(path).and_then(|dir| Ok((read_config(&dir)?, dir)));
    match result {
        Ok((config, dir)) => validate_config(&dir, &config),
        Err(error) => {
            let dir = task_dir(path).unwrap_or_else(|_| path.to_path_buf());
            let mut report = Report::default();
            report.error("invalid_config", TASK_FILE, error.to_string());
            TaskValidation {
                id: dir_name(&dir),
                sha256: hash_task_dir(&dir).ok(),
                path: dir,
                valid: false,
                errors: report.errors,
                warnings: Vec::new(),
                supported_engines: Vec::new(),
            }
        }
    }
}

/// Validates loaded tasks in parallel, preserving order.
pub fn validate_tasks(tasks: &[TaskSpec]) -> Vec<TaskValidation> {
    tasks.par_iter().map(TaskSpec::validate).collect()
}

/// SHA-256 of a task's files: relative paths, executable bits, contents, and symlink
/// targets. Ignores `.git`, `__pycache__`, `.DS_Store`, and empty directories.
pub fn hash_task_dir(dir: &Path) -> Result<String, TaskError> {
    use std::os::unix::fs::PermissionsExt;

    let mut tree = Sha256::new();
    tree.update(b"tetrabench-task-v1\0");
    let mut buffer = vec![0_u8; 64 * 1024];
    let entries = WalkDir::new(dir)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !HASH_IGNORED.iter().any(|name| entry.file_name() == *name));
    for entry in entries {
        let entry = entry.map_err(|error| TaskError::io(error.path().unwrap_or(dir), &error))?;
        let file_type = entry.file_type();
        if file_type.is_dir() {
            continue;
        }
        let path = entry.path();
        let fail = |error: std::io::Error| TaskError::io(path, error);
        let mut content = Sha256::new();
        let kind: &[u8] = if file_type.is_symlink() {
            let target = fs::read_link(path).map_err(fail)?;
            content.update(target.as_os_str().as_encoded_bytes());
            b"l"
        } else if file_type.is_file() {
            let mut file = fs::File::open(path).map_err(fail)?;
            let mode = file.metadata().map_err(fail)?.permissions().mode();
            loop {
                let read = file.read(&mut buffer).map_err(fail)?;
                if read == 0 {
                    break;
                }
                content.update(&buffer[..read]);
            }
            if mode & 0o111 == 0 { b"f" } else { b"x" }
        } else {
            return Err(TaskError::io(path, "not a regular file"));
        };
        let relative = path.strip_prefix(dir).unwrap_or(path);
        let relative = relative.as_os_str().as_encoded_bytes();
        // Length-prefix the path so entries cannot run into each other.
        tree.update(kind);
        tree.update((relative.len() as u64).to_le_bytes());
        tree.update(relative);
        tree.update(content.finalize());
    }
    Ok(hex::encode(tree.finalize()))
}

#[derive(Default)]
struct Report {
    errors: Vec<ValidationIssue>,
    warnings: Vec<ValidationIssue>,
}

impl Report {
    fn error(&mut self, code: &str, field: impl Into<String>, message: impl Into<String>) {
        self.errors.push(issue(code, field, message));
    }

    fn warn(&mut self, code: &str, field: impl Into<String>, message: impl Into<String>) {
        self.warnings.push(issue(code, field, message));
    }

    fn unknown(&mut self, table: &str, extra: &Extra) {
        for key in extra.keys() {
            self.warn(
                "unknown_field",
                join_field(table, key),
                "not a known field; preserved but unused",
            );
        }
    }

    fn timeout(&mut self, field: String, seconds: f64) {
        if !seconds.is_finite() || seconds <= 0.0 {
            self.error(
                "invalid_timeout",
                field,
                format!("must be a positive number of seconds, got {seconds}"),
            );
        }
    }

    /// Checks that a declared path stays in the task and exists.
    fn task_file(&mut self, dir: &Path, field: String, path: &str) {
        if !is_safe_relative(path) {
            self.error(
                "unsafe_path",
                field,
                format!("`{path}` must be relative and stay inside the task"),
            );
        } else if !dir.join(path).exists() {
            self.error("missing_file", field, format!("`{path}` does not exist"));
        }
    }
}

fn issue(code: &str, field: impl Into<String>, message: impl Into<String>) -> ValidationIssue {
    ValidationIssue {
        code: code.to_owned(),
        field: Some(field.into()),
        message: message.into(),
    }
}

fn join_field(table: &str, key: &str) -> String {
    if table.is_empty() {
        key.to_owned()
    } else {
        format!("{table}.{key}")
    }
}

fn blank(value: Option<&str>) -> bool {
    value.is_none_or(|value| value.trim().is_empty())
}

fn validate_config(dir: &Path, config: &TaskConfig) -> TaskValidation {
    let mut report = Report::default();
    let layout = Layout::inspect(dir, config);

    check_package(&mut report, config);
    check_files(&mut report, dir, config, &layout);
    check_environment(&mut report, "environment", &config.environment);
    check_agent(&mut report, "agent", &config.agent);
    check_verifier(&mut report, "verifier", &config.verifier);
    report.unknown("solution", &config.solution.extra);
    check_artifacts(&mut report, "artifacts", &config.artifacts);
    check_steps(&mut report, config);
    check_gates(&mut report, "perf_gates", &config.perf_gates);
    if let Some(grader) = &config.grader {
        let inherited = !config.perf_gates.is_empty();
        check_grader(&mut report, dir, "grader", grader, inherited);
    }
    if let Some(local_ns) = &config.local_ns {
        check_local_ns(&mut report, dir, local_ns);
    }
    check_mutants(&mut report, dir, &config.mutants);
    report.unknown("", &config.extra);

    let supported_engines = layout.engines(config);
    if supported_engines.is_empty() {
        report.error(
            "no_supported_engine",
            "environment",
            "no built-in engine can satisfy this task's requirements",
        );
    }
    let sha256 = match hash_task_dir(dir) {
        Ok(hash) => Some(hash),
        Err(error) => {
            report.error("unreadable", ".", error.to_string());
            None
        }
    };
    TaskValidation {
        id: dir_name(dir),
        path: dir.to_path_buf(),
        valid: report.errors.is_empty(),
        errors: report.errors,
        warnings: report.warnings,
        supported_engines,
        sha256,
    }
}

/// What the task directory provides, as far as engines care.
struct Layout {
    compose: bool,
    /// A Dockerfile or prebuilt image.
    image: bool,
    /// Plain files usable without building an image.
    rootless: bool,
    /// The verifier needs its own image.
    verifier_image: bool,
}

impl Layout {
    fn inspect(dir: &Path, config: &TaskConfig) -> Self {
        let environment = dir.join("environment");
        let verifier_image = config
            .verifier
            .environment
            .iter()
            .chain(
                config
                    .steps
                    .iter()
                    .filter_map(|step| step.verifier.environment.as_ref()),
            )
            .any(|environment| environment.docker_image.is_some())
            || dir.join("tests/Dockerfile").is_file()
            || config.steps.iter().any(|step| {
                is_plain_name(&step.name)
                    && dir
                        .join("steps")
                        .join(&step.name)
                        .join("tests/Dockerfile")
                        .is_file()
            });
        Self {
            compose: COMPOSE_FILES
                .iter()
                .any(|file| environment.join(file).is_file()),
            image: config.environment.docker_image.is_some()
                || environment.join("Dockerfile").is_file(),
            rootless: environment.join("workspace").is_dir() || environment.join("rootfs").is_dir(),
            verifier_image,
        }
    }

    fn engines(&self, config: &TaskConfig) -> Vec<EngineKind> {
        let environment = &config.environment;
        if environment.os == TaskOs::Windows || environment.tpu.is_some() {
            return Vec::new();
        }
        let mut engines = Vec::new();
        // An explicit [local_ns] table vouches for running without the images.
        let opted_in = config.local_ns.as_ref().is_some_and(|spec| spec.enabled);
        let opted_out = config.local_ns.as_ref().is_some_and(|spec| !spec.enabled);
        let imageless = opted_in || ((self.rootless || !self.image) && !self.verifier_image);
        // Neither imageless engine can filter egress by host.
        let bare = !self.compose && imageless && !uses_allowlist(config);
        if bare && !opted_out && environment.gpus.unwrap_or(0) == 0 {
            engines.push(EngineKind::LocalNs);
        }
        engines.push(EngineKind::Docker);
        if !self.compose {
            engines.push(EngineKind::Modal);
        }
        if bare {
            engines.push(EngineKind::Ssh);
        }
        engines
    }
}

fn uses_allowlist(config: &TaskConfig) -> bool {
    let verifier = |verifier: &VerifierConfig| {
        verifier.network_mode == Some(NetworkMode::Allowlist)
            || verifier
                .environment
                .as_ref()
                .is_some_and(|environment| environment.network() == NetworkMode::Allowlist)
    };
    config.environment.network() == NetworkMode::Allowlist
        || config.agent.network_mode == Some(NetworkMode::Allowlist)
        || verifier(&config.verifier)
        || config.steps.iter().any(|step| {
            step.agent.network_mode == Some(NetworkMode::Allowlist) || verifier(&step.verifier)
        })
}

fn check_package(report: &mut Report, config: &TaskConfig) {
    if !config.schema_version().starts_with("1.") && config.schema_version() != "1" {
        report.warn(
            "unknown_schema_version",
            "schema_version",
            format!(
                "`{}` is newer than the supported 1.x",
                config.schema_version()
            ),
        );
    }
    let Some(task) = &config.task else { return };
    let valid_part = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_alphanumeric())
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    let valid = !task.name.contains("..")
        && task
            .name
            .split_once('/')
            .is_some_and(|(org, name)| valid_part(org) && valid_part(name));
    if !valid {
        report.error(
            "invalid_name",
            "task.name",
            format!("`{}` must look like `org/name`", task.name),
        );
    }
    if task.version.as_deref() == Some("") {
        report.error("invalid_version", "task.version", "must not be empty");
    }
    report.unknown("task", &task.extra);
    for (index, author) in task.authors.iter().enumerate() {
        report.unknown(&format!("task.authors.{index}"), &author.extra);
    }
}

fn check_files(report: &mut Report, dir: &Path, config: &TaskConfig, layout: &Layout) {
    let script = |stem: &str| match config.environment.os {
        TaskOs::Linux => format!("{stem}.sh"),
        TaskOs::Windows => format!("{stem}.bat"),
    };
    let solve = script("solution/solve");
    let test = script("tests/test");
    let runs_script = uses_script(&config.effective_grader());

    if config.steps.is_empty() {
        check_instruction(report, dir, INSTRUCTION_FILE);
        if runs_script && !dir.join(&test).is_file() {
            missing_test(report, &test, config.verifier_environment(None).is_some());
        }
        if !dir.join(&solve).is_file() {
            report.warn("missing_solution", &solve, "the oracle cannot run");
        }
    }
    for step in &config.steps {
        // check_steps reports the bad name.
        if !is_plain_name(&step.name) {
            continue;
        }
        let base = format!("steps/{}", step.name);
        check_instruction(report, dir, &format!("{base}/{INSTRUCTION_FILE}"));
        let step_test = format!("{base}/{test}");
        if runs_script && !dir.join(&step_test).is_file() && !dir.join(&test).is_file() {
            let separate = config.verifier_environment(Some(step)).is_some();
            missing_test(report, &step_test, separate);
        }
        let step_solve = format!("{base}/{solve}");
        if !dir.join(&step_solve).is_file() && !dir.join(&solve).is_file() {
            report.warn("missing_solution", &step_solve, "the oracle cannot run");
        }
    }
    if !layout.image && !layout.compose && !layout.rootless {
        report.warn(
            "missing_environment",
            "environment",
            "no image or workspace files; engines will use their default base",
        );
    }
}

fn check_instruction(report: &mut Report, dir: &Path, relative: &str) {
    match fs::read_to_string(dir.join(relative)) {
        Ok(text) if strip_canary(&text).trim().is_empty() => {
            report.error("empty_instruction", relative, "is empty");
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            report.error("missing_instruction", relative, "does not exist");
        }
        Err(error) => report.error("unreadable", relative, error.to_string()),
    }
}

fn missing_test(report: &mut Report, path: &str, separate: bool) {
    // A dedicated verifier image may carry its own tests, which Harbor allows.
    if separate {
        report.warn(
            "missing_tests",
            path,
            "does not exist; the verifier image must provide it",
        );
    } else {
        report.error("missing_tests", path, "does not exist");
    }
}

fn uses_script(grader: &GraderSpec) -> bool {
    match grader.kind {
        GraderKind::Script => true,
        GraderKind::Composite => grader.graders.iter().any(uses_script),
        GraderKind::Command | GraderKind::Perf | GraderKind::LlmJudge => false,
    }
}

fn check_agent(report: &mut Report, field: &str, agent: &AgentConfig) {
    if let Some(timeout) = agent.timeout_sec {
        report.timeout(format!("{field}.timeout_sec"), timeout);
    }
    check_network(
        report,
        field,
        agent.network_mode,
        agent.allowed_hosts.as_deref(),
    );
    report.unknown(field, &agent.extra);
}

fn check_verifier(report: &mut Report, field: &str, verifier: &VerifierConfig) {
    report.timeout(format!("{field}.timeout_sec"), verifier.timeout_sec);
    check_network(
        report,
        field,
        verifier.network_mode,
        verifier.allowed_hosts.as_deref(),
    );
    if let Some(environment) = &verifier.environment {
        let nested = format!("{field}.environment");
        if verifier.environment_mode == Some(VerifierEnvironmentMode::Shared) {
            report.error(
                "conflicting_verifier_mode",
                &nested,
                "cannot be set when environment_mode is `shared`",
            );
        }
        check_environment(report, &nested, environment);
    }
    for (index, hook) in verifier.collect.iter().enumerate() {
        let field = format!("{field}.collect.{index}");
        if blank(Some(&hook.command)) {
            report.error(
                "missing_command",
                format!("{field}.command"),
                "must not be empty",
            );
        }
        check_service(report, format!("{field}.service"), &hook.service);
        report.timeout(format!("{field}.timeout_sec"), hook.timeout_sec);
        report.unknown(&field, &hook.extra);
    }
    report.unknown(field, &verifier.extra);
}

fn check_environment(report: &mut Report, field: &str, environment: &EnvironmentConfig) {
    report.timeout(
        format!("{field}.build_timeout_sec"),
        environment.build_timeout_sec,
    );
    if environment
        .cpus
        .is_some_and(|cpus| !cpus.is_finite() || cpus <= 0.0)
    {
        report.error(
            "invalid_resource",
            format!("{field}.cpus"),
            "must be positive",
        );
    }
    for (name, value) in [
        ("memory_mb", environment.memory_mb),
        ("storage_mb", environment.storage_mb),
    ] {
        if value == Some(0) {
            report.error(
                "invalid_resource",
                format!("{field}.{name}"),
                "must be positive",
            );
        }
    }
    check_network(
        report,
        field,
        Some(environment.network()),
        environment.allowed_hosts.as_deref(),
    );
    for (present, old, new) in [
        (
            environment.allow_internet.is_some(),
            "allow_internet",
            "network_mode",
        ),
        (environment.memory.is_some(), "memory", "memory_mb"),
        (environment.storage.is_some(), "storage", "storage_mb"),
    ] {
        if present {
            report.warn(
                "deprecated_field",
                format!("{field}.{old}"),
                format!("use `{new}`"),
            );
        }
    }
    if let Some(tpu) = &environment.tpu {
        let axes: Vec<&str> = tpu.topology.trim().split('x').collect();
        let valid_axis = |axis: &&str| {
            axis.starts_with(|c: char| matches!(c, '1'..='9'))
                && axis.chars().all(|c| c.is_ascii_digit())
        };
        if axes.len() < 2 || !axes.iter().all(valid_axis) {
            report.error(
                "invalid_tpu",
                format!("{field}.tpu.topology"),
                format!("`{}` must look like `2x4` or `2x2x1`", tpu.topology),
            );
        }
        if tpu.kind.is_empty() {
            report.error(
                "invalid_tpu",
                format!("{field}.tpu.type"),
                "must not be empty",
            );
        }
        report.unknown(&format!("{field}.tpu"), &tpu.extra);
    }
    if let Some(healthcheck) = &environment.healthcheck {
        check_healthcheck(report, &format!("{field}.healthcheck"), healthcheck);
    }
    for (index, server) in environment.mcp_servers.iter().enumerate() {
        let field = format!("{field}.mcp_servers.{index}");
        let (key, value) = match server.transport {
            McpTransport::Stdio => ("command", server.command.as_deref()),
            McpTransport::Sse | McpTransport::StreamableHttp => ("url", server.url.as_deref()),
        };
        if blank(value) {
            report.error(
                "invalid_mcp_server",
                format!("{field}.{key}"),
                "is required for this transport",
            );
        }
        report.unknown(&field, &server.extra);
    }
    report.unknown(field, &environment.extra);
}

fn check_healthcheck(report: &mut Report, field: &str, healthcheck: &HealthcheckConfig) {
    if blank(Some(&healthcheck.command)) {
        report.error(
            "missing_command",
            format!("{field}.command"),
            "must not be empty",
        );
    }
    report.timeout(format!("{field}.timeout_sec"), healthcheck.timeout_sec);
    report.unknown(field, &healthcheck.extra);
}

fn check_network(
    report: &mut Report,
    field: &str,
    mode: Option<NetworkMode>,
    hosts: Option<&[String]>,
) {
    let field = format!("{field}.allowed_hosts");
    let allowlist = mode == Some(NetworkMode::Allowlist);
    let hosts = match hosts {
        Some(hosts) => hosts,
        None if allowlist => &[],
        None => return,
    };
    if !allowlist && (mode.is_none() || !hosts.is_empty()) {
        report.error(
            "invalid_network",
            &field,
            "is only valid when network_mode is `allowlist`",
        );
    }
    if allowlist && hosts.is_empty() {
        report.warn(
            "empty_allowlist",
            &field,
            "is empty, so nothing is reachable",
        );
    }
    for host in hosts {
        if !is_allowed_host(host) {
            report.error(
                "invalid_network",
                &field,
                format!("`{host}` is not a hostname, `*.` wildcard, IP address, or CIDR range"),
            );
        }
    }
}

fn is_allowed_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.');
    if let Some((address, prefix)) = host.split_once('/') {
        let (Ok(address), Ok(prefix)) = (address.parse::<IpAddr>(), prefix.parse::<u32>()) else {
            return false;
        };
        // The bits past the prefix must be zero. Shifting by the full width means `/0`.
        return match address {
            IpAddr::V4(address) => {
                prefix <= 32 && address.to_bits().checked_shl(prefix).unwrap_or(0) == 0
            }
            IpAddr::V6(address) => {
                prefix <= 128 && address.to_bits().checked_shl(prefix).unwrap_or(0) == 0
            }
        };
    }
    if host.contains(':') {
        return host.parse::<IpAddr>().is_ok();
    }
    let name = match host.strip_prefix("*.") {
        Some(suffix) if suffix.parse::<IpAddr>().is_ok() => return false,
        Some(suffix) => suffix,
        None => host,
    };
    name.split('.').all(|label| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

fn check_service(report: &mut Report, field: String, service: &str) {
    let service = service.trim();
    let valid = service.starts_with(|c: char| c.is_ascii_alphanumeric())
        && service
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if !valid {
        report.error(
            "invalid_service",
            field,
            format!("`{service}` is not a compose service name"),
        );
    }
}

fn check_artifacts(report: &mut Report, field: &str, artifacts: &[ArtifactConfig]) {
    for (index, artifact) in artifacts.iter().enumerate() {
        let field = format!("{field}.{index}");
        let source = &artifact.source;
        if source.is_empty() || source.split('/').any(|part| part == "..") {
            report.error(
                "unsafe_path",
                format!("{field}.source"),
                format!("`{source}` must be non-empty and not contain `..`"),
            );
        }
        // Harbor treats an empty destination as unset.
        if let Some(destination) = artifact.destination.as_deref().filter(|d| !d.is_empty()) {
            let reserved = destination.trim_end_matches('/') == "manifest.json";
            if reserved || destination.contains('\\') || !is_safe_relative(destination) {
                report.error(
                    "unsafe_path",
                    format!("{field}.destination"),
                    format!(
                        "`{destination}` must be a relative path inside artifacts/ other than manifest.json"
                    ),
                );
            }
        }
        if let Some(service) = &artifact.service {
            check_service(report, format!("{field}.service"), service);
            let bytes = source.as_bytes();
            let windows_absolute = bytes.len() > 2
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'/' | b'\\');
            if service != MAIN_SERVICE && !source.starts_with('/') && !windows_absolute {
                report.error(
                    "relative_sidecar_source",
                    format!("{field}.source"),
                    format!("must be absolute when collected from service `{service}`"),
                );
            }
        }
        report.unknown(&field, &artifact.extra);
    }
}

fn check_steps(report: &mut Report, config: &TaskConfig) {
    if config.steps.is_empty() && config.multi_step_reward_strategy.is_some() {
        report.warn(
            "unused_field",
            "multi_step_reward_strategy",
            "has no effect without [[steps]]",
        );
    }
    let mut names = HashSet::new();
    for (index, step) in config.steps.iter().enumerate() {
        let field = format!("steps.{index}");
        if !is_plain_name(&step.name) {
            report.error(
                "unsafe_path",
                format!("{field}.name"),
                format!("`{}` must be a plain directory name", step.name),
            );
        }
        if !names.insert(step.name.as_str()) {
            report.error(
                "duplicate_step",
                format!("{field}.name"),
                format!("`{}` is used more than once", step.name),
            );
        }
        check_agent(report, &format!("{field}.agent"), &step.agent);
        check_verifier(report, &format!("{field}.verifier"), &step.verifier);
        check_artifacts(report, &format!("{field}.artifacts"), &step.artifacts);
        if let Some(healthcheck) = &step.healthcheck {
            check_healthcheck(report, &format!("{field}.healthcheck"), healthcheck);
        }
        report.unknown(&field, &step.extra);
    }
}

fn check_gates(report: &mut Report, field: &str, gates: &[PerfGate]) {
    for (index, gate) in gates.iter().enumerate() {
        if gate.metric.trim().is_empty() {
            report.error(
                "invalid_perf_gate",
                format!("{field}.{index}.metric"),
                "must not be empty",
            );
        }
        if !gate.threshold.is_finite() {
            report.error(
                "invalid_perf_gate",
                format!("{field}.{index}.threshold"),
                "must be finite",
            );
        }
    }
}

fn check_grader(
    report: &mut Report,
    dir: &Path,
    field: &str,
    grader: &GraderSpec,
    inherited_gates: bool,
) {
    match grader.kind {
        GraderKind::Script => {}
        GraderKind::Command => {
            if blank(grader.command.as_deref()) {
                report.error(
                    "missing_command",
                    format!("{field}.command"),
                    "is required for a command grader",
                );
            }
        }
        GraderKind::Perf => {
            if grader.perf_gates.is_empty() && !inherited_gates {
                report.error(
                    "missing_perf_gates",
                    format!("{field}.perf_gates"),
                    "a perf grader needs at least one gate",
                );
            }
            if blank(grader.command.as_deref()) && blank(grader.output.as_deref()) {
                report.error(
                    "missing_command",
                    field,
                    "a perf grader needs `command`, `output`, or both",
                );
            }
        }
        GraderKind::LlmJudge => {
            report.warn(
                "non_deterministic",
                format!("{field}.kind"),
                "llm-judge scores can differ between runs",
            );
            if blank(grader.rubric.as_deref()) && grader.rubric_path.is_none() {
                report.error(
                    "missing_rubric",
                    format!("{field}.rubric"),
                    "set `rubric` or `rubric_path`",
                );
            }
            if grader.samples == Some(0) {
                report.error(
                    "invalid_samples",
                    format!("{field}.samples"),
                    "must be at least 1",
                );
            }
        }
        GraderKind::Composite => {
            if grader.graders.is_empty() {
                report.error(
                    "missing_graders",
                    format!("{field}.graders"),
                    "a composite grader needs children",
                );
            } else if !grader.graders.iter().any(|child| child.required) {
                report.warn(
                    "no_required_grader",
                    format!("{field}.graders"),
                    "no child is required, so nothing can fail the trial outright",
                );
            }
        }
    }
    if grader.kind != GraderKind::Composite && !grader.graders.is_empty() {
        report.warn(
            "unused_field",
            format!("{field}.graders"),
            "only used by composite graders",
        );
    }
    if let Some(path) = &grader.rubric_path {
        report.task_file(dir, format!("{field}.rubric_path"), path);
    }
    if let Some(timeout) = grader.timeout_sec {
        report.timeout(format!("{field}.timeout_sec"), timeout);
    }
    if grader
        .weight
        .is_some_and(|weight| !weight.is_finite() || weight < 0.0)
    {
        report.error(
            "invalid_weight",
            format!("{field}.weight"),
            "must be a non-negative number",
        );
    }
    check_gates(report, &format!("{field}.perf_gates"), &grader.perf_gates);
    report.unknown(field, &grader.extra);
    // Top-level gates attach to the root grader only, so children need their own.
    for (index, child) in grader.graders.iter().enumerate() {
        check_grader(
            report,
            dir,
            &format!("{field}.graders.{index}"),
            child,
            false,
        );
    }
}

fn check_local_ns(report: &mut Report, dir: &Path, spec: &LocalNsSpec) {
    for (name, path) in [("workspace", &spec.workspace), ("rootfs", &spec.rootfs)] {
        if let Some(path) = path {
            report.task_file(dir, format!("local_ns.{name}"), path);
        }
    }
    for path in &spec.ro_binds {
        if !Path::new(path).is_absolute() {
            report.error(
                "unsafe_path",
                "local_ns.ro_binds",
                format!("`{path}` must be absolute"),
            );
        }
    }
    report.unknown("local_ns", &spec.extra);
}

fn check_mutants(report: &mut Report, dir: &Path, mutants: &[MutantSpec]) {
    let mut ids = HashSet::new();
    for (index, mutant) in mutants.iter().enumerate() {
        let field = format!("mutants.{index}");
        if !is_plain_name(&mutant.id) {
            report.error(
                "invalid_mutant",
                format!("{field}.id"),
                format!("`{}` must be usable as a directory name", mutant.id),
            );
        }
        if !ids.insert(mutant.id.as_str()) {
            report.error(
                "duplicate_mutant",
                format!("{field}.id"),
                format!("`{}` is used more than once", mutant.id),
            );
        }
        let replacement = [&mutant.file, &mutant.old, &mutant.new];
        let replacement_parts = replacement.iter().filter(|part| part.is_some()).count();
        let mechanisms = usize::from(mutant.patch.is_some())
            + usize::from(mutant.script.is_some())
            + usize::from(replacement_parts > 0);
        if mechanisms != 1 {
            report.error(
                "invalid_mutant",
                &field,
                "set exactly one of `patch`, `script`, or `file` + `old` + `new`",
            );
        } else if replacement_parts != 0 && replacement_parts != 3 {
            report.error(
                "invalid_mutant",
                &field,
                "a replacement needs all of `file`, `old`, and `new`",
            );
        }
        if mutant.old.as_deref() == Some("") || (mutant.old.is_some() && mutant.old == mutant.new) {
            report.error(
                "invalid_mutant",
                format!("{field}.old"),
                "must be non-empty and differ from `new`",
            );
        }
        for (name, path) in [("patch", &mutant.patch), ("script", &mutant.script)] {
            if let Some(path) = path {
                report.task_file(dir, format!("{field}.{name}"), path);
            }
        }
        if let Some(file) = &mutant.file
            && !is_safe_relative(file)
        {
            report.error(
                "unsafe_path",
                format!("{field}.file"),
                format!("`{file}` must be relative and stay inside the workspace"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    const MINIMAL: &str = "schema_version = \"1.4\"\n[agent]\ntimeout_sec = 30\n";

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn make_task(root: &Path, relative: &str, toml: &str) -> PathBuf {
        let dir = root.join(relative);
        write(&dir, TASK_FILE, toml);
        write(&dir, INSTRUCTION_FILE, "Do the thing.\n");
        write(&dir, "environment/workspace/main.py", "print('hi')\n");
        write(&dir, "solution/solve.sh", "#!/bin/sh\ntrue\n");
        write(&dir, "tests/test.sh", "#!/bin/sh\ntrue\n");
        dir
    }

    fn tagged(tags: &str) -> String {
        format!("{MINIMAL}[metadata]\ntags = {tags}\n")
    }

    /// benchmarks/{systems/{alpha,beta,gamma},perf/{fast}}, with cwd at the temp root.
    fn fixture() -> (TempDir, DiscoverOptions) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        make_task(
            root,
            "benchmarks/systems/alpha",
            &tagged("[\"db\", \"rust\"]"),
        );
        make_task(root, "benchmarks/systems/beta", &tagged("[\"db\"]"));
        make_task(root, "benchmarks/systems/gamma", &tagged("[\"slow\"]"));
        make_task(root, "benchmarks/perf/fast", &tagged("[\"rust\"]"));
        let options = DiscoverOptions {
            cwd: Some(root.to_path_buf()),
            roots: vec![PathBuf::from("benchmarks")],
            ..DiscoverOptions::default()
        };
        (temp, options)
    }

    fn ids(selectors: &[&str], options: &DiscoverOptions) -> Vec<String> {
        discover_tasks(selectors, options)
            .unwrap()
            .into_iter()
            .map(|task| task.id)
            .collect()
    }

    fn codes(issues: &[ValidationIssue]) -> Vec<&str> {
        issues.iter().map(|issue| issue.code.as_str()).collect()
    }

    fn validate_toml(toml: &str) -> TaskValidation {
        let temp = tempfile::tempdir().unwrap();
        validate_task(make_task(temp.path(), "task", toml))
    }

    const HARBOR: &str = r#"
schema_version = "1.4"
source = "registry"
multi_step_reward_strategy = "final"
artifacts = ["/logs/a.txt", { source = "/db/dump", destination = "dump", service = "db", exclude = ["*.tmp"] }]
future_root = [1, 2]

[task]
name = "acme/widget"
version = "2"
description = "Fix the widget"
keywords = ["widget", "Python"]
authors = [{ name = "A", email = "a@example.com" }]

[metadata]
difficulty = "hard"
category = "debugging"
tags = ["python", "bugfix"]
created = 2026-01-02T03:04:05Z
nested = { deep = [{ x = 1 }] }

[agent]
timeout_sec = 120
user = 1000
network_mode = "allowlist"
allowed_hosts = ["*.pypi.org", "10.0.0.0/8"]
future_agent = true

[verifier]
timeout_sec = 90.5
user = "root"
environment_mode = "separate"
env = { KEY = "${KEY:-x}" }

[verifier.environment]
docker_image = "python:3.13"
network_mode = "no-network"

[[verifier.collect]]
command = "dump"
service = "db"

[environment]
os = "Linux"
cpus = 2
memory_mb = 2048.0
storage_mb = 1024
gpus = 1
gpu_types = ["H100"]
workdir = "/app"
skills_dir = "/skills"
future_env = "kept"

[environment.healthcheck]
command = "true"
retries = 5

[[environment.mcp_servers]]
name = "docs"
transport = "http"
url = "http://localhost"

[solution.env]
MODE = "oracle"

[[steps]]
name = "one"
min_reward = 0.5

[[steps]]
name = "two"
min_reward = { accuracy = 1 }
artifacts = ["/x"]
"#;

    #[test]
    fn parses_every_harbor_section() {
        let config = TaskConfig::parse(HARBOR).unwrap();
        assert_eq!(config.schema_version(), "1.4");
        assert_eq!(
            config.multi_step_reward_strategy,
            Some(MultiStepRewardStrategy::Final)
        );
        assert_eq!(config.artifacts[0].source, "/logs/a.txt");
        assert_eq!(config.artifacts[1].service.as_deref(), Some("db"));
        assert_eq!(config.agent.timeout_sec, Some(120.0));
        assert_eq!(config.agent.user, Some(UserSpec::Uid(1000)));
        assert_eq!(config.verifier.user, Some(UserSpec::Name("root".into())));
        assert_eq!(config.verifier.collect[0].timeout_sec, 60.0);
        assert_eq!(config.environment.os, TaskOs::Linux);
        assert_eq!(config.environment.memory_mb, Some(2048));
        assert_eq!(config.environment.build_timeout_sec, 600.0);
        let healthcheck = config.environment.healthcheck.as_ref().unwrap();
        assert_eq!((healthcheck.retries, healthcheck.interval_sec), (5, 5.0));
        assert_eq!(
            config.environment.mcp_servers[0].transport,
            McpTransport::StreamableHttp
        );
        assert_eq!(config.solution.env["MODE"], "oracle");
        assert_eq!(config.steps[0].min_reward, Some(MinReward::Reward(0.5)));
        assert!(matches!(&config.steps[1].min_reward,
            Some(MinReward::Keys(keys)) if keys["accuracy"] == 1.0));
        assert_eq!(config.tags(), ["python", "bugfix", "widget"]);
        assert_eq!(
            config
                .verifier_environment(Some(&config.steps[0]))
                .unwrap()
                .docker_image
                .as_deref(),
            Some("python:3.13")
        );
    }

    #[test]
    fn unknown_fields_survive_toml_and_json_round_trips() {
        let config = TaskConfig::parse(HARBOR).unwrap();
        assert!(config.extra.contains_key("future_root"));
        assert_eq!(config.agent.extra["future_agent"].as_bool(), Some(true));
        assert_eq!(
            config.environment.extra["future_env"].as_str(),
            Some("kept")
        );

        let text = toml::to_string(&config).unwrap();
        assert_eq!(TaskConfig::parse(&text).unwrap(), config);
        let json = serde_json::to_string(&config).unwrap();
        assert_eq!(serde_json::from_str::<TaskConfig>(&json).unwrap(), config);
    }

    #[test]
    fn empty_config_uses_harbor_defaults() {
        let config = TaskConfig::parse("").unwrap();
        assert_eq!(config, TaskConfig::default());
        assert_eq!(config.schema_version(), DEFAULT_SCHEMA_VERSION);
        assert_eq!(config.verifier.timeout_sec, 600.0);
        assert_eq!(config.environment.network(), NetworkMode::Public);
        assert!(config.verifier_environment(None).is_none());
        assert_eq!(config.effective_grader().kind, GraderKind::Script);
    }

    #[test]
    fn migrates_legacy_fields() {
        let config = TaskConfig::parse(
            "version = \"1.0\"\n[environment]\nmemory = \"2G\"\nstorage = \"512m\"\nallow_internet = false\n",
        )
        .unwrap();
        assert_eq!(config.schema_version(), "1.0");
        assert!(config.extra.is_empty());
        assert_eq!(config.environment.memory_mb, Some(2048));
        assert_eq!(config.environment.storage_mb, Some(512));
        assert_eq!(config.environment.network(), NetworkMode::NoNetwork);

        let explicit = TaskConfig::parse(
            "[environment]\nallow_internet = false\nnetwork_mode = \"public\"\nmemory = \"1G\"\nmemory_mb = 1024\n",
        )
        .unwrap();
        assert_eq!(explicit.environment.network(), NetworkMode::Public);

        for bad in [
            "[environment]\nmemory = \"2G\"\nmemory_mb = 1\n",
            "[environment]\nmemory = \"lots\"\n",
            "[environment]\nmemory = \"2é\"\n",
            "[environment]\nstorage = \"\"\n",
        ] {
            assert!(TaskConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn metadata_may_hold_any_types() {
        let config = TaskConfig::parse("[metadata]\ntags = \"solo\"\ndifficulty = 3\n").unwrap();
        assert_eq!(config.tags(), ["solo"]);
        assert_eq!(config.metadata_str("difficulty"), None);
    }

    #[test]
    fn rejects_wrong_types() {
        for bad in [
            "agent = 3",
            "[environment]\ngpus = -1",
            "[environment]\nmemory_mb = 1.5",
            "[environment]\nos = \"plan9\"",
            "[agent]\nnetwork_mode = \"sometimes\"",
            "[[steps]]\nmin_reward = 1",
            "perf_gates = 3",
        ] {
            assert!(TaskConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_native_extensions() {
        let config = TaskConfig::parse(
            r#"
[grader]
kind = "composite"

[[grader.graders]]
kind = "command"
command = "cargo test"

[[grader.graders]]
type = "llm-judge"
rubric = "Is it clear?"
samples = 3
required = false

[[grader.graders]]
kind = "perf"
command = "./bench"
[grader.graders.perf_gates.speedup]
op = "gte"
threshold = 2

[perf_gates]
latency = { op = "<", threshold = 15, unit = "ms" }
tail = { metric = "p99", op = "lte", threshold = 30.5 }

[local_ns]
setup = "make"
requires = ["git", "cargo"]

[mutants]
off-by-one = "mutants/off.patch"
no-lock = { gate_id = "locking", file = "a.py", old = "lock()", new = "pass", replace_all = true }
"#,
        )
        .unwrap();
        let grader = config.effective_grader();
        assert_eq!(grader.kind, GraderKind::Composite);
        assert_eq!(grader.graders[1].kind, GraderKind::LlmJudge);
        assert!(grader.graders[0].required && !grader.graders[1].required);
        assert_eq!(grader.graders[2].perf_gates[0].metric, "speedup");
        assert_eq!(grader.perf_gates.len(), 2);
        assert_eq!(config.perf_gates[0].to_string(), "latency < 15 ms");
        assert_eq!(config.perf_gates[1].metric, "p99");
        assert_eq!(config.perf_gates[1].name.as_deref(), Some("tail"));

        let local_ns = config.local_ns.as_ref().unwrap();
        assert!(local_ns.enabled);
        assert_eq!(local_ns.setup, ["make"]);
        assert_eq!(local_ns.requires, ["git", "cargo"]);

        let mutant = |id: &str| config.mutants.iter().find(|m| m.id == id).unwrap();
        assert_eq!(
            mutant("off-by-one").patch.as_deref(),
            Some("mutants/off.patch")
        );
        assert_eq!(mutant("no-lock").gate.as_deref(), Some("locking"));
        assert!(mutant("no-lock").replace_all);

        let text = toml::to_string(&config).unwrap();
        assert_eq!(TaskConfig::parse(&text).unwrap(), config);
    }

    #[test]
    fn native_lists_accept_arrays_and_reject_typos() {
        let config = TaskConfig::parse(
            "[[perf_gates]]\nmetric = \"rss\"\nop = \"lte\"\nthreshold = 64\nunit = \"MiB\"\n\
             [[mutants]]\nid = \"m\"\nscript = \"m.sh\"\n",
        )
        .unwrap();
        assert_eq!(config.perf_gates[0].unit.as_deref(), Some("MiB"));
        assert_eq!(config.mutants[0].script.as_deref(), Some("m.sh"));

        for bad in [
            "[[perf_gates]]\nmetric = \"rss\"\nop = \"lte\"\ntreshold = 64\n",
            "[[perf_gates]]\nmetric = \"rss\"\nthreshold = 64\n",
            "[perf_gates]\nrss = 64\n",
            "[mutants]\nm = { pach = \"x\" }\n",
            "[mutants]\nm = 1\n",
        ] {
            assert!(TaskConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn perf_gate_boundaries() {
        let gate = |op| PerfGate {
            metric: "x".into(),
            op,
            threshold: 10.0,
            ..PerfGate::default()
        };
        for (op, below, equal, above) in [
            (GateOp::Lt, true, false, false),
            (GateOp::Lte, true, true, false),
            (GateOp::Gt, false, false, true),
            (GateOp::Gte, false, true, true),
        ] {
            assert_eq!(gate(op).passes(9.0), below, "{op}");
            assert_eq!(gate(op).passes(10.0), equal, "{op}");
            assert_eq!(gate(op).passes(11.0), above, "{op}");
            assert!(!gate(op).passes(f64::NAN), "{op}");
        }
    }

    #[test]
    fn loads_a_task_and_strips_canaries() {
        let temp = tempfile::tempdir().unwrap();
        let dir = make_task(temp.path(), "widget", "[task]\nname = \"acme/w\"\n");
        write(
            &dir,
            INSTRUCTION_FILE,
            "<!-- CANARY abc -->\n# canary xyz\n\n# Title\nmentions a canary\n",
        );
        let task = load_task(&dir).unwrap();
        assert_eq!((task.id.as_str(), task.name.as_str()), ("widget", "acme/w"));
        assert_eq!(task.instruction, "# Title\nmentions a canary\n");
        assert_eq!(load_task(dir.join(TASK_FILE)).unwrap(), task);

        let json = serde_json::to_string(&task).unwrap();
        assert_eq!(serde_json::from_str::<TaskSpec>(&json).unwrap(), task);

        fs::remove_file(dir.join(INSTRUCTION_FILE)).unwrap();
        assert!(matches!(
            load_task(&dir),
            Err(TaskError::MissingInstruction { .. })
        ));
    }

    #[test]
    fn multi_step_tasks_read_instructions_per_step() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("multi");
        write(
            &dir,
            TASK_FILE,
            "[[steps]]\nname = \"one\"\n[[steps]]\nname = \"two\"\n",
        );
        write(&dir, "steps/one/instruction.md", "first");
        write(&dir, "steps/two/instruction.md", "second");
        write(&dir, "steps/one/tests/test.sh", "true");
        let task = load_task(&dir).unwrap();
        assert_eq!(task.instruction, "");
        assert_eq!(task.step_instruction("two").unwrap(), "second");
        assert!(task.step_instruction("../one").is_err());
        assert!(task.step_instruction("three").is_err());

        // Step two has no tests of its own and there is no shared script.
        assert_eq!(codes(&task.validate().errors), ["missing_tests"]);
        write(&dir, "tests/test.sh", "true");
        assert!(task.validate().valid);
    }

    #[test]
    fn selects_single_tasks_directories_and_ids() {
        let (temp, options) = fixture();
        assert_eq!(ids(&["benchmarks/systems/alpha"], &options), ["alpha"]);
        assert_eq!(
            ids(&["./benchmarks/systems/alpha/task.toml"], &options),
            ["alpha"]
        );
        let absolute = temp.path().join("benchmarks/perf/fast");
        assert_eq!(ids(&[absolute.to_str().unwrap()], &options), ["fast"]);
        assert_eq!(ids(&["beta"], &options), ["beta"]);
        assert_eq!(ids(&["systems/beta"], &options), ["beta"]);
        assert_eq!(
            ids(&["benchmarks/systems"], &options),
            ["alpha", "beta", "gamma"]
        );
        assert_eq!(ids(&[], &options), ["fast", "alpha", "beta", "gamma"]);
        // Overlapping selectors yield each task once.
        assert_eq!(
            ids(&["alpha", "@systems", "benchmarks/systems/alpha"], &options),
            ["alpha", "beta", "gamma"]
        );
    }

    #[test]
    fn selects_globs() {
        let (temp, options) = fixture();
        assert_eq!(
            ids(&["benchmarks/*/*a"], &options),
            ["alpha", "beta", "gamma"]
        );
        assert_eq!(ids(&["benchmarks/**/fast"], &options), ["fast"]);
        assert_eq!(ids(&["benchmarks/p*"], &options), ["fast"]);
        assert_eq!(ids(&["{alpha,fast}"], &options), ["fast", "alpha"]);
        assert_eq!(ids(&["systems/[ab]*"], &options), ["alpha", "beta"]);
        assert_eq!(
            ids(&["benchmarks/{systems/alpha,perf/fast}"], &options),
            ["fast", "alpha"]
        );
        let absolute = format!("{}/benchmarks/perf/*", temp.path().display());
        assert_eq!(ids(&[&absolute], &options), ["fast"]);

        assert!(matches!(
            discover_tasks(&["zzz*"], &options),
            Err(TaskError::NotFound { .. })
        ));
        assert!(matches!(
            discover_tasks(&["a[b"], &options),
            Err(TaskError::InvalidGlob { .. })
        ));
    }

    #[test]
    fn splits_globs_at_the_literal_prefix() {
        assert_eq!(split_glob("a/b/*c/d"), ("a/b/", "*c/d"));
        assert_eq!(split_glob("/*"), ("/", "*"));
        assert_eq!(split_glob("x*"), ("", "x*"));
        assert_eq!(split_glob("../{a,b}"), ("../", "{a,b}"));
    }

    #[test]
    fn filters_by_tag() {
        let (_temp, mut options) = fixture();
        assert_eq!(ids(&["tag:db"], &options), ["alpha", "beta"]);
        assert_eq!(ids(&["tag:DB", "!tag:rust"], &options), ["beta"]);
        assert_eq!(ids(&["@systems", "tag:rust"], &options), ["alpha"]);
        assert!(ids(&["tag:nothing"], &options).is_empty());

        options.tags = vec!["rust".into(), "slow".into()];
        assert_eq!(ids(&[], &options), ["fast", "alpha", "gamma"]);
        options.exclude_tags = vec!["slow".into()];
        assert_eq!(ids(&[], &options), ["fast", "alpha"]);
    }

    #[test]
    fn selects_suites() {
        let (temp, options) = fixture();
        let benchmarks = temp.path().join("benchmarks");
        assert_eq!(ids(&["@systems"], &options), ["alpha", "beta", "gamma"]);
        assert_eq!(ids(&["@systems/*eta"], &options), ["beta"]);
        for missing in ["@nope", "@", "@.."] {
            assert!(
                matches!(
                    discover_tasks(&[missing], &options),
                    Err(TaskError::SuiteNotFound { .. })
                ),
                "{missing}"
            );
        }

        write(
            &benchmarks,
            "systems/suite.toml",
            "description = \"d\"\nexclude = [\"g*\"]\nexclude_tags = [\"rust\"]\nowner = \"me\"\n",
        );
        assert_eq!(ids(&["@systems"], &options), ["beta"]);
        assert_eq!(ids(&["benchmarks/systems"], &options), ["beta"]);
        // An explicit path is not subject to the suite's filters.
        assert_eq!(
            ids(&["@systems", "benchmarks/systems/alpha"], &options),
            ["alpha", "beta"]
        );

        write(
            &benchmarks,
            "picks/suite.toml",
            "name = \"rusty\"\ntasks = [\"../**\"]\ntags = [\"rust\"]\n",
        );
        assert_eq!(ids(&["@rusty"], &options), ["fast", "alpha"]);
        assert_eq!(ids(&["@picks"], &options), ["fast", "alpha"]);

        let suites = discover_suites(&options).unwrap();
        let names: Vec<_> = suites.iter().map(|suite| suite.name.as_str()).collect();
        assert_eq!(names, ["perf", "rusty", "systems"]);
        assert_eq!(suites[2].extra["owner"].as_str(), Some("me"));

        write(
            &benchmarks,
            "picks/suite.toml",
            "tasks = [\"../systems/alpha\", \"gone\"]\n",
        );
        assert_eq!(
            discover_tasks(&["@picks"], &options),
            Err(TaskError::NotFound {
                selector: "@picks/gone".into()
            })
        );
    }

    #[test]
    fn walk_skips_noise_and_survives_symlink_cycles() {
        let (temp, options) = fixture();
        let systems = temp.path().join("benchmarks/systems");
        make_task(&systems, ".hidden/one", MINIMAL);
        make_task(&systems, "node_modules/two", MINIMAL);
        make_task(&systems, "target/three", MINIMAL);
        write(&systems, "target/CACHEDIR.TAG", "");
        make_task(&systems, "alpha/tests/nested", MINIMAL);
        symlink(&systems, systems.join("cycle")).unwrap();
        assert_eq!(ids(&["@systems"], &options), ["alpha", "beta", "gamma"]);

        let outside = make_task(temp.path(), "elsewhere/linked", MINIMAL);
        symlink(outside, systems.join("link")).unwrap();
        assert_eq!(
            ids(&["@systems"], &options),
            ["alpha", "beta", "gamma", "linked"]
        );
        assert_eq!(ids(&["benchmarks/systems/li*"], &options), ["linked"]);
    }

    #[test]
    fn lenient_discovery_keeps_good_tasks() {
        let (temp, options) = fixture();
        write(
            &temp.path().join("benchmarks/systems/beta"),
            TASK_FILE,
            "not toml",
        );
        make_task(temp.path(), "benchmarks/perf/alpha", MINIMAL);

        let found = discover_tasks_lenient::<&str>(&[], &options).unwrap();
        let found_ids: Vec<_> = found.tasks.iter().map(|task| task.id.as_str()).collect();
        assert_eq!(found_ids, ["alpha", "fast", "gamma"]);
        assert_eq!(found.errors.len(), 2);
        assert!(
            found
                .errors
                .iter()
                .any(|error| matches!(error, TaskError::Parse { .. }))
        );
        assert!(
            found
                .errors
                .iter()
                .any(|error| matches!(error, TaskError::DuplicateId { id, .. } if id == "alpha"))
        );
        assert!(discover_tasks::<&str>(&[], &options).is_err());
    }

    #[test]
    fn default_roots_find_the_nearest_benchmarks_directory() {
        let (temp, _) = fixture();
        let nested = temp.path().join("src/deep");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            default_task_roots(&nested)[0],
            temp.path().join("benchmarks").canonicalize().unwrap()
        );
    }

    #[test]
    fn valid_task_reports_engines_and_hash() {
        let report = validate_toml(MINIMAL);
        assert!(report.valid, "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(
            report.supported_engines,
            [
                EngineKind::LocalNs,
                EngineKind::Docker,
                EngineKind::Modal,
                EngineKind::Ssh
            ]
        );
        assert_eq!(report.sha256.as_ref().unwrap().len(), 64);
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"local-ns\""));
        assert_eq!(
            serde_json::from_str::<TaskValidation>(&json).unwrap(),
            report
        );
    }

    #[test]
    fn broken_tasks_validate_to_errors() {
        let report = validate_toml("nonsense");
        assert!(!report.valid);
        assert_eq!(codes(&report.errors), ["invalid_config"]);
        assert!(report.sha256.is_some());

        let report = validate_task("/definitely/not/here");
        assert_eq!(codes(&report.errors), ["invalid_config"]);
        assert_eq!(report.sha256, None);

        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "bare/task.toml", "");
        let report = validate_task(temp.path().join("bare"));
        assert_eq!(
            codes(&report.errors),
            ["missing_instruction", "missing_tests"]
        );
        assert_eq!(
            codes(&report.warnings),
            ["missing_solution", "missing_environment"]
        );
    }

    #[test]
    fn engine_support_follows_requirements() {
        use EngineKind::{Docker, LocalNs, Modal, Ssh};
        let engines = |toml: &str, files: &[&str]| {
            let temp = tempfile::tempdir().unwrap();
            let dir = make_task(temp.path(), "task", toml);
            for file in files {
                write(&dir, file, "FROM scratch\n");
            }
            validate_task(&dir).supported_engines
        };
        assert_eq!(engines("", &["environment/docker-compose.yaml"]), [Docker]);
        assert_eq!(engines("", &["tests/Dockerfile"]), [Docker, Modal]);
        assert_eq!(
            engines("[local_ns]\n", &["tests/Dockerfile"]),
            [LocalNs, Docker, Modal, Ssh]
        );
        assert_eq!(
            engines("[local_ns]\nenabled = false\n", &[]),
            [Docker, Modal, Ssh]
        );
        assert_eq!(
            engines("[environment]\ngpus = 1\n", &[]),
            [Docker, Modal, Ssh]
        );
        assert_eq!(
            engines(
                "[agent]\nnetwork_mode = \"allowlist\"\nallowed_hosts = [\"a.com\"]\n",
                &[]
            ),
            [Docker, Modal]
        );

        let temp = tempfile::tempdir().unwrap();
        let dir = make_task(temp.path(), "task", "");
        fs::remove_dir_all(dir.join("environment")).unwrap();
        write(&dir, "environment/Dockerfile", "FROM scratch\n");
        assert_eq!(validate_task(&dir).supported_engines, [Docker, Modal]);

        let windows = validate_toml("[environment]\nos = \"windows\"\n");
        assert!(windows.supported_engines.is_empty());
        assert!(codes(&windows.errors).contains(&"no_supported_engine"));
    }

    #[test]
    fn reports_semantic_errors() {
        for (toml, code) in [
            ("[task]\nname = \"noslash\"", "invalid_name"),
            ("[task]\nname = \"a/b\"\nversion = \"\"", "invalid_version"),
            ("[agent]\ntimeout_sec = 0", "invalid_timeout"),
            ("[verifier]\ntimeout_sec = inf", "invalid_timeout"),
            ("[environment]\ncpus = 0", "invalid_resource"),
            ("[environment]\nmemory_mb = 0", "invalid_resource"),
            ("[agent]\nallowed_hosts = []", "invalid_network"),
            (
                "[environment]\nallowed_hosts = [\"a.com\"]",
                "invalid_network",
            ),
            (
                "[agent]\nnetwork_mode = \"allowlist\"\nallowed_hosts = [\"http://a.com\"]",
                "invalid_network",
            ),
            (
                "[verifier]\nenvironment_mode = \"shared\"\n[verifier.environment]",
                "conflicting_verifier_mode",
            ),
            (
                "[[verifier.collect]]\ncommand = \"x\"\nservice = \"-bad\"",
                "invalid_service",
            ),
            (
                "[[environment.mcp_servers]]\nname = \"x\"",
                "invalid_mcp_server",
            ),
            (
                "[environment.tpu]\ntype = \"v6e\"\ntopology = \"8\"",
                "invalid_tpu",
            ),
            (
                "[environment.healthcheck]\ncommand = \" \"",
                "missing_command",
            ),
            ("artifacts = [\"/a/../b\"]", "unsafe_path"),
            (
                "artifacts = [{ source = \"/a\", destination = \"/etc\" }]",
                "unsafe_path",
            ),
            (
                "artifacts = [{ source = \"/a\", destination = \"manifest.json\" }]",
                "unsafe_path",
            ),
            (
                "artifacts = [{ source = \"a\", service = \"db\" }]",
                "relative_sidecar_source",
            ),
            ("[[steps]]\nname = \"../up\"", "unsafe_path"),
            (
                "[[steps]]\nname = \"a\"\n[[steps]]\nname = \"a\"",
                "duplicate_step",
            ),
            ("[grader]\nkind = \"command\"", "missing_command"),
            (
                "[grader]\nkind = \"perf\"\ncommand = \"x\"",
                "missing_perf_gates",
            ),
            ("[grader]\nkind = \"llm-judge\"", "missing_rubric"),
            ("[grader]\nkind = \"composite\"", "missing_graders"),
            ("[grader]\nweight = -1", "invalid_weight"),
            (
                "[grader]\nkind = \"llm-judge\"\nrubric_path = \"../x\"",
                "unsafe_path",
            ),
            (
                "[perf_gates]\nx = { op = \"lt\", threshold = nan }",
                "invalid_perf_gate",
            ),
            ("[local_ns]\nworkspace = \"missing\"", "missing_file"),
            ("[local_ns]\nro_binds = [\"usr\"]", "unsafe_path"),
            ("[mutants]\nm = \"missing.patch\"", "missing_file"),
            ("[[mutants]]\nid = \"m\"", "invalid_mutant"),
            (
                "[[mutants]]\nid = \"m\"\nfile = \"a\"\nold = \"x\"",
                "invalid_mutant",
            ),
            (
                "[[mutants]]\nid = \"m\"\nfile = \"a\"\nold = \"x\"\nnew = \"x\"",
                "invalid_mutant",
            ),
            (
                "[[mutants]]\nid = \"m\"\nscript = \"tests/test.sh\"\npatch = \"tests/test.sh\"",
                "invalid_mutant",
            ),
            (
                "[[mutants]]\nid = \"m\"\nscript = \"tests/test.sh\"\n[[mutants]]\nid = \"m\"\nscript = \"tests/test.sh\"",
                "duplicate_mutant",
            ),
        ] {
            let report = validate_toml(toml);
            assert!(!report.valid, "{toml}");
            assert!(
                codes(&report.errors).contains(&code),
                "{toml}: expected {code}, got {:?}",
                report.errors
            );
        }
    }

    #[test]
    fn reports_warnings_without_failing() {
        for (toml, code) in [
            ("[perf_gate]\nx = 1", "unknown_field"),
            ("[environment]\nmemory = \"1G\"", "deprecated_field"),
            ("schema_version = \"2.0\"", "unknown_schema_version"),
            ("multi_step_reward_strategy = \"mean\"", "unused_field"),
            ("[agent]\nnetwork_mode = \"allowlist\"", "empty_allowlist"),
            (
                "[grader]\nkind = \"llm-judge\"\nrubric = \"r\"",
                "non_deterministic",
            ),
            (
                "[grader]\nkind = \"composite\"\ngraders = [{ kind = \"script\", required = false }]",
                "no_required_grader",
            ),
        ] {
            let report = validate_toml(toml);
            assert!(report.valid, "{toml}: {:?}", report.errors);
            assert!(
                codes(&report.warnings).contains(&code),
                "{toml}: expected {code}, got {:?}",
                report.warnings
            );
        }
    }

    #[test]
    fn test_script_is_only_required_when_used() {
        let missing_test = |toml: &str| {
            let temp = tempfile::tempdir().unwrap();
            let dir = make_task(temp.path(), "task", toml);
            fs::remove_file(dir.join("tests/test.sh")).unwrap();
            validate_task(&dir)
        };
        assert_eq!(codes(&missing_test("").errors), ["missing_tests"]);
        assert!(missing_test("[grader]\nkind = \"command\"\ncommand = \"true\"").valid);
        let separate = missing_test("[verifier]\nenvironment_mode = \"separate\"");
        assert!(separate.valid);
        assert_eq!(codes(&separate.warnings), ["missing_tests"]);
    }

    #[test]
    fn allowed_host_syntax_matches_harbor() {
        for good in [
            "example.com",
            "Example.COM.",
            "*.example.com",
            "192.0.2.1",
            "192.0.2.0/24",
            "0.0.0.0/0",
            "192.0.2.1/32",
            "2001:db8::1",
            "2001:db8::/32",
            "::/0",
        ] {
            assert!(is_allowed_host(good), "{good}");
        }
        for bad in [
            "",
            "https://example.com",
            "example.com:443",
            "example.com/path",
            "a.*.com",
            "*.",
            "*.1.2.3.4",
            "192.0.2.1/24",
            "192.0.2.0/33",
            "2001:db8::1/32",
            "[::1]",
            "-a.com",
            "a_b.com",
        ] {
            assert!(!is_allowed_host(bad), "{bad}");
        }
    }

    #[test]
    fn hash_tracks_content_paths_modes_and_links() {
        let temp = tempfile::tempdir().unwrap();
        let first = make_task(temp.path(), "a/task", MINIMAL);
        let second = make_task(temp.path(), "b/task", MINIMAL);
        let base = hash_task_dir(&first).unwrap();
        assert_eq!(hash_task_dir(&second).unwrap(), base);

        write(&first, "tests/__pycache__/x.pyc", "junk");
        write(&first, ".git/HEAD", "junk");
        assert_eq!(hash_task_dir(&first).unwrap(), base);

        let mut seen = HashSet::from([base]);
        let mut changed = |dir: &Path| assert!(seen.insert(hash_task_dir(dir).unwrap()));
        let script = second.join("tests/test.sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        changed(&second);
        write(&second, "tests/test.sh", "different");
        changed(&second);
        fs::rename(&script, second.join("tests/moved.sh")).unwrap();
        changed(&second);
        symlink("moved.sh", &script).unwrap();
        changed(&second);
        fs::remove_file(&script).unwrap();
        symlink("other.sh", &script).unwrap();
        changed(&second);
    }

    #[test]
    fn hundred_tasks_discover_and_validate_under_15ms() {
        let temp = tempfile::tempdir().unwrap();
        for index in 0..100 {
            make_task(
                temp.path(),
                &format!("benchmarks/suite-{}/task-{index:03}", index % 5),
                &tagged("[\"perf\"]"),
            );
        }
        let options = DiscoverOptions {
            cwd: Some(temp.path().to_path_buf()),
            roots: vec![PathBuf::from("benchmarks")],
            ..DiscoverOptions::default()
        };
        // Best of several runs, so other tests competing for cores do not decide it.
        let limit = Duration::from_millis(15);
        let mut best = Duration::MAX;
        for _ in 0..5 {
            let start = Instant::now();
            let tasks = discover_tasks::<&str>(&[], &options).unwrap();
            let reports = validate_tasks(&tasks);
            best = best.min(start.elapsed());
            assert_eq!(tasks.len(), 100);
            assert!(reports.iter().all(|report| report.valid));
        }
        eprintln!("100 tasks discovered and validated in {best:?} (best of five)");
        assert!(best < limit, "100 tasks took {best:?}");
    }
}
