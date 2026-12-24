use super::*;

// Reject common literal credential fields before they can enter either the
// patch history or the public file map. Local source code itself is trusted.
fn check_field(key: &str, value: &Value) -> Result<()> {
    let k = key.to_ascii_lowercase();
    let leaf = k.rsplit(['_', '-', '.']).next().unwrap_or("");
    let credential = matches!(
        leaf,
        "token" | "secret" | "password" | "apikey" | "authorization"
    ) || k.ends_with("api_key")
        || k.ends_with("api-key");
    if credential && let Some(s) = value.as_str() {
        ensure!(
            s.is_empty()
                || s == "no-key"
                || ["{file:", "{opa:", "{env:", "${"]
                    .iter()
                    .any(|x| s.contains(x)),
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

pub(super) fn load(path: &Path) -> Result<Value> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "expected regular config"
    );
    let text = fs::read_to_string(path)?;
    let v: Value = if path.ends_with("config.toml") {
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid TOML config"))?
    } else {
        serde_json::from_str(&text)?
    };
    ensure!(v.is_object(), "expected config object");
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

fn identity(name: &str) -> &str {
    if name.starts_with("./") || name.contains(':') {
        return name;
    }
    name.rsplit_once('@')
        .filter(|(k, _)| !k.is_empty())
        .map_or(name, |(k, _)| k)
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
                    if let Some(id) = package(&item).map(identity)
                        && let Some(old) = list
                            .iter_mut()
                            .find(|entry| package(entry).map(identity) == Some(id))
                    {
                        merge(old, item);
                    } else {
                        list.push(item);
                    }
                }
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
                    if enabled == Some(&false) || !bundle.secrets.rewrite(&mut entry, opts)? {
                        continue;
                    }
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
        bundle.digest(harness, &self.ops)?;
        Ok(self.bundle)
    }
}
