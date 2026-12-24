use anyhow::{Result, ensure};
use tb_harnesses::ModStack;

/// `+` separates layers. Decode values only after splitting all delimiters,
/// otherwise an escaped `+` or `&` can inject a layer or another option.
pub(crate) fn parse(raw: &str) -> Result<(ModStack, bool)> {
    if raw.is_empty() || raw == "none" {
        return Ok((ModStack::default(), false));
    }
    let mut strip = false;
    let mut layers = Vec::new();
    for layer in raw.split('+') {
        let (path, query) = layer.split_once('?').unwrap_or((layer, ""));
        ensure!(!path.is_empty(), "empty mod layer");
        let mut spec = path.to_owned();
        let mut separator = '?';
        for param in query.split('&').filter(|s| !s.is_empty()) {
            if let Some(value) = param.strip_prefix("strip-missing-secrets=") {
                strip |= value.parse::<bool>()?;
            } else {
                spec.push(separator);
                spec.push_str(param);
                separator = '&';
            }
        }
        layers.push(spec);
    }
    let mut stack = ModStack::parse(&layers)?;
    for source in &mut stack.sources {
        if let Some(path) = source.path.to_str().filter(|path| path.contains('%')) {
            source.path = urlencoding::decode(path)?.as_ref().into();
        }
        for value in source
            .disable
            .iter_mut()
            .chain(&mut source.enable)
            .chain(&mut source.set)
        {
            *value = urlencoding::decode(value)?.into_owned();
        }
    }
    Ok((stack, strip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};
    use tb_harnesses::ModResolveOptions;

    #[test]
    fn wire_stacks() -> Result<()> {
        for raw in ["", "none"] {
            let (stack, strip) = parse(raw)?;
            assert!(stack.sources.is_empty() && !strip);
        }
        let (stack, strip) = parse(
            "a%2Bb?disable=mcp%3Alinear&strip-missing-secrets=true&enable=skill:x+base?set=foo%3Da%2Bb%26c&set=n=2",
        )?;
        assert!(strip);
        assert_eq!(stack.sources.len(), 2);
        assert_eq!(stack.sources[0].path.to_str(), Some("a+b"));
        assert_eq!(stack.sources[0].disable, ["mcp:linear"]);
        assert_eq!(stack.sources[0].enable, ["skill:x"]);
        assert_eq!(stack.sources[1].set, ["foo=a+b&c", "n=2"]);
        assert!(parse("a+").is_err());
        assert!(parse("a?strip-missing-secrets=maybe").is_err());
        Ok(())
    }

    #[test]
    fn layered_options_reach_the_resolver() -> Result<()> {
        let root = tempfile::tempdir()?;
        let base = root.path().join("base");
        let overlay = root.path().join("overlay");
        fs::create_dir(&base)?;
        fs::create_dir(&overlay)?;
        let missing = format!("{{file:{}}}", root.path().join("absent").display());
        fs::write(
            base.join("opencode.json"),
            serde_json::to_vec(&serde_json::json!({
                "mcp":{"servers":{"optional":{"key":missing},"disabled":{},"retained":{"enabled":false}}}
            }))?,
        )?;
        fs::write(
            overlay.join("opencode.json"),
            r#"{"experimental":{"flag":true}}"#,
        )?;
        let wire = format!(
            "{}?disable=mcp:disabled+{}?enable=mcp:retained&set=experimental.flag=false&strip-missing-secrets=true",
            base.display(),
            overlay.display()
        );
        let (stack, strip_missing_secrets) = parse(&wire)?;
        assert!(
            stack
                .resolve("opencode", &ModResolveOptions::default())
                .is_err()
        );
        let bundle = stack.resolve(
            "opencode",
            &ModResolveOptions {
                strip_missing_secrets,
                ..Default::default()
            },
        )?;
        let config: serde_json::Value =
            serde_json::from_slice(&bundle.files[Path::new("opencode.json")])?;
        assert_eq!(config["experimental"]["flag"], false);
        assert_eq!(
            config["mcp"]["servers"],
            serde_json::json!({"retained":{"enabled":true}})
        );
        Ok(())
    }
}
