use super::*;
use crate::auth::SecretString;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

/// Kept out of serializable run state. Inject `env` only at agent spawn.
#[derive(Default)]
pub struct SecretStaging {
    files: BTreeMap<String, SecretString>,
    pub env: BTreeMap<String, SecretString>,
}

impl SecretStaging {
    pub fn files(&self) -> &BTreeMap<String, SecretString> {
        &self.files
    }

    /// Supply an agent-private tmpfs parent. Mount the returned directory
    /// read-only at `secret_root`, then unmount and drop it before verification.
    pub fn stage(&self, tmpfs: &Path) -> Result<TempDir> {
        let dir = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(tmpfs)?;
        for (name, value) in &self.files {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.path().join(name))?;
            file.write_all(value.expose().as_bytes())?;
        }
        Ok(dir)
    }

    pub(super) fn has_reference(value: &Value) -> bool {
        match value {
            Value::String(s) => s.contains("{file:") || s.contains("{opa:"),
            Value::Array(list) => list.iter().any(Self::has_reference),
            Value::Object(map) => map.values().any(Self::has_reference),
            _ => false,
        }
    }

    /// Only commit bindings when the entire component can run.
    pub(super) fn rewrite(&mut self, value: &mut Value, opts: &ModResolveOptions) -> Result<bool> {
        let mut pending = BTreeMap::new();
        if !self.visit(value, opts, &mut pending)? {
            return Ok(false);
        }
        self.files.extend(pending);
        Ok(true)
    }

    fn visit(
        &self,
        value: &mut Value,
        opts: &ModResolveOptions,
        pending: &mut BTreeMap<String, SecretString>,
    ) -> Result<bool> {
        match value {
            Value::Object(obj) => {
                for child in obj.values_mut() {
                    if !self.visit(child, opts, pending)? {
                        return Ok(false);
                    }
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    if !self.visit(child, opts, pending)? {
                        return Ok(false);
                    }
                }
            }
            Value::String(s) => {
                let mut rest = s.as_str();
                let mut out = String::new();
                while let Some((prefix, tail)) = rest.split_once('{') {
                    out.push_str(prefix);
                    if !tail.starts_with("file:") && !tail.starts_with("opa:") {
                        out.push('{');
                        rest = tail;
                        continue;
                    }
                    let (raw, suffix) = tail
                        .split_once('}')
                        .context("unterminated secret reference")?;
                    let reference: SecretRef = raw.parse()?;
                    let name = hex::encode(Sha256::digest(reference.to_string()));
                    if let SecretRef::File(path) = &reference
                        && let Ok(staged) = path.strip_prefix(&opts.secret_root)
                    {
                        ensure!(
                            self.files.contains_key(staged.to_str().unwrap_or("")),
                            "unbound sandbox secret"
                        );
                        out.push_str(&format!("{{{raw}}}"));
                    } else {
                        if !self.files.contains_key(&name) && !pending.contains_key(&name) {
                            match opts.auth.resolve(&reference) {
                                Ok(secret) => {
                                    pending.insert(name.clone(), secret);
                                }
                                Err(_) if opts.strip_missing_secrets => return Ok(false),
                                Err(e) => return Err(e),
                            }
                        }
                        out.push_str(&format!(
                            "{{file:{}}}",
                            opts.secret_root.join(name).display()
                        ));
                    }
                    rest = suffix;
                }
                if !out.is_empty() {
                    out.push_str(rest);
                    *s = out;
                }
            }
            _ => {}
        }
        Ok(true)
    }
}
