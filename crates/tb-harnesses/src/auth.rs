//! Runtime credential resolution.
//!
//! [`AuthResolver`] turns a [`SecretRef`] into a [`SecretString`]. Values stay in memory: they
//! print and serialize as `[REDACTED]`, and errors name the reference, never the contents.
//!
//! Resolution blocks (an uncached `opa` read takes up to [`OPA_TIMEOUT`]), so async callers should
//! go through `tokio::task::spawn_blocking`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Serialize, Serializer};
use tb_core::SecretRef;
use tb_core::config::{BaseDirs, expand_tilde};

pub const OPA_TIMEOUT: Duration = Duration::from_secs(20);

/// OpenRouter alias for the newest DeepSeek Flash. The `~` is part of the model ID.
pub const DEFAULT_OPENROUTER_MODEL: &str = "~deepseek/deepseek-flash-latest";

const REDACTED: &str = "[REDACTED]";
const MAX_SECRET_BYTES: u64 = 256 * 1024;
/// Credential files recognized inside a native profile directory.
const PROFILE_FILES: [&str; 2] = ["token", "auth.json"];

// ---------------------------------------------------------------------------
// SecretString
// ---------------------------------------------------------------------------

/// A credential value. Only [`expose`](Self::expose) reveals it.
#[derive(Clone)]
pub struct SecretString(Arc<str>);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED)
    }
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    OpenRouter,
    Anthropic,
    OpenAi,
    LiteLlm,
    /// The local `llama.cpp` router.
    Llama,
}

impl Provider {
    /// Accepts the provider half of [`split_model`].
    pub fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "openrouter" => Self::OpenRouter,
            "anthropic" => Self::Anthropic,
            "openai" => Self::OpenAi,
            "litellm" => Self::LiteLlm,
            "llama" => Self::Llama,
            _ => return None,
        })
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::OpenRouter => "openrouter",
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::LiteLlm => "litellm",
            Self::Llama => "llama",
        }
    }

    /// Variable the key is read from, and that harnesses expect it in.
    pub const fn key_env(self) -> Option<&'static str> {
        match self {
            Self::OpenRouter => Some("OPENROUTER_API_KEY"),
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::OpenAi => Some("OPENAI_API_KEY"),
            Self::LiteLlm => Some("LITELLM_API_KEY"),
            Self::Llama => None,
        }
    }

    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::OpenAi => "https://api.openai.com/v1",
            Self::LiteLlm => "http://127.0.0.1:4000/v1",
            Self::Llama => "http://127.0.0.1:9931/v1",
        }
    }

    /// 1Password item used when [`key_env`](Self::key_env) is unset.
    const fn opa_fallback(self) -> Option<&'static str> {
        match self {
            Self::OpenRouter => Some("op://Agents/OpenRouter API Key - experiments/credential"),
            Self::Anthropic => Some("op://Agents/Anthropic API Key/credential"),
            Self::OpenAi => Some("op://Agents/OpenAI API Key/credential"),
            Self::LiteLlm | Self::Llama => None,
        }
    }
}

/// Splits a model string into `(provider, native model)`.
///
/// - `openrouter/~deepseek/x` and bare `~deepseek/x` both give `("openrouter", "~deepseek/x")`.
/// - `local/x`, `llama.cpp/x` and `llama/x` give `("llama", "x")`.
/// - Any other `provider/x` splits at the first slash, whether or not the provider is known here.
/// - Bare `claude-*` is Anthropic; bare `gpt-*`, `codex-*` and `o<digit>*` are OpenAI.
/// - Any other bare name gives an empty provider.
pub fn split_model(model: &str) -> (&str, &str) {
    let model = model.trim();
    if model.starts_with('~') {
        return ("openrouter", model);
    }
    if let Some((provider, native)) = model.split_once('/') {
        return match provider {
            "local" | "llama.cpp" => ("llama", native),
            _ => (provider, native),
        };
    }
    let is_o_series = model
        .strip_prefix('o')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    if model.starts_with("claude-") {
        ("anthropic", model)
    } else if model.starts_with("gpt-") || model.starts_with("codex-") || is_o_series {
        ("openai", model)
    } else {
        ("", model)
    }
}

/// Everything an adapter needs to reach a model. Safe to log.
#[derive(Clone)]
pub struct ProviderAuth {
    pub provider: Provider,
    /// Model ID as the provider's API expects it.
    pub model: String,
    pub base_url: String,
    /// `None` for keyless endpoints: local llama, or a LiteLLM proxy without a key set.
    pub api_key: Option<SecretString>,
}

impl fmt::Debug for ProviderAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderAuth")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("api_key", &self.api_key)
            .finish_non_exhaustive()
    }
}

// Base URLs become public CLI arguments/config. Environment overrides don't
// pass through the config file validator.
pub(crate) fn validate_endpoint(url: &str) -> Result<()> {
    let authority = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default();
    ensure!(
        !authority.is_empty()
            && !authority.contains('@')
            && !url.contains(['?', '#', '\\'])
            && !url.contains(|c: char| c.is_whitespace() || c.is_control()),
        "provider base URL must be HTTP(S) without credentials, query or fragment"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// AuthResolver
// ---------------------------------------------------------------------------

/// Result of the last read of one `opa` reference.
#[derive(Debug, Default)]
enum Slot {
    #[default]
    Empty,
    Ready(SecretString),
    Failed {
        at: Instant,
        message: String,
    },
}

/// One lock per reference, so concurrent trials share a single `opa` process.
type OpaCache = Arc<Mutex<HashMap<String, Arc<Mutex<Slot>>>>>;

/// Resolves [`SecretRef`]s. Clones and defaults share one process-wide `opa` cache.
#[derive(Debug, Clone)]
pub struct AuthResolver {
    home: PathBuf,
    profiles: PathBuf,
    opa: Vec<OsString>,
    opa_timeout: Duration,
    cache: OpaCache,
    env: fn(&str) -> Option<OsString>,
}

impl Default for AuthResolver {
    fn default() -> Self {
        static CACHE: OnceLock<OpaCache> = OnceLock::new();
        let dirs = BaseDirs::detect();
        // Services often run without ~/.local/bin on PATH, and Open Policy Agent is also `opa`.
        let local = dirs.home.join(".local/bin/opa");
        let opa = if local.is_file() {
            local.into_os_string()
        } else {
            "opa".into()
        };
        Self {
            profiles: dirs.data.join("tetrabench/auth"),
            home: dirs.home,
            opa: vec![opa],
            opa_timeout: OPA_TIMEOUT,
            cache: CACHE.get_or_init(OpaCache::default).clone(),
            env: |name| std::env::var_os(name),
        }
    }
}

impl AuthResolver {
    /// Resolves a reference to its value, without surrounding whitespace. Never empty.
    pub fn resolve(&self, reference: &SecretRef) -> Result<SecretString> {
        reference.validate()?;
        match reference {
            SecretRef::Env(name) => self
                .env_value(name)?
                .map(SecretString::new)
                .ok_or_else(|| anyhow!("not set or empty")),
            SecretRef::Opa(uri) => self.opa_cached(uri),
            SecretRef::File(path) => read_private(&expand_tilde(path, &self.home)),
            SecretRef::NativeProfile(name) => self.read_profile(name),
        }
        .with_context(|| format!("cannot resolve {reference}"))
    }

    /// Resolves endpoint and key for a model string such as `openrouter/~deepseek/x`.
    ///
    /// `auth` and `base_url` are the harness config overrides. An explicit `auth` is used alone:
    /// if it fails, no other account is tried. Otherwise the provider's variable is read, then
    /// its 1Password item.
    pub fn provider(
        &self,
        model: &str,
        auth: Option<&SecretRef>,
        base_url: Option<&str>,
    ) -> Result<ProviderAuth> {
        let (id, native) = split_model(model);
        let provider = Provider::from_id(id).ok_or_else(|| {
            anyhow!(
                "no provider for model `{model}`; prefix it with openrouter/, anthropic/, openai/, litellm/ or llama/"
            )
        })?;
        ensure!(!native.is_empty(), "model `{model}` has no model name");

        let base_url = match base_url {
            Some(url) => url.to_owned(),
            None if provider == Provider::LiteLlm => self
                .env_value("LITELLM_BASE_URL")?
                .or(self.env_value("LITELLM_API_BASE")?)
                .unwrap_or_else(|| provider.default_base_url().to_owned()),
            None if provider == Provider::Llama => self
                .env_value("LLAMA_BASE_URL")?
                .unwrap_or_else(|| provider.default_base_url().to_owned()),
            None => provider.default_base_url().to_owned(),
        };
        validate_endpoint(&base_url)?;
        let api_key = match auth {
            Some(reference) => Some(self.resolve(reference)?),
            None => self.provider_key(provider)?,
        };
        Ok(ProviderAuth {
            provider,
            model: native.to_owned(),
            base_url,
            api_key,
        })
    }

    /// The provider's key from its variable, then 1Password. `None` if the provider can go without.
    pub fn provider_key(&self, provider: Provider) -> Result<Option<SecretString>> {
        let Some(name) = provider.key_env() else {
            return Ok(None);
        };
        if let Some(value) = self.env_value(name)? {
            return Ok(Some(SecretString::new(value)));
        }
        let Some(uri) = provider.opa_fallback() else {
            return Ok(None);
        };
        self.resolve(&SecretRef::Opa(uri.to_owned()))
            .map(Some)
            .with_context(|| format!("{name} is not set and the 1Password fallback failed"))
    }

    /// Directory of an isolated eval login: `<data>/tetrabench/auth/<name>`, mode 0700.
    ///
    /// It and its credential file may not be symlinks, so an eval cannot be pointed at the user's
    /// interactive login.
    pub fn profile_dir(&self, name: &str) -> Result<PathBuf> {
        SecretRef::NativeProfile(name.to_owned()).validate()?;
        let dir = self.profiles.join(name);
        let meta = fs::symlink_metadata(&dir)
            .with_context(|| format!("cannot open profile directory {}", dir.display()))?;
        ensure!(meta.is_dir(), "{} is not a directory", dir.display());
        ensure_private(&dir, &meta, "700")?;
        Ok(dir)
    }

    /// Drops cached `opa` values, so a rotated key is read again.
    pub fn clear_cache(&self) {
        lock(&self.cache).clear();
    }

    /// A trimmed variable, with empty treated as unset.
    fn env_value(&self, name: &str) -> Result<Option<String>> {
        let Some(value) = (self.env)(name) else {
            return Ok(None);
        };
        let value = value
            .into_string()
            .map_err(|_| anyhow!("{name} is not valid UTF-8"))?;
        let value = value.trim();
        Ok((!value.is_empty()).then(|| value.to_owned()))
    }

    fn read_profile(&self, name: &str) -> Result<SecretString> {
        let dir = self.profile_dir(name)?;
        let mut found = Vec::new();
        for file in PROFILE_FILES {
            let path = dir.join(file);
            match fs::symlink_metadata(&path) {
                Ok(meta) => {
                    ensure!(meta.is_file(), "{} is not a regular file", path.display());
                    found.push(path);
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("cannot stat {}", path.display()));
                }
            }
        }
        match found.as_slice() {
            [path] => read_private(path),
            [] => bail!("{} has no `token` or `auth.json`", dir.display()),
            _ => bail!(
                "{} has both `token` and `auth.json`; keep one",
                dir.display()
            ),
        }
    }

    fn opa_cached(&self, uri: &str) -> Result<SecretString> {
        let asked = Instant::now();
        let slot = lock(&self.cache).entry(uri.to_owned()).or_default().clone();
        let mut slot = lock(&slot);
        match &*slot {
            Slot::Ready(secret) => return Ok(secret.clone()),
            // Failed while we waited: share the result rather than time out one caller at a time.
            Slot::Failed { at, message } if *at >= asked => bail!("{message}"),
            Slot::Failed { .. } | Slot::Empty => {}
        }
        match self.opa_read(uri) {
            Ok(secret) => {
                *slot = Slot::Ready(secret.clone());
                Ok(secret)
            }
            Err(error) => {
                *slot = Slot::Failed {
                    at: Instant::now(),
                    message: format!("{error:#}"),
                };
                Err(error)
            }
        }
    }

    fn opa_read(&self, uri: &str) -> Result<SecretString> {
        let deadline = Instant::now() + self.opa_timeout;
        let (program, args) = self.opa.split_first().context("no opa command")?;
        let child = Command::new(program)
            .args(args)
            .args(["read", "--no-newline", uri])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            // Not forwarded or quoted: we cannot promise it is free of secrets.
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start opa")?;
        let mut child = Reaped(child);
        let stdout = child.0.stdout.take().context("opa has no stdout")?;

        // A thread, so that a descendant holding the pipe open cannot outlast the deadline.
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(read_limited(stdout));
        });
        let timed_out = || anyhow!("opa timed out after {:?}", self.opa_timeout);
        let output = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| timed_out())?;
        let status = loop {
            if let Some(status) = child.0.try_wait().context("cannot wait for opa")? {
                break status;
            }
            if Instant::now() >= deadline {
                return Err(timed_out());
            }
            thread::sleep(Duration::from_millis(2));
        };
        ensure!(
            status.success(),
            "opa failed ({status}); check `opa whoami` and that the item and field exist"
        );
        into_secret(output?)
    }
}

/// Kills and reaps the child on every exit path.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads a file that only its owner can access.
fn read_private(path: &Path) -> Result<SecretString> {
    let shown = path.display();
    // Checked before opening, since opening a FIFO blocks.
    let meta = fs::metadata(path).with_context(|| format!("cannot open {shown}"))?;
    ensure!(meta.is_file(), "{shown} is not a regular file");
    let file = File::open(path).with_context(|| format!("cannot open {shown}"))?;
    // Checked again on the handle, in case the path was swapped.
    let meta = file
        .metadata()
        .with_context(|| format!("cannot stat {shown}"))?;
    ensure!(meta.is_file(), "{shown} is not a regular file");
    ensure_private(path, &meta, "600")?;
    read_limited(file)
        .and_then(into_secret)
        .with_context(|| format!("cannot use {shown}"))
}

fn ensure_private(path: &Path, meta: &fs::Metadata, wanted: &str) -> Result<()> {
    let mode = meta.permissions().mode() & 0o777;
    ensure!(
        mode & 0o077 == 0,
        "{path} has mode {mode:03o}, readable by others; run `chmod {wanted} {path}`",
        path = path.display()
    );
    Ok(())
}

fn read_limited(reader: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_SECRET_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("read failed")?;
    ensure!(
        bytes.len() as u64 <= MAX_SECRET_BYTES,
        "credential is larger than {MAX_SECRET_BYTES} bytes"
    );
    Ok(bytes)
}

fn into_secret(bytes: Vec<u8>) -> Result<SecretString> {
    // The UTF-8 error is dropped because its Debug form contains the bytes.
    let text = String::from_utf8(bytes).map_err(|_| anyhow!("credential is not valid UTF-8"))?;
    let text = text.trim();
    ensure!(!text.is_empty(), "credential is empty");
    Ok(SecretString::new(text.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    const SECRET: &str = "sk-test-hunter2";
    const URI: &str = "op://Agents/Item/credential";

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    /// A resolver rooted in `dir` whose `opa` is the given shell script.
    fn resolver(dir: &TempDir, script: &str) -> AuthResolver {
        let path = dir.path().join("opa.sh");
        fs::write(&path, script).unwrap();
        AuthResolver {
            home: dir.path().to_path_buf(),
            profiles: dir.path().join("profiles"),
            opa: vec!["/bin/sh".into(), path.into()],
            opa_timeout: Duration::from_secs(10),
            cache: OpaCache::default(),
            env: no_env,
        }
    }

    fn write_mode(path: &Path, text: &str, mode: u32) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn make_profile(dir: &TempDir, name: &str) -> PathBuf {
        let path = dir.path().join("profiles").join(name);
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    /// Script that logs each call, so tests can count them.
    fn counting(dir: &TempDir, rest: &str) -> String {
        format!("echo x >> '{}/calls'\n{rest}", dir.path().display())
    }

    fn calls(dir: &TempDir) -> usize {
        fs::read_to_string(dir.path().join("calls"))
            .unwrap()
            .lines()
            .count()
    }

    #[test]
    fn secret_string_is_redacted() {
        let secret = SecretString::new(SECRET.into());
        assert_eq!(secret.expose(), SECRET);
        assert_eq!(secret.clone().expose(), SECRET);
        assert_eq!(format!("{secret} {secret:?}"), "[REDACTED] [REDACTED]");
        assert_eq!(serde_json::to_string(&secret).unwrap(), "\"[REDACTED]\"");
    }

    #[test]
    fn split_model_table() {
        for (input, expected) in [
            (
                "openrouter/~deepseek/deepseek-flash-latest",
                ("openrouter", DEFAULT_OPENROUTER_MODEL),
            ),
            (
                DEFAULT_OPENROUTER_MODEL,
                ("openrouter", DEFAULT_OPENROUTER_MODEL),
            ),
            (
                "openrouter/anthropic/claude-x",
                ("openrouter", "anthropic/claude-x"),
            ),
            (
                "anthropic/claude-opus-5[1m]",
                ("anthropic", "claude-opus-5[1m]"),
            ),
            ("openai/gpt-6", ("openai", "gpt-6")),
            ("openai-codex/gpt-6", ("openai-codex", "gpt-6")),
            ("litellm/team/model", ("litellm", "team/model")),
            ("llama/qwen", ("llama", "qwen")),
            ("local/qwen", ("llama", "qwen")),
            ("llama.cpp/qwen", ("llama", "qwen")),
            ("claude-opus-5", ("anthropic", "claude-opus-5")),
            ("gpt-6", ("openai", "gpt-6")),
            ("o3-mini", ("openai", "o3-mini")),
            ("olmo", ("", "olmo")),
        ] {
            assert_eq!(split_model(input), expected, "{input}");
        }
    }

    #[test]
    fn env_is_trimmed_and_must_be_set() {
        let dir = TempDir::new().unwrap();
        let mut auth = resolver(&dir, "exit 1");
        auth.env = |name| match name {
            "GOOD" => Some(format!(" {SECRET}\n").into()),
            "BLANK" => Some("  ".into()),
            _ => None,
        };
        let get = |name: &str| auth.resolve(&SecretRef::Env(name.into()));
        assert_eq!(get("GOOD").unwrap().expose(), SECRET);
        for name in ["BLANK", "MISSING"] {
            let error = format!("{:#}", get(name).unwrap_err());
            assert!(error.contains(&format!("env:{name}")), "{error}");
        }
    }

    #[test]
    fn invalid_reference_does_not_echo() {
        let dir = TempDir::new().unwrap();
        let auth = resolver(&dir, "exit 1");
        for reference in [
            SecretRef::Env(SECRET.into()),
            SecretRef::Opa(SECRET.into()),
            SecretRef::NativeProfile("../escape".into()),
        ] {
            let error = format!("{:?}", auth.resolve(&reference).unwrap_err());
            assert!(!error.contains(SECRET) && !error.contains("escape"));
        }
        assert!(auth.profile_dir("../escape").is_err());
    }

    #[test]
    fn file_requires_private_mode_and_expands_tilde() {
        let dir = TempDir::new().unwrap();
        let auth = resolver(&dir, "exit 1");
        let path = dir.path().join("key");
        let reference = SecretRef::File("~/key".into());

        write_mode(&path, &format!("{SECRET}\n"), 0o600);
        assert_eq!(auth.resolve(&reference).unwrap().expose(), SECRET);

        for mode in [0o644, 0o640, 0o601] {
            write_mode(&path, SECRET, mode);
            let error = format!("{:#}", auth.resolve(&reference).unwrap_err());
            assert!(error.contains("chmod 600"), "{error}");
            assert!(!error.contains(SECRET));
        }
        write_mode(&path, "\n", 0o600);
        assert!(auth.resolve(&reference).is_err());
        fs::write(&path, [0xff, 0xfe]).unwrap();
        assert!(auth.resolve(&reference).is_err());
        fs::write(&path, vec![b'x'; MAX_SECRET_BYTES as usize + 1]).unwrap();
        assert!(auth.resolve(&reference).is_err());
        assert!(
            auth.resolve(&SecretRef::File(dir.path().to_path_buf()))
                .is_err()
        );
    }

    #[test]
    fn native_profile_is_isolated() {
        let dir = TempDir::new().unwrap();
        let auth = resolver(&dir, "exit 1");
        let get = |name: &str| auth.resolve(&SecretRef::NativeProfile(name.into()));
        assert!(get("missing").is_err());

        let work = make_profile(&dir, "work");
        assert!(get("work").is_err());
        write_mode(&work.join("auth.json"), "{\"a\":1}\n", 0o600);
        assert_eq!(get("work").unwrap().expose(), "{\"a\":1}");
        write_mode(&work.join("token"), SECRET, 0o600);
        assert!(format!("{:#}", get("work").unwrap_err()).contains("keep one"));
        fs::remove_file(work.join("auth.json")).unwrap();
        assert_eq!(get("work").unwrap().expose(), SECRET);

        // Links to a login outside the profile are refused, for the file and the directory.
        let linked = make_profile(&dir, "linked");
        symlink(work.join("token"), linked.join("token")).unwrap();
        assert!(get("linked").is_err());
        symlink(&work, dir.path().join("profiles/alias")).unwrap();
        assert!(get("alias").is_err());

        fs::set_permissions(&work, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(format!("{:#}", get("work").unwrap_err()).contains("chmod 700"));
    }

    #[test]
    fn opa_reads_once_across_clones_and_threads() {
        let dir = TempDir::new().unwrap();
        let script = counting(&dir, "sleep 0.1; printf '%s|%s|%s' \"$1\" \"$2\" \"$3\"");
        let auth = resolver(&dir, &script);
        let reference = SecretRef::Opa(URI.into());
        thread::scope(|scope| {
            for _ in 0..8 {
                let auth = auth.clone();
                let reference = &reference;
                scope.spawn(move || {
                    let secret = auth.resolve(reference).unwrap();
                    assert_eq!(secret.expose(), format!("read|--no-newline|{URI}"));
                });
            }
        });
        assert_eq!(calls(&dir), 1);
        assert!(!format!("{auth:?}").contains("no-newline"));

        auth.clear_cache();
        auth.resolve(&reference).unwrap();
        assert_eq!(calls(&dir), 2);
    }

    #[test]
    fn opa_failure_hides_output_and_is_retried() {
        let dir = TempDir::new().unwrap();
        let script = counting(&dir, &format!("echo {SECRET}; echo {SECRET} >&2; exit 3"));
        let auth = resolver(&dir, &script);
        for _ in 0..2 {
            let error = format!(
                "{:?}",
                auth.resolve(&SecretRef::Opa(URI.into())).unwrap_err()
            );
            assert!(error.contains("opa failed"), "{error}");
            assert!(!error.contains(SECRET));
        }
        assert_eq!(calls(&dir), 2);
    }

    #[test]
    fn opa_timeout_is_bounded() {
        // The second script exits at once but leaves a child holding stdout.
        for script in ["exec sleep 5", "sleep 5 & exit 0"] {
            let dir = TempDir::new().unwrap();
            let mut auth = resolver(&dir, script);
            auth.opa_timeout = Duration::from_millis(100);
            let start = Instant::now();
            let error = auth.resolve(&SecretRef::Opa(URI.into())).unwrap_err();
            assert!(format!("{error:#}").contains("timed out"), "{error:#}");
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }

    #[test]
    fn provider_prefers_env_then_opa() {
        let dir = TempDir::new().unwrap();
        let mut auth = resolver(&dir, "printf '%s' \"$3\"");
        for model in [
            DEFAULT_OPENROUTER_MODEL,
            "openrouter/~deepseek/deepseek-flash-latest",
        ] {
            let resolved = auth.provider(model, None, None).unwrap();
            assert_eq!(resolved.provider, Provider::OpenRouter);
            assert_eq!(resolved.model, DEFAULT_OPENROUTER_MODEL);
            assert_eq!(resolved.base_url, "https://openrouter.ai/api/v1");
            assert_eq!(
                resolved.api_key.unwrap().expose(),
                "op://Agents/OpenRouter API Key - experiments/credential"
            );
        }
        for model in ["anthropic/claude-x", "openai/gpt-x"] {
            let key = auth.provider(model, None, None).unwrap().api_key.unwrap();
            assert!(key.expose().starts_with("op://Agents/"));
        }

        auth.env = |name| (name == "OPENROUTER_API_KEY").then(|| SECRET.into());
        let resolved = auth.provider(DEFAULT_OPENROUTER_MODEL, None, None).unwrap();
        assert!(!format!("{resolved:?}").contains(SECRET));
        assert_eq!(resolved.api_key.unwrap().expose(), SECRET);
    }

    #[test]
    fn explicit_auth_never_falls_back() {
        let dir = TempDir::new().unwrap();
        let mut auth = resolver(&dir, "exit 1");
        auth.env = |name| (name == "OPENROUTER_API_KEY").then(|| SECRET.into());
        let missing = SecretRef::Env("OTHER".into());
        assert!(
            auth.provider(DEFAULT_OPENROUTER_MODEL, Some(&missing), None)
                .is_err()
        );
    }

    #[test]
    fn keyless_and_unknown_providers() {
        let dir = TempDir::new().unwrap();
        let mut auth = resolver(&dir, "exit 1");
        let llama = auth.provider("local/qwen", None, None).unwrap();
        assert_eq!(llama.base_url, "http://127.0.0.1:9931/v1");
        assert!(llama.api_key.is_none());
        assert!(
            auth.provider("litellm/x", None, None)
                .unwrap()
                .api_key
                .is_none()
        );
        for model in ["", "olmo", "mystery/x", "openai/"] {
            assert!(auth.provider(model, None, None).is_err(), "{model}");
        }

        auth.env = |name| match name {
            "LITELLM_BASE_URL" => Some("http://proxy/v1".into()),
            "LITELLM_API_KEY" => Some(SECRET.into()),
            _ => None,
        };
        let lite = auth.provider("litellm/x", None, None).unwrap();
        assert_eq!(lite.base_url, "http://proxy/v1");
        assert_eq!(lite.api_key.unwrap().expose(), SECRET);
        let lite = auth.provider("litellm/x", None, Some("http://other"));
        assert_eq!(lite.unwrap().base_url, "http://other");
    }

    #[test]
    fn provider_endpoint_errors_omit_embedded_credentials() {
        let dir = TempDir::new().unwrap();
        let mut auth = resolver(&dir, "exit 1");
        for endpoint in [
            format!("http://user:{SECRET}@localhost"),
            format!("https://proxy/v1?key={SECRET}"),
            format!("https://proxy/v1#{SECRET}"),
        ] {
            let err = auth
                .provider("litellm/x", None, Some(&endpoint))
                .unwrap_err();
            assert!(!format!("{err:?}").contains(SECRET));
        }
        auth.env = |_| Some(format!("http://user:{SECRET}@localhost").into());
        let err = auth.provider("llama/x", None, None).unwrap_err();
        assert!(!format!("{err:?}").contains(SECRET));
    }

    #[test]
    fn provider_ids_round_trip() {
        for provider in [
            Provider::OpenRouter,
            Provider::Anthropic,
            Provider::OpenAi,
            Provider::LiteLlm,
            Provider::Llama,
        ] {
            assert_eq!(Provider::from_id(provider.id()), Some(provider));
            if let Some(uri) = provider.opa_fallback() {
                SecretRef::Opa(uri.into()).validate().unwrap();
            }
        }
    }

    /// Reads the real vault: `cargo test -p tb-harnesses live_opa -- --ignored`.
    #[test]
    #[ignore = "needs the opa service account and network"]
    fn live_opa_fallbacks_resolve() {
        let auth = AuthResolver {
            env: no_env,
            ..AuthResolver::default()
        };
        for provider in [Provider::OpenRouter, Provider::Anthropic, Provider::OpenAi] {
            let key = auth.provider_key(provider).unwrap().unwrap();
            assert!(key.expose().starts_with("sk-"), "{}", provider.id());
        }
    }
}
