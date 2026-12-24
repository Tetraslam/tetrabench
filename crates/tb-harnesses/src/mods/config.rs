use super::*;

/// Matches snake, kebab, dotted and camel case names, such as `clientSecret`.
pub(super) fn is_credential(key: &str) -> bool {
    let k: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    [
        "token",
        "secret",
        "password",
        "passphrase",
        "apikey",
        "accesskey",
        "privatekey",
        "authorization",
    ]
    .iter()
    .any(|x| k.ends_with(x))
}

/// Finds well-known token formats anywhere in a value, including inside
/// command arguments and URLs, where the field name gives no hint.
pub(super) fn looks_like_token(value: &str) -> bool {
    value
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'))
        .any(|word| {
            [
                "sk-",
                "sk_",
                "ghp_",
                "gho_",
                "github_pat_",
                "xoxb-",
                "xoxp-",
                "tsec_",
                "hf_",
            ]
            .iter()
            .any(|prefix| {
                word.strip_prefix(prefix).is_some_and(|rest| {
                    rest.len() >= 16 && rest.chars().any(|c| c.is_ascii_digit())
                })
            })
        })
}

// Reject common literal credential fields before they can enter either the
// patch history or the public file map. Local source code itself is trusted.
fn check_field(key: &str, value: &Value) -> Result<()> {
    if let Some(s) = value.as_str() {
        let reference = s.trim().strip_prefix("Bearer ").unwrap_or(s.trim());
        ensure!(
            !looks_like_token(s)
                && (!is_credential(key)
                    || s.is_empty()
                    || s == "no-key"
                    || ["{file:", "{opa:", "{env:", "${"].iter().any(|x| reference
                        .strip_prefix(x)
                        .and_then(|tail| tail.strip_suffix('}'))
                        .is_some_and(|body| !body.is_empty() && !body.contains(['{', '}'])))),
            "credentials must use secret references"
        );
    }
    match value {
        Value::Object(fields) => {
            for (k, v) in fields {
                check_field(k, v)?;
            }
        }
        Value::Array(list) => {
            for v in list {
                check_field(key, v)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Reads a regular file. `label` is a fixed name, so errors never repeat input.
pub(super) fn read_text(path: &Path, label: &str) -> Result<String> {
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("cannot read {label}"))?;
    ensure!(meta.is_file(), "expected regular {label}");
    fs::read_to_string(path).with_context(|| format!("cannot read {label}"))
}

/// Parser messages can quote the source line, so only the position is kept.
pub(super) fn parse_toml<T: serde::de::DeserializeOwned>(text: &str, label: &str) -> Result<T> {
    toml::from_str(text).map_err(|e| {
        let before = e.span().and_then(|span| text.get(..span.start));
        match before {
            Some(before) => {
                let line = before.matches('\n').count() + 1;
                anyhow::anyhow!("invalid {label} at line {line}")
            }
            None => anyhow::anyhow!("invalid {label}"),
        }
    })
}

/// Blanks JSONC comments and trailing commas. Newlines stay, so error
/// positions still match the source.
fn strip_jsonc(text: &str) -> String {
    let mut out: Vec<char> = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    // Position in `out` of a comma with only blanks after it.
    let mut comma = None;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                comma = None;
                out.push(c);
                while let Some(c) = chars.next() {
                    out.push(c);
                    match c {
                        '\\' => out.extend(chars.next()),
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '/' if chars.peek() == Some(&'/') => while chars.next_if(|c| *c != '\n').is_some() {},
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                out.push(' ');
                let mut last = ' ';
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '\n' {
                        out.push(c);
                    }
                    if last == '*' && c == '/' {
                        closed = true;
                        break;
                    }
                    last = c;
                }
                if !closed {
                    // Leave something invalid for the JSON parser to reject.
                    out.push('/');
                }
            }
            _ => {
                if matches!(c, '}' | ']')
                    && let Some(at) = comma
                {
                    out[at] = ' ';
                }
                if c == ',' {
                    // `[,]` and `[1,,]` stay invalid.
                    let after_value = out
                        .iter()
                        .rev()
                        .find(|c| !c.is_whitespace())
                        .is_some_and(|c| !matches!(c, ',' | '[' | '{' | ':'));
                    comma = after_value.then_some(out.len());
                } else if !c.is_whitespace() {
                    comma = None;
                }
                out.push(c);
            }
        }
    }
    out.into_iter().collect()
}

pub(super) fn load(path: &Path) -> Result<Value> {
    let label = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config");
    let text = read_text(path, label)?;
    let v: Value = if label.ends_with(".toml") {
        parse_toml(&text, label)?
    } else {
        // OpenCode accepts JSONC in both opencode.json and opencode.jsonc.
        serde_json::from_str(&strip_jsonc(&text))
            .map_err(|e| anyhow::anyhow!("invalid {label} at line {}", e.line()))?
    };
    ensure!(v.is_object(), "expected an object in {label}");
    Ok(v)
}

fn package(v: &Value) -> Option<&str> {
    v.as_str()
        .or_else(|| v.get("package")?.as_str())
        .or_else(|| v.get(0)?.as_str())
}

pub(super) fn packages(v: &Value) -> impl Iterator<Item = &str> {
    ["plugin", "plugins"]
        .into_iter()
        .filter_map(|k| v[k].as_array())
        .flatten()
        .filter_map(package)
}

/// The package without its version or Git ref, so an overlay can repin it.
fn identity(name: &str) -> String {
    if name.starts_with("./") {
        return name.into();
    }
    if name.contains(':') {
        let (repo, path) = match name.split_once("::") {
            Some((repo, path)) => (repo, Some(path)),
            None => (name, None),
        };
        let (repo, fragment) = repo.split_once('#').unwrap_or((repo, ""));
        // npm also accepts the selector directly after `#`.
        let path = path.or_else(|| fragment.starts_with("path:").then_some(fragment));
        return path.map_or(repo.into(), |path| format!("{repo}::{path}"));
    }
    name.rsplit_once('@')
        .filter(|(k, _)| !k.is_empty())
        .map_or(name, |(k, _)| k)
        .into()
}

/// `-id` and wildcard entries act on the entries before them.
fn is_directive(entry: &Value) -> bool {
    package(entry).is_some_and(|name| name.starts_with('-') || name.ends_with('*'))
}

pub(super) fn merge(base: &mut Value, other: Value) {
    if let Value::Object(map) = other {
        if !base.is_object() {
            *base = json!({});
        }
        for (k, v) in map {
            if matches!(k.as_str(), "plugins" | "plugin")
                && let Value::Array(items) = v
            {
                if !base[&k].is_array() {
                    base[&k] = json!([]);
                }
                let list = base[&k].as_array_mut().unwrap();
                for item in items {
                    let id = package(&item).map(identity);
                    let found = list
                        .iter()
                        .position(|entry| id.is_some() && package(entry).map(identity) == id);
                    match found {
                        // Restating an entry after a directive must win over it.
                        Some(at)
                            if is_directive(&item) || list[at + 1..].iter().any(is_directive) =>
                        {
                            let mut old = list.remove(at);
                            merge(&mut old, item);
                            list.push(old);
                        }
                        Some(at) => merge(&mut list[at], item),
                        None => list.push(item),
                    }
                }
            } else if matches!(k.as_str(), "permissions" | "policies" | "instructions")
                && v.is_array()
                && base[&k].is_array()
            {
                // OpenCode combines these across configs, and the last matching
                // rule wins, so overlay rules go last.
                let Value::Array(items) = v else {
                    unreachable!()
                };
                base[&k].as_array_mut().unwrap().extend(items);
            } else {
                merge(&mut base[k], v);
            }
        }
    } else {
        *base = other;
    }
}

fn assign(mut cfg: &mut Value, path: &str, value: Value, ops: &mut Vec<Value>) -> Result<()> {
    check_field(path, &value)?;
    ops.push(json!([path, value]));
    for key in path.split('.') {
        ensure!(!key.is_empty(), "empty patch path segment");
        if cfg.is_null() {
            *cfg = json!({});
        }
        ensure!(cfg.is_object(), "patch crosses a non-object");
        cfg = &mut cfg[key];
    }
    *cfg = value;
    Ok(())
}

pub(super) fn set(cfg: &mut Value, op: &str, ops: &mut Vec<Value>) -> Result<()> {
    let (path, raw) = op.split_once('=').context("expected path=value")?;
    assign(
        cfg,
        path,
        serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.into())),
        ops,
    )
}

pub(super) fn patches(cfg: &mut Value, patches: Value, ops: &mut Vec<Value>) -> Result<()> {
    match patches {
        Value::Null => {}
        Value::Array(list) => {
            for patch in list {
                if let Some(s) = patch.as_str() {
                    set(cfg, s, ops)?;
                } else {
                    assign(
                        cfg,
                        patch["path"].as_str().context("expected patch path")?,
                        patch.get("value").context("expected patch value")?.clone(),
                        ops,
                    )?;
                }
            }
        }
        Value::Object(map) => {
            for (path, value) in map {
                assign(cfg, &path, value, ops)?;
            }
        }
        _ => bail!("invalid patches"),
    }
    Ok(())
}

impl Composition {
    pub(super) fn select(&mut self, disable: &[String], enable: &[String]) -> Result<()> {
        for (list, on) in [(disable, false), (enable, true)] {
            for selector in list.iter().flat_map(|x| x.split(',')) {
                let (kind, name) = selector.split_once(':').context("expected kind:name")?;
                ensure!(
                    matches!(kind, "mcp" | "plugin" | "skill" | "command" | "agent")
                        && !name.is_empty(),
                    "invalid mod selector"
                );
                self.ops.push(json!([selector, on]));
                self.selectors.insert(selector.into(), on);
            }
        }
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        harness: &str,
        opts: &ModResolveOptions,
    ) -> Result<ResolvedModBundle> {
        let bundle = &mut self.bundle;
        for (selector, on) in &self.selectors {
            let (kind, name) = selector.split_once(':').unwrap();
            if !on && matches!(kind, "skill" | "command" | "agent") {
                let folder = format!("{kind}s/{name}");
                let md = format!("{folder}.md");
                bundle
                    .files
                    .retain(|path, _| !path.starts_with(&folder) && path != Path::new(&md));
                bundle
                    .executable
                    .retain(|path| bundle.files.contains_key(path));
            }
        }
        let mut copied = BTreeSet::new();
        for (file, mut cfg) in self.configs {
            check_field("", &cfg)?;
            if file == "opencode.json" {
                // Dropping the entry would bring back a built-in agent's defaults.
                for (selector, on) in &self.selectors {
                    if !on && let Some(name) = selector.strip_prefix("agent:") {
                        if !cfg["agents"].is_object() {
                            cfg["agents"] = json!({});
                        }
                        cfg["agents"][name] = json!({"disabled": true});
                    }
                }
            }
            for (kind, path) in [
                ("mcp", "/mcp/servers"),
                ("mcp", "/mcpServers"),
                ("mcp", "/mcp_servers"),
                ("provider", "/providers"),
                ("provider", "/provider"),
                ("agent", "/agents"),
                ("agent", "/agent"),
                ("command", "/commands"),
                ("command", "/command"),
                ("skill", "/skills"),
                ("plugin", "/enabledPlugins"),
            ] {
                let Some(group) = cfg.pointer_mut(path).and_then(Value::as_object_mut) else {
                    continue;
                };
                for (name, mut entry) in std::mem::take(group) {
                    match self.selectors.get(&format!("{kind}:{name}")) {
                        Some(false) if path == "/agents" && file == "opencode.json" => {}
                        Some(false) => continue,
                        Some(true) if entry.is_boolean() => entry = true.into(),
                        Some(true) if entry.is_object() => {
                            let map = entry.as_object_mut().unwrap();
                            map.remove("disabled");
                            map.remove("disable");
                            if map.contains_key("enabled") {
                                map.insert("enabled".into(), true.into());
                            }
                        }
                        _ => {}
                    }
                    // A server that never starts must not need, or expose, its secrets.
                    if kind == "mcp"
                        && (entry["disabled"] == true || entry["enabled"] == false)
                        && SecretStaging::has_reference(&entry)
                    {
                        continue;
                    }
                    if bundle.secrets.rewrite(&mut entry, opts)? {
                        group.insert(name, entry);
                    }
                }
            }
            for key in ["plugins", "plugin"] {
                let Some(entries) = cfg.get_mut(key).and_then(Value::as_array_mut) else {
                    continue;
                };
                for mut entry in std::mem::take(entries) {
                    let name = package(&entry)
                        .context("plugin missing package")?
                        .to_owned();
                    let enabled = self
                        .selectors
                        .get(&format!("plugin:{name}"))
                        .or_else(|| self.selectors.get(&format!("plugin:{}", identity(&name))));
                    let outside = ["/", "../", "~", "file:"]
                        .iter()
                        .any(|prefix| name.starts_with(prefix));
                    if enabled == Some(&false) || !bundle.secrets.rewrite(&mut entry, opts)? {
                        continue;
                    }
                    ensure!(
                        !outside || Path::new(&name).starts_with(&opts.config_root),
                        "local plugins must use a ./ path inside the mod"
                    );
                    if let Some(local) = name.strip_prefix("./") {
                        let dir = Path::new(local);
                        let root = self
                            .plugin_roots
                            .get(&name)
                            .context("local plugin not found")?;
                        if copied.insert(name.clone()) {
                            bundle.copy_tree(root, dir, dir)?;
                        }
                        let path = Value::String(
                            opts.config_root.join(dir).to_string_lossy().into_owned(),
                        );
                        match entry {
                            Value::Array(ref mut a) => a[0] = path,
                            Value::Object(_) => entry["package"] = path,
                            _ => entry = path,
                        }
                    }
                    entries.push(entry);
                }
            }
            ensure!(
                bundle.secrets.rewrite(&mut cfg, opts)?,
                "missing required config secret"
            );
            cfg.sort_all_objects();
            let bytes = if file.ends_with(".toml") {
                toml::to_string_pretty(&cfg)?.into_bytes()
            } else {
                serde_json::to_vec_pretty(&cfg)?
            };
            bundle.files.insert(file.into(), bytes);
        }
        self.ops.push(serde_json::to_value(&self.bindings)?);
        for (name, reference) in self.bindings {
            SecretRef::Env(name.clone()).validate()?;
            bundle
                .secrets
                .env
                .insert(name, opts.auth.resolve(&reference)?);
        }
        // A plugin tree or explicit `files` entry can include the credential
        // itself under an arbitrary name. Never publish or hash that copy.
        for secret in bundle
            .secrets
            .files()
            .values()
            .chain(bundle.secrets.env.values())
        {
            let needle = secret.expose().as_bytes();
            let contains = |bytes: &[u8]| {
                bytes.trim_ascii() == needle
                    || (needle.len() >= 8 && bytes.windows(needle.len()).any(|part| part == needle))
            };
            ensure!(
                !bundle.files.values().any(|bytes| contains(bytes))
                    && !bundle.env.values().any(|text| contains(text.as_bytes())),
                "resolved credential found in public mod files or environment"
            );
        }
        bundle.digest(harness, &self.ops)?;
        Ok(self.bundle)
    }
}
