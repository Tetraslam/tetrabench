use anyhow::Result;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};
use tb_harnesses::{HarnessRunContext, ModResolveOptions, ModStack, lookup};

#[test]
fn real_dotagents_read_only() -> Result<()> {
    let repo = "/home/tetraslam/Programming/dotagents";
    if !Path::new(repo).is_dir() {
        eprintln!("dotagents checkout absent, skipping machine-specific assertions");
        return Ok(());
    }
    let stack = ModStack::parse(&[repo])?;
    let opts = ModResolveOptions {
        disable: vec!["mcp:linear,plugin:./tell,skill:baku".into()],
        set: vec!["experimental.sqlite_fts=false".into()],
        strip_missing_secrets: true,
        ..Default::default()
    };
    let bundle = stack.resolve("opencode", &opts)?;
    assert_eq!(bundle.mod_digest.len(), 64);
    assert_eq!(
        bundle.mod_digest,
        stack.resolve("opencode", &opts)?.mod_digest
    );
    let temp = tempfile::tempdir()?;
    let staged = bundle.materialize(temp.path())?;
    let root = staged.path();
    for file in [
        "pr/index.ts",
        "llama/index.ts",
        "mise-shims/index.ts",
        "agents/fable.md",
        "skills/critique/SKILL.md",
        "AGENTS.md",
    ] {
        assert_eq!(
            fs::read(root.join(file))?,
            fs::read(Path::new(repo).join("opencode").join(file))?,
            "{file}"
        );
    }
    let cli: Value = serde_json::from_slice(&fs::read(root.join("cli.json"))?)?;
    assert_eq!(cli["experimental"]["terminal-results"], true);
    for file in ["tell", "skills/baku", "node_modules", ".git"] {
        assert!(!root.join(file).exists());
    }
    let text = fs::read_to_string(root.join("opencode.json"))?;
    let cfg: Value = serde_json::from_str(&text)?;
    assert_eq!(cfg["experimental"]["sqlite_fts"], false);
    assert!(cfg["mcp"]["servers"].get("linear").is_none());
    assert!(!text.contains("./tell"));
    assert!(text.contains("/opt/tb-config/pr"));
    assert!(text.contains("github:anomalyco/rift#"));
    assert!(!text.contains("{file:~"));
    if Path::new("/home/tetraslam/.config/opencode/context7-api-key").exists() {
        assert!(text.contains("{file:/run/tb-secrets/"));
        assert!(!bundle.secrets.files().is_empty());
    }
    for name in bundle.secrets.files().keys() {
        assert!(text.contains(&format!("{{file:/run/tb-secrets/{name}}}")));
        assert!(!root.join(name).exists());
    }
    Ok(())
}

#[test]
fn optional_components_are_transactional_and_rotation_is_private() -> Result<()> {
    let src = tempfile::tempdir()?;
    let root = src.path();
    let key = root.join("key");
    fs::write(&key, "first-private-value")?;
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
    let reference = format!("{{file:{}}}", key.display());
    let missing = format!("{{file:{}/missing}}", root.display());
    fs::write(
        root.join("opencode.json"),
        serde_json::to_vec(&json!({
            "mcp":{"servers":{"ok":{"url":format!("Bearer {reference}/v1")},"optional":{"token":missing}}},
            "plugins":[{"package":"./optional","options":{"key":missing}}]
        }))?,
    )?;
    let stack = ModStack::parse(&[root.to_str().unwrap()])?;
    assert!(stack.resolve("opencode", &Default::default()).is_err());
    let opts = ModResolveOptions {
        strip_missing_secrets: true,
        ..Default::default()
    };
    let first = stack.resolve("opencode", &opts)?;
    let text = std::str::from_utf8(&first.files[Path::new("opencode.json")])?;
    assert!(text.contains("Bearer {file:/run/tb-secrets/") && text.contains("}/v1"));
    assert!(!text.contains("optional") && !text.contains("private-value"));
    fs::write(&key, "second-private-value")?;
    let second = stack.resolve("opencode", &opts)?;
    assert_eq!(first.mod_digest, second.mod_digest);
    assert_eq!(second.secrets.files().len(), 1);
    let dir = second.secrets.stage(Path::new("/dev/shm"))?;
    let path = dir
        .path()
        .join(second.secrets.files().keys().next().unwrap());
    assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&path)?, "second-private-value");
    drop(dir);
    assert!(!path.exists());
    Ok(())
}

#[test]
fn layered_manifest_and_query() -> Result<()> {
    let base = tempfile::tempdir()?;
    let overlay = tempfile::tempdir()?;
    let a = base.path();
    let b = overlay.path();
    fs::write(a.join("AGENTS.md"), "base")?;
    fs::write(b.join("AGENTS.md"), "overlay")?;
    fs::create_dir_all(a.join("skills/foo"))?;
    fs::write(a.join("skills/foo/SKILL.md"), "foo")?;
    fs::write(
        a.join("opencode.json"),
        r#"{"plugins":[{"package":"pkg@1","options":{"a":1}}],"mcp":{"servers":{"server":{"disabled":true}}}}"#,
    )?;
    fs::write(b.join("input"), "asset")?;
    fs::write(
        b.join("mod.toml"),
        r#"
        name="test"
        targets=["opencode"]
        instructions_mode="prepend"
        plugins=[{package="pkg@2",options={b=2}}]
        enable=["mcp:server"]
        patches=["x.n=3","x.str=hello","x.ratio=1.5"]
        [files]
        input="extras/asset"
        [env]
        FLAG="1"
        [config_overlay.x]
        nested=true
    "#,
    )?;
    let stack = ModStack::parse(&[
        a.display().to_string(),
        format!(
            "{}/mod.toml?disable=skill:foo&set=x.list=[1,2]",
            b.display()
        ),
    ])?;
    let result = stack.resolve("opencode", &Default::default())?;
    assert_eq!(result.env["FLAG"], "1");
    assert_eq!(result.files[Path::new("AGENTS.md")], b"overlay\nbase");
    assert_eq!(result.files[Path::new("extras/asset")], b"asset");
    assert!(!result.files.contains_key(Path::new("skills/foo/SKILL.md")));
    let cfg: Value = serde_json::from_slice(&result.files[Path::new("opencode.json")])?;
    assert_eq!(
        cfg["x"],
        json!({"n":3,"str":"hello","ratio":1.5,"nested":true,"list":[1,2]})
    );
    assert_eq!(
        cfg["plugins"],
        json!([{"package":"pkg@2","options":{"a":1,"b":2}}])
    );
    assert!(cfg["mcp"]["servers"]["server"].get("disabled").is_none());
    Ok(())
}

#[test]
fn toml_merge_and_confined_sources() -> Result<()> {
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    fs::write(a.path().join("config.toml"), "[a]\nx=1\ny=2")?;
    fs::write(b.path().join("config.toml"), "[a]\nx=3")?;
    let stack = ModStack::parse(&[a.path().to_str().unwrap(), b.path().to_str().unwrap()])?;
    let bundle = stack.resolve("codex", &Default::default())?;
    let cfg: Value = toml::from_str(std::str::from_utf8(
        &bundle.files[Path::new("config.toml")],
    )?)?;
    assert_eq!(cfg, json!({"a":{"x":3,"y":2}}));
    symlink(a.path(), b.path().join("skills"))?;
    assert!(stack.resolve("codex", &Default::default()).is_err());
    Ok(())
}

#[test]
fn native_layouts_feed_isolated_invocations() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let base = repo.path();
    fs::write(base.join("CLAUDE.md"), "project rules")?;
    for (harness, dir, model, key) in [
        ("pi", ".pi/agent", "llama/test", "PI_CODING_AGENT_DIR"),
        (
            "claude-code",
            ".claude",
            "anthropic/claude-opus-5",
            "CLAUDE_CONFIG_DIR",
        ),
    ] {
        fs::create_dir_all(base.join(dir))?;
        fs::write(base.join(dir).join("settings.json"), r#"{"test":true}"#)?;
        let stack = ModStack::parse(&[base.to_str().unwrap()])?;
        let opts = ModResolveOptions::default();
        let bundle = stack.resolve(harness, &opts)?;
        let ctx = HarnessRunContext {
            model: model.into(),
            config_files: bundle.files,
            config_root: Some(opts.config_root.clone()),
            ..Default::default()
        };
        let run = lookup(harness)?.build_invocation(&ctx)?;
        assert_eq!(Path::new(&run.env[key]), opts.config_root);
        assert!(
            run.files
                .contains_key(&opts.config_root.join("settings.json"))
        );
        let file = if harness == "pi" {
            "models.json"
        } else {
            "CLAUDE.md"
        };
        assert!(run.files.contains_key(&opts.config_root.join(file)));
    }
    Ok(())
}

#[test]
fn rejects_literal_credentials_and_escaping_destinations() -> Result<()> {
    let src = tempfile::tempdir()?;
    let stack = ModStack::parse(&[src.path().to_str().unwrap()])?;
    for manifest in [
        "[patches]\n'providers.foo.apiKey'='literal'",
        "[env]\nAPI_TOKEN='literal'",
        "[files]\n'mod.toml'='../outside'",
    ] {
        fs::write(src.path().join("mod.toml"), manifest)?;
        let Err(e) = stack.resolve("opencode", &Default::default()) else {
            panic!("unsafe mod accepted")
        };
        assert!(!format!("{e:#}").contains("literal"));
    }
    Ok(())
}
