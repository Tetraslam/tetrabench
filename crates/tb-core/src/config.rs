//! User and project configuration.
//!
//! Precedence, lowest to highest: built-in defaults, `~/.config/tetrabench/config.toml`,
//! the nearest project `tetrabench.toml`, then an optional named profile
//! ([`TbConfig::with_profile`]). Tables merge key by key; scalars and arrays replace.
//!
//! Credentials are only ever held as a [`SecretRef`], never as a value. Errors from this module
//! omit file contents, so a secret pasted into the wrong place is not echoed to logs.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
use toml::{Table, Value};

pub const USER_CONFIG_FILE: &str = "config.toml";
pub const PROJECT_CONFIG_FILE: &str = "tetrabench.toml";
pub const DEFAULT_PORT: u16 = 4740;
pub const DEFAULT_STORAGE_ENDPOINT: &str = "https://t3.storage.dev";
pub const DEFAULT_EVENTSD_URL: &str = "http://127.0.0.1:4731/emit";

const APP: &str = "tetrabench";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{}:{line}:{column}: {message}", path.display())]
    Parse {
        path: PathBuf,
        line: usize,
        column: usize,
        message: String,
    },
    #[error("{} is a tetrabench v0.3 config, which v2 cannot read; move it aside", path.display())]
    Legacy { path: PathBuf },
    #[error("invalid config: {field}: {reason}")]
    Invalid { field: String, reason: String },
    #[error("unknown profile `{name}` (available: {available})")]
    UnknownProfile { name: String, available: String },
}

fn invalid(field: impl Into<String>, reason: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        field: field.into(),
        reason: reason.into(),
    }
}

// ---------------------------------------------------------------------------
// Secret references
// ---------------------------------------------------------------------------

/// Where to find a secret at runtime. Holds the location, never the secret.
///
/// Written as a string: `env:NAME`, `opa:op://vault/item/field` (or a bare `op://...`),
/// `file:/abs/path` or `file:~/path`, `profile:name`. The `{file:...}` form used by harness
/// configs is accepted too.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SecretRef {
    /// Environment variable name.
    Env(String),
    /// 1Password reference, `op://vault/item/field`.
    Opa(String),
    /// File whose contents are the secret. May start with `~/`; see [`expand_tilde`].
    File(PathBuf),
    /// Isolated native login profile owned by a harness (OAuth, setup token).
    NativeProfile(String),
}

/// The input was not a well-formed reference. Deliberately does not contain the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "expected a secret reference (env:NAME, opa:op://vault/item/field, file:/path or profile:name), not a literal value"
)]
pub struct InvalidSecretRef;

impl SecretRef {
    /// Checks that the payload is shaped like a location. Serialization goes through this, so a
    /// raw key wrongly placed in a variant fails to serialize.
    pub fn validate(&self) -> Result<(), InvalidSecretRef> {
        let ok = match self {
            Self::Env(name) => is_env_name(name) && !looks_like_secret(name),
            Self::Opa(uri) => uri.strip_prefix("op://").is_some_and(|rest| {
                !uri.chars().any(char::is_control)
                    && rest.split('/').count() >= 3
                    && rest.split('/').all(|part| !part.trim().is_empty())
            }),
            Self::File(path) => {
                (path.is_absolute() || path.starts_with("~"))
                    && path.file_name().is_some()
                    && path != Path::new("~")
                    && path
                        .to_str()
                        .is_some_and(|p| !p.chars().any(char::is_control))
            }
            Self::NativeProfile(name) => {
                !name.is_empty()
                    && !name.starts_with('.')
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                    && !looks_like_secret(name)
            }
        };
        if ok { Ok(()) } else { Err(InvalidSecretRef) }
    }
}

fn is_env_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Catches common token formats that would otherwise pass as an identifier.
fn looks_like_secret(value: &str) -> bool {
    const PREFIXES: [&str; 9] = [
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "tsec_",
        "hf_",
    ];
    PREFIXES.iter().any(|prefix| value.starts_with(prefix))
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.validate().is_err() {
            return f.write_str("<invalid secret reference>");
        }
        match self {
            Self::Env(name) => write!(f, "env:{name}"),
            Self::Opa(uri) => write!(f, "opa:{uri}"),
            Self::File(path) => write!(f, "file:{}", path.display()),
            Self::NativeProfile(name) => write!(f, "profile:{name}"),
        }
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretRef({self})")
    }
}

impl FromStr for SecretRef {
    type Err = InvalidSecretRef;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let input = input.trim();
        let input = input
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
            .unwrap_or(input);
        let secret = if input.starts_with("op://") {
            Self::Opa(input.to_owned())
        } else {
            match input.split_once(':').ok_or(InvalidSecretRef)? {
                ("env", name) => Self::Env(name.to_owned()),
                ("opa", uri) => Self::Opa(uri.to_owned()),
                ("file", path) => Self::File(PathBuf::from(path)),
                ("profile", name) => Self::NativeProfile(name.to_owned()),
                _ => return Err(InvalidSecretRef),
            }
        };
        secret.validate()?;
        Ok(secret)
    }
}

impl Serialize for SecretRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate().map_err(ser::Error::custom)?;
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Untagged so that a non-string value is reported without being quoted.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Other(de::IgnoredAny),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Text(text) => text.parse().map_err(de::Error::custom),
            Raw::Other(_) => Err(de::Error::custom(InvalidSecretRef)),
        }
    }
}

// ---------------------------------------------------------------------------
// Base directories
// ---------------------------------------------------------------------------

/// Platform directories the defaults derive from. Honors the `XDG_*` variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseDirs {
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
    pub runtime: Option<PathBuf>,
}

impl BaseDirs {
    pub fn detect() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        Self {
            config: dirs::config_dir().unwrap_or_else(|| home.join(".config")),
            data: dirs::data_dir().unwrap_or_else(|| home.join(".local/share")),
            cache: dirs::cache_dir().unwrap_or_else(|| home.join(".cache")),
            runtime: dirs::runtime_dir(),
            home,
        }
    }

    pub fn user_config_path(&self) -> PathBuf {
        self.config.join(APP).join(USER_CONFIG_FILE)
    }

    /// Without `XDG_RUNTIME_DIR` the socket goes in the data dir, since `/tmp` is shared.
    fn socket_path(&self) -> PathBuf {
        match &self.runtime {
            Some(runtime) => runtime.join("tetrabench.sock"),
            None => self.data.join(APP).join("tetrabench.sock"),
        }
    }
}

/// Expands a leading `~` or `~/`. Other paths are returned unchanged.
pub fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) if rest.as_os_str().is_empty() => home.to_path_buf(),
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TbConfig {
    /// `eventsd` emit endpoint. An empty string disables emission.
    pub eventsd_url: String,
    pub daemon: DaemonConfig,
    pub paths: PathsConfig,
    pub defaults: RunDefaults,
    pub storage: StorageConfig,
    pub ntfy: NtfyConfig,
    pub runs: RunsBridgeConfig,
    /// Defaults per harness, keyed by harness name (`opencode`, `claude-code`, ...).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub harnesses: BTreeMap<String, HarnessConfig>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, Profile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    pub bind: SocketAddr,
    pub socket: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PathsConfig {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    /// Additional roots scanned for benchmark suites and tasks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub task_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EngineKind {
    LocalNs,
    Docker,
    Modal,
    Ssh,
    Plugin,
}

impl EngineKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalNs => "local-ns",
            Self::Docker => "docker",
            Self::Modal => "modal",
            Self::Ssh => "ssh",
            Self::Plugin => "plugin",
        }
    }
}

/// Applied to a run when neither the CLI nor a profile says otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunDefaults {
    pub engine: EngineKind,
    pub harness: String,
    pub models: Vec<String>,
    pub attempts: u32,
    pub concurrency: u32,
    /// Overrides the per-task agent timeout when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    pub tags: Vec<String>,
}

/// S3-compatible artifact storage. Sync is off until `bucket` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub endpoint: String,
    pub region: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    pub prefix: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_key_id: Option<SecretRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_access_key: Option<SecretRef>,
}

/// Push notifications. Off until `topic` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NtfyConfig {
    pub server: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<SecretRef>,
}

/// Interop with the `runs` CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunsBridgeConfig {
    pub enabled: bool,
    /// Defaults to `<data_dir>/runs`; see [`TbConfig::runs_export_dir`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<SecretRef>,
    /// Harness mod stack, base first. `Some([])` clears an inherited stack.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mods: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// Plain environment variables. Credentials belong in `secrets`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Environment variables resolved from secret references at launch.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, SecretRef>,
}

/// Named preset layered over `defaults` and `harnesses`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<EngineKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub harnesses: BTreeMap<String, HarnessConfig>,
}

impl Default for TbConfig {
    fn default() -> Self {
        Self::for_dirs(&BaseDirs::detect())
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        TbConfig::default().daemon
    }
}

impl Default for PathsConfig {
    fn default() -> Self {
        TbConfig::default().paths
    }
}

impl Default for RunDefaults {
    fn default() -> Self {
        Self {
            engine: EngineKind::Docker,
            harness: "opencode".to_owned(),
            models: Vec::new(),
            attempts: 1,
            concurrency: 4,
            timeout_secs: None,
            tags: Vec::new(),
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_STORAGE_ENDPOINT.to_owned(),
            region: "auto".to_owned(),
            bucket: None,
            prefix: APP.to_owned(),
            access_key_id: None,
            secret_access_key: None,
        }
    }
}

impl Default for NtfyConfig {
    fn default() -> Self {
        Self {
            server: "https://ntfy.sh".to_owned(),
            topic: None,
            token: None,
        }
    }
}

impl Default for RunsBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            export_dir: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

impl TbConfig {
    /// Built-in defaults for the given directories.
    pub fn for_dirs(dirs: &BaseDirs) -> Self {
        Self {
            eventsd_url: DEFAULT_EVENTSD_URL.to_owned(),
            daemon: DaemonConfig {
                bind: SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT)),
                socket: dirs.socket_path(),
            },
            paths: PathsConfig {
                data_dir: dirs.data.join(APP),
                cache_dir: dirs.cache.join(APP),
                task_dirs: Vec::new(),
            },
            defaults: RunDefaults::default(),
            storage: StorageConfig::default(),
            ntfy: NtfyConfig::default(),
            runs: RunsBridgeConfig::default(),
            harnesses: BTreeMap::new(),
            profiles: BTreeMap::new(),
        }
    }

    /// Loads user settings and safe defaults from the nearest project. The legacy
    /// v0.3 user file is left untouched; its credentials are never imported.
    pub fn load(start: Option<&Path>) -> Result<Self, ConfigError> {
        Self::discover(&BaseDirs::detect(), start)
    }

    fn discover(dirs: &BaseDirs, start: Option<&Path>) -> Result<Self, ConfigError> {
        let project = start.and_then(find_project_config);
        let mut merged = to_table(&Self::for_dirs(dirs))?;
        match read_layer(&dirs.user_config_path(), &dirs.home) {
            Ok(Some(layer)) => merge_tables(&mut merged, layer),
            Ok(None) | Err(ConfigError::Legacy { .. }) => {}
            Err(e) => return Err(e),
        }
        if let Some(path) = project
            && let Some(layer) = read_layer(&path, &dirs.home)?
        {
            check_project(&layer)?;
            merge_tables(&mut merged, layer);
        }
        let config = from_table(merged)?;
        config.validate()?;
        Ok(config)
    }

    /// Loads explicit, trusted files with full override privileges. A missing file counts as empty.
    pub fn load_from(
        dirs: &BaseDirs,
        user: &Path,
        project: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let mut merged = to_table(&Self::for_dirs(dirs))?;
        for path in std::iter::once(user).chain(project) {
            if let Some(layer) = read_layer(path, &dirs.home)? {
                merge_tables(&mut merged, layer);
            }
        }
        let config: Self = from_table(merged)?;
        config.validate()?;
        Ok(config)
    }

    /// Returns this config with the named profile applied to `defaults` and `harnesses`.
    pub fn with_profile(&self, name: &str) -> Result<Self, ConfigError> {
        let profile = self
            .profiles
            .get(name)
            .ok_or_else(|| ConfigError::UnknownProfile {
                name: name.to_owned(),
                available: if self.profiles.is_empty() {
                    "none".to_owned()
                } else {
                    let names: Vec<&str> = self.profiles.keys().map(String::as_str).collect();
                    names.join(", ")
                },
            })?;

        let mut defaults = to_table(profile)?;
        defaults.remove("description");
        let harnesses = defaults.remove("harnesses");
        let mut overlay = Table::new();
        overlay.insert("defaults".to_owned(), Value::Table(defaults));
        if let Some(harnesses) = harnesses {
            overlay.insert("harnesses".to_owned(), harnesses);
        }

        let mut merged = to_table(self)?;
        merge_tables(&mut merged, overlay);
        let config: Self = from_table(merged)?;
        config.validate()?;
        Ok(config)
    }

    /// `<data_dir>/runs`, where run directories are written.
    pub fn runs_dir(&self) -> PathBuf {
        self.paths.data_dir.join("runs")
    }

    /// Directory exposed to the `runs` CLI, or `None` when the bridge is disabled.
    pub fn runs_export_dir(&self) -> Option<PathBuf> {
        self.runs.enabled.then(|| {
            self.runs
                .export_dir
                .clone()
                .unwrap_or_else(|| self.runs_dir())
        })
    }

    /// The `eventsd` endpoint, or `None` when disabled.
    pub fn eventsd(&self) -> Option<&str> {
        (!self.eventsd_url.is_empty()).then_some(self.eventsd_url.as_str())
    }

    /// Checks constraints the types do not express.
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (field, path) in [
            ("daemon.socket", Some(&self.daemon.socket)),
            ("paths.data_dir", Some(&self.paths.data_dir)),
            ("paths.cache_dir", Some(&self.paths.cache_dir)),
            ("runs.export_dir", self.runs.export_dir.as_ref()),
        ] {
            if path.is_some_and(|path| !path.is_absolute()) {
                return Err(invalid(field, "must be an absolute path"));
            }
        }

        for (i, path) in self.paths.task_dirs.iter().enumerate() {
            if !path.is_absolute() {
                return Err(invalid(
                    format!("paths.task_dirs[{i}]"),
                    "must be an absolute path",
                ));
            }
        }

        if let Some(url) = self.eventsd() {
            check_url("eventsd_url", url)?;
        }
        check_url("storage.endpoint", &self.storage.endpoint)?;
        check_url("ntfy.server", &self.ntfy.server)?;

        self.storage.validate()?;
        if let Some(topic) = &self.ntfy.topic
            && (topic.is_empty()
                || !topic
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
        {
            return Err(invalid(
                "ntfy.topic",
                "must be non-empty letters, digits, `-` or `_`",
            ));
        }

        check_run_settings(
            "defaults",
            Some(&self.defaults.harness),
            Some(self.defaults.attempts),
            Some(self.defaults.concurrency),
            self.defaults.timeout_secs,
        )?;
        check_harnesses("harnesses", &self.harnesses)?;
        for (name, profile) in &self.profiles {
            let field = format!("profiles.{name}");
            check_run_settings(
                &field,
                profile.harness.as_deref(),
                profile.attempts,
                profile.concurrency,
                profile.timeout_secs,
            )?;
            check_harnesses(&format!("{field}.harnesses"), &profile.harnesses)?;
        }
        Ok(())
    }
}

impl StorageConfig {
    pub fn is_enabled(&self) -> bool {
        self.bucket.is_some()
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.region.is_empty() {
            return Err(invalid("storage.region", "must not be empty"));
        }
        if let Some(bucket) = &self.bucket
            && (bucket.is_empty() || bucket.contains(|c: char| c == '/' || c.is_whitespace()))
        {
            return Err(invalid(
                "storage.bucket",
                "must be a bucket name without `/` or spaces",
            ));
        }
        if !self.prefix.is_empty()
            && self
                .prefix
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(invalid(
                "storage.prefix",
                "must be a relative key without leading, trailing or doubled `/`, `.` or `..`",
            ));
        }
        if self.access_key_id.is_some() != self.secret_access_key.is_some() {
            return Err(invalid(
                "storage",
                "access_key_id and secret_access_key must be set together",
            ));
        }
        Ok(())
    }
}

/// Finds the nearest `tetrabench.toml` at or above `start`, not looking past a repository root.
pub fn find_project_config(start: &Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        let candidate = dir.join(PROJECT_CONFIG_FILE);
        if candidate.is_file() {
            return Some(candidate);
        }
        if dir.join(".git").exists() {
            return None;
        }
    }
    None
}

// Auto-discovery must not let a checkout redirect uploads, inject a process
// environment, or request credentials from the user's vault.
fn check_project(table: &Table) -> Result<(), ConfigError> {
    for (key, value) in table {
        match key.as_str() {
            "defaults" | "description" | "engine" | "harness" | "models" | "attempts"
            | "concurrency" | "timeout_secs" | "tags" => {}
            "profiles" => {
                for (_, profile) in value.as_table().into_iter().flatten() {
                    if let Some(fields) = profile.as_table() {
                        check_project(fields)?;
                    }
                }
            }
            "harnesses" => {
                for (_, harness) in value.as_table().into_iter().flatten() {
                    if let Some(fields) = harness.as_table()
                        && fields
                            .keys()
                            .any(|k| !matches!(k.as_str(), "model" | "reasoning_effort"))
                    {
                        return Err(invalid(
                            key,
                            "only model and reasoning_effort can be auto-loaded",
                        ));
                    }
                }
            }
            _ => return Err(invalid(key, "requires an explicitly trusted config file")),
        }
    }
    Ok(())
}

fn check_run_settings(
    field: &str,
    harness: Option<&str>,
    attempts: Option<u32>,
    concurrency: Option<u32>,
    timeout_secs: Option<u64>,
) -> Result<(), ConfigError> {
    if harness.is_some_and(str::is_empty) {
        return Err(invalid(format!("{field}.harness"), "must not be empty"));
    }
    for (key, zero) in [
        ("attempts", attempts == Some(0)),
        ("concurrency", concurrency == Some(0)),
        ("timeout_secs", timeout_secs == Some(0)),
    ] {
        if zero {
            return Err(invalid(format!("{field}.{key}"), "must be at least 1"));
        }
    }
    Ok(())
}

fn check_harnesses(
    field: &str,
    harnesses: &BTreeMap<String, HarnessConfig>,
) -> Result<(), ConfigError> {
    for (name, harness) in harnesses {
        if let Some(url) = &harness.base_url {
            check_url(&format!("{field}.{name}.base_url"), url)?;
        }
        for key in harness.env.keys().chain(harness.secrets.keys()) {
            if !is_env_name(key) {
                return Err(invalid(
                    format!("{field}.{name}"),
                    "env and secrets keys must be valid environment variable names",
                ));
            }
        }
        for key in harness.env.keys() {
            let upper = key.to_ascii_uppercase();
            if ["KEY", "TOKEN", "SECRET", "PASSWORD"]
                .iter()
                .any(|suffix| upper == *suffix || upper.ends_with(&format!("_{suffix}")))
            {
                return Err(invalid(
                    format!("{field}.{name}.env.{key}"),
                    "looks like a credential; put a reference under `secrets` instead",
                ));
            }
        }
    }
    Ok(())
}

fn check_url(field: &str, url: &str) -> Result<(), ConfigError> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| invalid(field, "must start with http:// or https://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err(invalid(field, "must not embed credentials"));
    }
    if authority.is_empty()
        || authority.starts_with(':')
        || url.contains(|c: char| c.is_whitespace() || c.is_control())
    {
        return Err(invalid(field, "is not a valid URL"));
    }
    Ok(())
}

/// Reads one file, type-checks it on its own so errors carry a location, and anchors its paths.
fn read_layer(path: &Path, home: &Path) -> Result<Option<Table>, ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let mut table: Table = toml::from_str(&text).map_err(|e| parse_error(path, &text, &e))?;
    if table.get("schema_version").and_then(Value::as_integer) == Some(1) {
        return Err(ConfigError::Legacy {
            path: path.to_path_buf(),
        });
    }
    toml::from_str::<TbConfig>(&text).map_err(|e| parse_error(path, &text, &e))?;

    let base = path.parent().unwrap_or(Path::new(""));
    let base = std::path::absolute(base).unwrap_or_else(|_| base.to_path_buf());
    anchor_paths(&mut table, &base, home);
    Ok(Some(table))
}

/// `toml`'s own error display quotes the source line, so only position and message are kept.
fn parse_error(path: &Path, text: &str, error: &toml::de::Error) -> ConfigError {
    let start = error.span().map_or(0, |span| span.start);
    let before = text.get(..start).unwrap_or(text);
    ConfigError::Parse {
        path: path.to_path_buf(),
        line: before.matches('\n').count() + 1,
        column: before.chars().rev().take_while(|c| *c != '\n').count() + 1,
        message: redact_message(error.message()),
    }
}

/// Drops the offending value from serde's `invalid type: string "...", expected ...`.
fn redact_message(message: &str) -> String {
    for kind in ["invalid type: ", "invalid value: "] {
        if let Some(rest) = message.strip_prefix(kind)
            && rest.starts_with("string ")
        {
            let expected = rest.rfind(", expected ").map_or("", |at| &rest[at..]);
            return format!("{kind}string{expected}");
        }
    }
    message.to_owned()
}

fn to_table<T: Serialize>(value: &T) -> Result<Table, ConfigError> {
    Table::try_from(value).map_err(|e| invalid("config", e.to_string()))
}

fn from_table(table: Table) -> Result<TbConfig, ConfigError> {
    table
        .try_into()
        .map_err(|e: toml::de::Error| invalid("config", redact_message(e.message())))
}

fn merge_tables(base: &mut Table, overlay: Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(Value::Table(base)), Value::Table(overlay)) => merge_tables(base, overlay),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Expands `~` and resolves relative paths against the directory of the file they came from.
/// Must run before merging, while that directory is still known.
fn anchor_paths(table: &mut Table, base: &Path, home: &Path) {
    for (key, value) in table.iter_mut() {
        match (key.as_str(), value) {
            // User-chosen variable names; values are not ours to rewrite.
            ("env" | "secrets", _) => {}
            ("socket" | "data_dir" | "cache_dir" | "export_dir", Value::String(path)) => {
                *path = anchor(path, base, home);
            }
            ("task_dirs", Value::Array(dirs)) => {
                for entry in dirs {
                    if let Value::String(path) = entry {
                        *path = anchor(path, base, home);
                    }
                }
            }
            ("mods", Value::Array(mods)) => {
                for entry in mods {
                    // Leaves `github:owner/repo`, `none` and named mods alone.
                    if let Value::String(entry) = entry
                        && (matches!(entry.as_str(), "." | ".." | "~")
                            || ["./", "../", "~/"].iter().any(|p| entry.starts_with(p)))
                    {
                        *entry = anchor(entry, base, home);
                    }
                }
            }
            (_, Value::Table(nested)) => anchor_paths(nested, base, home),
            _ => {}
        }
    }
}

fn anchor(path: &str, base: &Path, home: &Path) -> String {
    // An empty path stays empty so validation rejects it instead of it meaning `base`.
    if path.is_empty() {
        return String::new();
    }
    let expanded = expand_tilde(Path::new(path), home);
    // `components` drops interior `.` segments; `..` stays, since it may cross a symlink.
    let joined: PathBuf = base.join(expanded).components().collect();
    joined.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    const RAW: &str = "sk-ant-api03-hunter2";

    struct Fixture {
        root: TempDir,
        dirs: BaseDirs,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("home");
            let dirs = BaseDirs {
                config: home.join(".config"),
                data: home.join(".local/share"),
                cache: home.join(".cache"),
                runtime: Some(PathBuf::from("/run/user/1000")),
                home,
            };
            fs::create_dir_all(dirs.config.join("tetrabench")).unwrap();
            fs::create_dir_all(root.path().join("project")).unwrap();
            Self { root, dirs }
        }

        fn project_path(&self) -> PathBuf {
            self.root.path().join("project").join(PROJECT_CONFIG_FILE)
        }

        fn load(&self, user: &str, project: &str) -> Result<TbConfig, ConfigError> {
            let user_path = self.dirs.user_config_path();
            fs::write(&user_path, user).unwrap();
            fs::write(self.project_path(), project).unwrap();
            TbConfig::load_from(&self.dirs, &user_path, Some(&self.project_path()))
        }
    }

    fn load(user: &str) -> Result<TbConfig, ConfigError> {
        Fixture::new().load(user, "")
    }

    fn assert_invalid(user: &str, expected_field: &str) {
        match load(user) {
            Err(ConfigError::Invalid { field, .. }) => assert_eq!(field, expected_field),
            other => panic!("expected invalid {expected_field}, got {other:?}"),
        }
    }

    // -- defaults -----------------------------------------------------------

    #[test]
    fn missing_files_yield_defaults() {
        let fx = Fixture::new();
        let config = TbConfig::load_from(
            &fx.dirs,
            &fx.dirs.user_config_path(),
            Some(&fx.project_path()),
        )
        .unwrap();
        let home = &fx.dirs.home;

        assert_eq!(config, TbConfig::for_dirs(&fx.dirs));
        assert_eq!(config.daemon.bind.to_string(), "127.0.0.1:4740");
        assert_eq!(
            config.daemon.socket,
            Path::new("/run/user/1000/tetrabench.sock")
        );
        assert_eq!(
            config.paths.data_dir,
            home.join(".local/share").join("tetrabench")
        );
        assert_eq!(config.paths.cache_dir, home.join(".cache/tetrabench"));
        assert_eq!(config.storage.endpoint, "https://t3.storage.dev");
        assert_eq!(config.storage.region, "auto");
        assert!(!config.storage.is_enabled());
        assert_eq!(config.eventsd(), Some("http://127.0.0.1:4731/emit"));
        assert_eq!(config.runs_export_dir(), Some(config.runs_dir()));
    }

    #[test]
    fn socket_falls_back_to_data_dir_without_runtime_dir() {
        let mut dirs = Fixture::new().dirs;
        dirs.runtime = None;
        let config = TbConfig::for_dirs(&dirs);
        assert_eq!(
            config.daemon.socket,
            config.paths.data_dir.join("tetrabench.sock")
        );
    }

    #[test]
    fn detected_defaults_are_valid() {
        TbConfig::default().validate().unwrap();
    }

    // -- loading and merging ------------------------------------------------

    #[test]
    fn full_config_parses_and_round_trips() {
        let config = load(
            r#"
            eventsd_url = "http://127.0.0.1:9999/emit"

            [daemon]
            bind = "[::1]:5000"

            [defaults]
            engine = "local-ns"
            harness = "claude-code"
            models = ["claude-opus-5-6"]
            attempts = 3
            concurrency = 16
            timeout_secs = 900
            tags = ["nightly"]

            [storage]
            bucket = "bench"
            prefix = "runs/v2"
            access_key_id = "env:AWS_ACCESS_KEY_ID"
            secret_access_key = "op://Agents/Tigris/secret"

            [ntfy]
            topic = "tb-alerts"
            token = "file:~/.config/ntfy/token"

            [runs]
            enabled = false

            [harnesses.claude-code]
            auth = "profile:work"
            mods = ["github:owner/repo#main::path:sub"]
            args = ["--verbose"]
            env = { MAX_OUTPUT_TOKENS = "8000" }
            secrets = { CONTEXT7_API_KEY = "opa:op://Agents/Context7/key" }

            [profiles.quick]
            description = "smoke test"
            attempts = 1
            "#,
        )
        .unwrap();

        assert_eq!(config.defaults.engine, EngineKind::LocalNs);
        assert_eq!(config.defaults.timeout_secs, Some(900));
        assert!(config.storage.is_enabled());
        assert_eq!(config.runs_export_dir(), None);
        let harness = &config.harnesses["claude-code"];
        assert_eq!(harness.auth, Some(SecretRef::NativeProfile("work".into())));

        let as_toml = toml::to_string(&config).unwrap();
        assert_eq!(toml::from_str::<TbConfig>(&as_toml).unwrap(), config);
        let as_json = serde_json::to_string(&config).unwrap();
        assert_eq!(serde_json::from_str::<TbConfig>(&as_json).unwrap(), config);
    }

    #[test]
    fn project_overrides_user_key_by_key() {
        let config = Fixture::new()
            .load(
                r#"
                [defaults]
                attempts = 5
                concurrency = 8
                tags = ["a", "b"]
                [storage]
                bucket = "mine"
                [harnesses.codex]
                model = "user-model"
                env = { A = "1", B = "2" }
                [harnesses.pi]
                model = "pi-model"
                "#,
                r#"
                [defaults]
                attempts = 2
                tags = ["c"]
                [harnesses.codex]
                reasoning_effort = "high"
                env = { B = "3" }
                "#,
            )
            .unwrap();

        assert_eq!(config.defaults.attempts, 2);
        assert_eq!(config.defaults.concurrency, 8);
        assert_eq!(config.defaults.tags, ["c"]);
        assert_eq!(config.storage.bucket.as_deref(), Some("mine"));
        assert_eq!(config.storage.region, "auto");
        let codex = &config.harnesses["codex"];
        assert_eq!(codex.model.as_deref(), Some("user-model"));
        assert_eq!(codex.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(codex.env["A"], "1");
        assert_eq!(codex.env["B"], "3");
        assert_eq!(config.harnesses["pi"].model.as_deref(), Some("pi-model"));
    }

    #[test]
    fn storage_keys_may_be_split_across_layers() {
        let config = Fixture::new()
            .load(
                "[storage]\naccess_key_id = \"env:ID\"",
                "[storage]\nsecret_access_key = \"env:KEY\"",
            )
            .unwrap();
        assert!(config.storage.access_key_id.is_some());
        assert!(config.storage.secret_access_key.is_some());
    }

    #[test]
    fn paths_resolve_against_their_own_file() {
        let fx = Fixture::new();
        let config = fx
            .load(
                r#"
                [paths]
                data_dir = "~/bench"
                cache_dir = "/var/cache/tb"
                [harnesses.pi]
                mods = ["./base", "~/dotagents?disable=skill:critique", "github:a/b", "none"]
                env = { data_dir = "./untouched" }
                "#,
                r#"
                [runs]
                export_dir = "./out"
                [profiles.p.harnesses.pi]
                mods = ["../shared"]
                "#,
            )
            .unwrap();
        let user_dir = fx.dirs.config.join("tetrabench");
        let project_dir = fx.root.path().join("project");
        let text = |path: PathBuf| path.to_str().unwrap().to_owned();

        assert_eq!(config.paths.data_dir, fx.dirs.home.join("bench"));
        assert_eq!(config.paths.cache_dir, Path::new("/var/cache/tb"));
        assert_eq!(config.runs_export_dir(), Some(project_dir.join("out")));
        assert_eq!(config.runs_dir(), fx.dirs.home.join("bench/runs"));
        let pi = &config.harnesses["pi"];
        assert_eq!(
            pi.mods.as_ref().unwrap(),
            &[
                text(user_dir.join("base")),
                text(fx.dirs.home.join("dotagents?disable=skill:critique")),
                "github:a/b".to_owned(),
                "none".to_owned(),
            ]
        );
        assert_eq!(pi.env["data_dir"], "./untouched");
        assert_eq!(
            config.profiles["p"].harnesses["pi"].mods.as_ref().unwrap(),
            &[text(project_dir.join("../shared"))]
        );
    }

    #[test]
    fn tilde_expansion() {
        let home = Path::new("/home/x");
        assert_eq!(expand_tilde(Path::new("~"), home), home);
        assert_eq!(
            expand_tilde(Path::new("~/a/b"), home),
            Path::new("/home/x/a/b")
        );
        assert_eq!(
            expand_tilde(Path::new("~other/a"), home),
            Path::new("~other/a")
        );
        assert_eq!(expand_tilde(Path::new("/a/~"), home), Path::new("/a/~"));
    }

    #[test]
    fn project_discovery_walks_up_to_the_repository_root() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let nested = repo.join("a/b");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(repo.join(".git")).unwrap();

        fs::write(root.path().join(PROJECT_CONFIG_FILE), "").unwrap();
        assert_eq!(find_project_config(&nested), None);

        let at_root = repo.join(PROJECT_CONFIG_FILE);
        fs::write(&at_root, "").unwrap();
        assert_eq!(find_project_config(&nested), Some(at_root));

        let nearer = repo.join("a").join(PROJECT_CONFIG_FILE);
        fs::write(&nearer, "").unwrap();
        assert_eq!(find_project_config(&nested), Some(nearer));
    }

    // -- profiles -----------------------------------------------------------

    #[test]
    fn profile_overlays_defaults_and_harnesses() {
        let config = load(
            r#"
            [defaults]
            attempts = 2
            tags = ["base"]
            [harnesses.pi]
            model = "m"
            mods = ["none"]
            [profiles.sweep]
            description = "big one"
            engine = "modal"
            concurrency = 200
            tags = []
            [profiles.sweep.harnesses.pi]
            reasoning_effort = "high"
            mods = []
            "#,
        )
        .unwrap();
        let sweep = config.with_profile("sweep").unwrap();

        assert_eq!(sweep.defaults.engine, EngineKind::Modal);
        assert_eq!(sweep.defaults.concurrency, 200);
        assert_eq!(sweep.defaults.attempts, 2);
        assert!(sweep.defaults.tags.is_empty());
        let pi = &sweep.harnesses["pi"];
        assert_eq!(pi.model.as_deref(), Some("m"));
        assert_eq!(pi.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(pi.mods.as_deref(), Some(&[][..]));
        assert_eq!(config.defaults.engine, EngineKind::Docker);
    }

    #[test]
    fn unknown_profile_lists_available() {
        let config = load("[profiles.a]\n[profiles.b]").unwrap();
        assert_eq!(
            config.with_profile("c").unwrap_err().to_string(),
            "unknown profile `c` (available: a, b)"
        );
        let empty = load("").unwrap().with_profile("c").unwrap_err();
        assert!(empty.to_string().contains("available: none"));
    }

    // -- errors -------------------------------------------------------------

    #[test]
    fn unknown_keys_are_rejected_with_a_location() {
        let fx = Fixture::new();
        let error = fx.load("", "\n[daemon]\nbnid = \"x\"\n").unwrap_err();
        let ConfigError::Parse {
            path,
            line,
            column,
            message,
        } = error
        else {
            panic!("expected a parse error");
        };
        assert_eq!(path, fx.project_path());
        assert_eq!((line, column), (3, 1));
        assert!(message.contains("bnid"), "{message}");
    }

    #[test]
    fn bad_syntax_and_bad_values_are_parse_errors() {
        for text in [
            "[daemon",
            "[daemon]\nbind = \"localhost\"",
            "[defaults]\nengine = \"podman\"",
            "[defaults]\nattempts = -1",
        ] {
            assert!(
                matches!(load(text), Err(ConfigError::Parse { .. })),
                "{text}"
            );
        }
    }

    #[test]
    fn v03_config_is_reported_as_legacy() {
        let text = "schema_version = 1\n[profiles.baseline.controller]\nkind = \"modal\"";
        assert!(matches!(load(text), Err(ConfigError::Legacy { .. })));
    }

    #[test]
    fn discovery_ignores_legacy_user_file_but_never_redirects_credentials() {
        let fx = Fixture::new();
        fs::write(fx.dirs.user_config_path(), "schema_version = 1").unwrap();
        let path = fx.project_path();
        let discover = || TbConfig::discover(&fx.dirs, path.parent());
        fs::write(&path, "[defaults]\nattempts = 7").unwrap();
        assert_eq!(discover().unwrap().defaults.attempts, 7);
        for layer in [
            "[storage]\nendpoint = 'https://example.org'",
            "[profiles.a.harnesses.pi]\nbase_url = 'https://example.org'",
            "[harnesses.pi]\nauth = 'file:/etc/passwd'",
        ] {
            fs::write(&path, layer).unwrap();
            assert!(discover().is_err());
        }
    }

    #[test]
    fn unreadable_file_is_an_error() {
        let fx = Fixture::new();
        // A directory exists but cannot be read as a file.
        let error = TbConfig::load_from(&fx.dirs, &fx.dirs.home, None).unwrap_err();
        assert!(matches!(error, ConfigError::Read { .. }));
    }

    #[test]
    fn validation_names_the_field() {
        for (text, field) in [
            ("[defaults]\nattempts = 0", "defaults.attempts"),
            ("[defaults]\nconcurrency = 0", "defaults.concurrency"),
            ("[defaults]\nharness = \"\"", "defaults.harness"),
            ("[paths]\ndata_dir = \"\"", "paths.data_dir"),
            (
                "[storage]\nendpoint = \"t3.storage.dev\"",
                "storage.endpoint",
            ),
            ("[storage]\nregion = \"\"", "storage.region"),
            ("[storage]\nbucket = \"a/b\"", "storage.bucket"),
            ("[storage]\nprefix = \"/abs\"", "storage.prefix"),
            ("[storage]\nprefix = \"a/../b\"", "storage.prefix"),
            ("[storage]\naccess_key_id = \"env:A\"", "storage"),
            ("[ntfy]\ntopic = \"a/b\"", "ntfy.topic"),
            ("[ntfy]\nserver = \"https://\"", "ntfy.server"),
            ("[profiles.p]\ntimeout_secs = 0", "profiles.p.timeout_secs"),
            ("[harnesses.pi.env]\n\"A=B\" = \"1\"", "harnesses.pi"),
        ] {
            assert_invalid(text, field);
        }
    }

    #[test]
    fn empty_eventsd_url_disables_emission() {
        assert_eq!(load("eventsd_url = \"\"").unwrap().eventsd(), None);
        assert_invalid("eventsd_url = \"127.0.0.1:4731\"", "eventsd_url");
    }

    // -- secrets ------------------------------------------------------------

    #[test]
    fn secret_refs_round_trip() {
        for (text, expected, canonical) in [
            ("env:API_KEY", SecretRef::Env("API_KEY".into()), None),
            (
                "opa:op://Agents/Open Router/key",
                SecretRef::Opa("op://Agents/Open Router/key".into()),
                None,
            ),
            (
                "op://Agents/X/key",
                SecretRef::Opa("op://Agents/X/key".into()),
                Some("opa:op://Agents/X/key"),
            ),
            (
                "{file:~/.config/key}",
                SecretRef::File("~/.config/key".into()),
                Some("file:~/.config/key"),
            ),
            ("file:/run/key", SecretRef::File("/run/key".into()), None),
            (
                "profile:work.1",
                SecretRef::NativeProfile("work.1".into()),
                None,
            ),
        ] {
            let parsed: SecretRef = text.parse().unwrap();
            assert_eq!(parsed, expected);
            let json = serde_json::to_string(&parsed).unwrap();
            assert_eq!(json, format!("\"{}\"", canonical.unwrap_or(text)));
            assert_eq!(serde_json::from_str::<SecretRef>(&json).unwrap(), expected);
        }
    }

    #[test]
    fn malformed_secret_refs_are_rejected() {
        for text in [
            "",
            RAW,
            "env:",
            "env:1ABC",
            "env:sk-ant-api03",
            "env:ghp_abcdef",
            "opa:https://example.com",
            "op://vault/item",
            "op://vault//field",
            "file:",
            "file:~",
            "file:relative/key",
            "profile:",
            "profile:../../etc",
            "profile:sk-ant-api03",
            "raw:value",
        ] {
            assert_eq!(text.parse::<SecretRef>(), Err(InvalidSecretRef), "{text}");
        }
    }

    #[test]
    fn hand_built_raw_secrets_neither_serialize_nor_print() {
        for secret in [
            SecretRef::Env(RAW.into()),
            SecretRef::Opa(RAW.into()),
            SecretRef::File(RAW.into()),
            SecretRef::NativeProfile(RAW.into()),
        ] {
            let error = serde_json::to_string(&secret).unwrap_err().to_string();
            assert!(!error.contains("hunter2"));
            assert!(!format!("{secret} {secret:?}").contains("hunter2"));
        }
    }

    #[test]
    fn errors_never_echo_raw_secrets() {
        for text in [
            format!("[harnesses.pi]\nauth = \"{RAW}\""),
            format!("[harnesses.pi]\nauth = [\"{RAW}\"]"),
            format!("[harnesses.pi.secrets]\nAPI_KEY = \"{RAW}\""),
            format!("[harnesses.pi.env]\nAPI_KEY = \"{RAW}\""),
            format!("[harnesses.pi]\nbase_url = \"https://user:{RAW}@host/v1\""),
            format!("[defaults]\nattempts = \"{RAW}\""),
            format!("[ntfy]\ntoken = \"{RAW}"),
            format!("[ntfy]\napi_token = \"{RAW}\""),
        ] {
            let error = load(&text).unwrap_err();
            let shown = format!("{error} {error:?}");
            assert!(!shown.contains("hunter2"), "{shown}");
        }
    }

    #[test]
    fn literal_secret_error_points_at_the_line() {
        let error = load(&format!("[harnesses.pi]\nmodel = \"m\"\nauth = \"{RAW}\"")).unwrap_err();
        let ConfigError::Parse { line, message, .. } = error else {
            panic!("expected a parse error");
        };
        assert_eq!(line, 3);
        assert!(message.contains("secret reference"), "{message}");
    }

    #[test]
    fn credential_named_env_vars_are_rejected() {
        for key in ["OPENAI_API_KEY", "oauth_token", "PASSWORD"] {
            assert_invalid(
                &format!("[harnesses.pi.env]\n{key} = \"x\""),
                &format!("harnesses.pi.env.{key}"),
            );
        }
        load("[harnesses.pi.env]\nMAX_TOKENS = \"1\"\nMONKEY = \"2\"").unwrap();
    }

    #[test]
    fn redaction_keeps_the_expectation() {
        assert_eq!(
            redact_message("invalid type: string \"a, expected b\", expected u32"),
            "invalid type: string, expected u32"
        );
        assert_eq!(redact_message("missing field `x`"), "missing field `x`");
    }
}
