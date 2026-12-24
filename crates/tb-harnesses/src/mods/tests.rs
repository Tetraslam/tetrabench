use super::*;

/// Resolves one mod directory holding `files`.
fn resolve_files(files: &[(&str, &str)], harness: &str) -> Result<ResolvedModBundle> {
    let src = tempfile::tempdir()?;
    for (name, text) in files {
        fs::write(src.path().join(name), text)?;
    }
    ModStack::parse(&[src.path().to_str().unwrap()])?.resolve(harness, &Default::default())
}

#[test]
fn errors_never_repeat_input() {
    const CANARY: &str = "canary-hunter2";
    let toml_bad = format!("name = \"ok\"\nenv = \"{CANARY}\" oops {CANARY}");
    let wrong_type = format!("name = \"ok\"\ninstructions_mode = \"{CANARY}\"");
    let unknown = format!("\"{CANARY}\" = 1");
    let bad_ref = format!("[secrets]\nTOKEN = \"{CANARY}\"");
    let missing = format!("files = [\"{CANARY}\"]");
    let json_bad = format!("{{\n\"token\": \"{CANARY}\" {CANARY}\n}}");
    let json_ref = format!("{{\"model\": \"{{file:{CANARY}}}\"}}");
    let open_ref = format!("{{\"model\": \"{{opa:{CANARY}\"}}");
    let opa_ref = format!("{{\"model\": \"{{opa:{CANARY}}}\"}}");
    let literal =
        format!("{{\"mcp\":{{\"servers\":{{\"x\":{{\"clientSecret\":\"{CANARY}\"}}}}}}}}");
    let codex = format!("a = 1\nkey = \"{CANARY}\" {CANARY}");
    for (file, text, harness, expected) in [
        (
            "mod.toml",
            &toml_bad,
            "opencode",
            "invalid mod.toml at line 2",
        ),
        (
            "mod.toml",
            &wrong_type,
            "opencode",
            "invalid mod.toml at line 2",
        ),
        ("mod.toml", &unknown, "opencode", "invalid mod.toml"),
        ("mod.toml", &bad_ref, "opencode", "invalid mod.toml"),
        ("mod.toml", &missing, "opencode", "mod file unavailable"),
        (
            "opencode.json",
            &json_bad,
            "opencode",
            "invalid opencode.json at line 2",
        ),
        (
            "opencode.json",
            &json_ref,
            "opencode",
            "expected a secret reference",
        ),
        (
            "opencode.json",
            &open_ref,
            "opencode",
            "unterminated secret reference",
        ),
        (
            "opencode.json",
            &opa_ref,
            "opencode",
            "expected a secret reference",
        ),
        (
            "opencode.json",
            &literal,
            "opencode",
            "must use secret references",
        ),
        (
            "config.toml",
            &codex,
            "codex",
            "invalid config.toml at line 2",
        ),
    ] {
        let Err(error) = resolve_files(&[(file, text)], harness) else {
            panic!("accepted: {expected}")
        };
        let shown = format!("{error:#}\n{error:?}");
        assert!(shown.contains(expected), "wanted {expected}");
        assert!(!shown.contains(CANARY), "leaked for {expected}");
    }
    let Err(error) = ModStack::parse(&[format!("/mod?{CANARY}=1")]) else {
        panic!("accepted unknown parameter")
    };
    assert!(!format!("{error:?}").contains(CANARY));
}

#[test]
fn token_shaped_literals_are_rejected_anywhere() {
    let token = format!("sk-{}", "a1b2".repeat(6));
    let args = json!({"mcp":{"servers":{"x":{"command":["run", format!("--key={token}")]}}}});
    let url = json!({"mcp":{"servers":{"x":{"url":format!("https://h/?k={token}")}}}});
    let env = format!("[env]\nFLAG = \"{token}\"");
    for (file, text) in [
        ("opencode.json", args.to_string()),
        ("opencode.json", url.to_string()),
        ("mod.toml", env),
    ] {
        let Err(error) = resolve_files(&[(file, &text)], "opencode") else {
            panic!("literal token accepted")
        };
        assert!(!format!("{error:?}").contains(&token));
    }
}

#[test]
fn jsonc_matches_opencode() -> Result<()> {
    let bundle = resolve_files(
        &[
            (
                "opencode.json",
                "{\"model\": \"a/b\", /* c, } */ \"x\": [1, 2,],}",
            ),
            (
                "opencode.jsonc",
                "{\n// note\n\"model\": \"c/d\", // tail\n\"url\": \"http://h/*,]*/\\\",}\",\n}",
            ),
        ],
        "opencode",
    )?;
    let cfg: Value = serde_json::from_slice(&bundle.files[Path::new("opencode.json")])?;
    assert_eq!(
        cfg,
        json!({"model":"c/d","x":[1,2],"url":"http://h/*,]*/\",}"})
    );
    assert!(!bundle.files.contains_key(Path::new("opencode.jsonc")));
    for bad in ["{\"a\":[,]}", "{\"a\":[1,,]}", "{\"a\":1} /* open", "{,}"] {
        assert!(
            resolve_files(&[("opencode.json", bad)], "opencode").is_err(),
            "{bad}"
        );
    }
    Ok(())
}

#[test]
fn opencode_layers_keep_rule_and_plugin_order() -> Result<()> {
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    let deny = json!({"action":"shell","resource":"*","effect":"deny"});
    let allow = json!({"action":"shell","resource":"ls","effect":"allow"});
    fs::write(
        a.path().join("opencode.json"),
        json!({
            "permissions":[deny],
            "agents":{"explore":{"permissions":[deny]}},
            "plugins":["one", "-one", "github:o/r#v1::path:p", "two@1"],
        })
        .to_string(),
    )?;
    fs::write(
        b.path().join("opencode.json"),
        json!({
            "permissions":[allow],
            "agents":{"explore":{"permissions":[allow]}},
            "plugins":["one", "github:o/r#v2::path:p", "github:o/r#v2::path:q", "two@2"],
        })
        .to_string(),
    )?;
    let stack = ModStack::parse(&[a.path().to_str().unwrap(), b.path().to_str().unwrap()])?;
    let opts = ModResolveOptions {
        disable: vec!["agent:general".into()],
        ..Default::default()
    };
    let bundle = stack.resolve("opencode", &opts)?;
    let cfg: Value = serde_json::from_slice(&bundle.files[Path::new("opencode.json")])?;
    assert_eq!(cfg["permissions"], json!([deny, allow]));
    assert_eq!(
        cfg["agents"]["explore"]["permissions"],
        json!([deny, allow])
    );
    // `general` is built in, so it has to be turned off rather than omitted.
    assert_eq!(cfg["agents"]["general"], json!({"disabled":true}));
    assert_eq!(
        cfg["plugins"],
        json!([
            "-one",
            "github:o/r#v2::path:p",
            "two@2",
            "one",
            "github:o/r#v2::path:q"
        ])
    );
    Ok(())
}

#[test]
fn disabled_servers_need_no_secrets_and_host_plugins_are_refused() -> Result<()> {
    let text = r#"{"mcp":{"servers":{
        "off":{"type":"remote","url":"{file:/nonexistent/key}","disabled":true},
        "plain":{"type":"remote","url":"https://h","disabled":true}}}}"#;
    let bundle = resolve_files(&[("opencode.json", text)], "opencode")?;
    let cfg: Value = serde_json::from_slice(&bundle.files[Path::new("opencode.json")])?;
    assert!(cfg["mcp"]["servers"].get("off").is_none());
    assert_eq!(cfg["mcp"]["servers"]["plain"]["disabled"], true);
    assert!(bundle.secrets.files().is_empty());
    for name in ["/home/me/plugin", "../shared", "~/plugin", "file:///p"] {
        let text = json!({"plugins":[name]}).to_string();
        assert!(resolve_files(&[("opencode.json", &text)], "opencode").is_err());
    }
    Ok(())
}

#[test]
fn arbitrary_filenames_cannot_rebundle_a_binding() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("arbitrary");
    fs::write(&file, "canary-hunter2\n")?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    fs::write(
        dir.path().join("mod.toml"),
        format!(
            "files = ['arbitrary']\n[secrets]\nTOKEN = 'file:{}'\n",
            file.display()
        ),
    )?;
    let stack = ModStack::parse(&[dir.path().to_str().unwrap()])?;
    let error = stack
        .resolve("opencode", &Default::default())
        .err()
        .unwrap();
    assert!(error.to_string().contains("public mod"));
    assert!(!format!("{error:#}").contains("canary-hunter2"));
    assert!(
        resolve_files(
            &[("opencode.json", r#"{"apiKey":"leak{env:SAFE}"}"#)],
            "opencode"
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn unavailable_secrets_name_only_the_reference() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let key = dir.path().join("key");
    let text = json!({"model":format!("{{file:{}}}", key.display())}).to_string();
    let resolve = || {
        let Err(error) = resolve_files(&[("opencode.json", &text)], "opencode") else {
            panic!("unavailable secret accepted")
        };
        format!("{error:?}")
    };
    assert!(resolve().contains("cannot resolve file:"));
    fs::write(&key, "canary-hunter2")?;
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644))?;
    let error = resolve();
    assert!(error.contains("chmod 600") && !error.contains("canary"));
    Ok(())
}
