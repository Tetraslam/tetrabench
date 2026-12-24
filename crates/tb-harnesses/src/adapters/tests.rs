use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

use super::*;

const FLASH: &str = "~deepseek/deepseek-flash-latest";
const SECRET: &str = "sk-very-secret";

fn ctx(model: &str) -> HarnessRunContext {
    HarnessRunContext {
        model: model.to_owned(),
        instruction: "--fix the bug".to_owned(),
        instruction_file: PathBuf::from("/task/instruction.md"),
        workdir: PathBuf::from("/app"),
        ..Default::default()
    }
}

fn with_env(mut ctx: HarnessRunContext, vars: &[(&str, &str)]) -> HarnessRunContext {
    ctx.env
        .extend(vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
    ctx
}

fn value_after<'a>(run: &'a HarnessInvocation, flag: &str) -> &'a str {
    let index = run.argv.iter().position(|arg| arg == flag).unwrap();
    &run.argv[index + 1]
}

fn build_err(name: &str, ctx: &HarnessRunContext) -> String {
    match build(name, ctx) {
        Ok(_) => panic!("{name} should have failed"),
        Err(error) => format!("{error:#}"),
    }
}

#[test]
fn opencode_argv() {
    let mut ctx = ctx("openai/gpt-6.3-astra");
    ctx.extra_args = vec!["--archived".into()];
    ctx.config_root = Some("/cfg".into());
    let run = build("opencode", &ctx).unwrap();
    assert_eq!(
        run.argv,
        [
            "opencode",
            "run",
            "--format",
            "json",
            "--model",
            "openai/gpt-6.3-astra",
            "--auto",
            "--standalone",
            "--title",
            "tetrabench",
            "--thinking",
            "--archived",
            "--",
            "--fix the bug",
        ]
    );
    assert_eq!(run.env["OPENCODE_CONFIG_DIR"], "/cfg");
    assert_eq!(run.workdir, Path::new("/app"));
    assert!(run.files.is_empty());
}

#[test]
fn claude_argv() {
    let run = build("claude", &ctx("anthropic/claude-opus-5")).unwrap();
    assert_eq!(
        run.argv,
        [
            "claude",
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--dangerously-skip-permissions",
            "--model",
            "claude-opus-5",
            "--",
            "--fix the bug",
        ]
    );
    assert!(!run.env.contains_key("ANTHROPIC_BASE_URL"));
}

#[test]
fn codex_argv() {
    let run = build("codex", &ctx("openai/gpt-6.3-astra")).unwrap();
    assert_eq!(
        run.argv,
        [
            "codex",
            "exec",
            "--json",
            "--dangerously-bypass-approvals-and-sandbox",
            "--skip-git-repo-check",
            "--model",
            "gpt-6.3-astra",
            "--",
            "--fix the bug",
        ]
    );
}

#[test]
fn pi_argv() {
    let run = build("pi", &ctx("anthropic/claude-opus-5")).unwrap();
    assert_eq!(
        run.argv,
        [
            "pi",
            "--print",
            "--mode",
            "json",
            "--provider",
            "anthropic",
            "--model",
            "claude-opus-5",
            "--",
            "--fix the bug",
        ]
    );
}

#[test]
fn openrouter_alias_routes_with_and_without_prefix() {
    for model in [FLASH.to_owned(), format!("openrouter/{FLASH}")] {
        let ctx = ctx(&model);

        let run = build("opencode", &ctx).unwrap();
        assert_eq!(value_after(&run, "--model"), format!("openrouter/{FLASH}"));

        let run = build("pi", &ctx).unwrap();
        assert_eq!(value_after(&run, "--provider"), "openrouter");
        assert_eq!(value_after(&run, "--model"), FLASH);

        let run = build("codex", &ctx).unwrap();
        assert_eq!(value_after(&run, "--model"), FLASH);
        assert!(run.argv.contains(&"model_provider=\"openrouter\"".into()));
        assert!(run.argv.iter().any(
            |arg| arg.starts_with("model_providers.openrouter.auth.args=")
                && arg.contains("OPENROUTER_API_KEY")
        ));

        let run = build("claude", &ctx).unwrap();
        assert_eq!(value_after(&run, "--model"), FLASH);
        assert_eq!(run.env["ANTHROPIC_BASE_URL"], "https://openrouter.ai/api");
        assert_eq!(
            serde_json::from_str::<Value>(value_after(&run, "--settings")).unwrap(),
            json!({ "apiKeyHelper": r#"printf %s "${OPENROUTER_API_KEY:-no-key}""# })
        );
        assert_eq!(run.env["ANTHROPIC_API_KEY"], "");
        assert_eq!(run.env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], FLASH);
        assert_eq!(run.env["ANTHROPIC_DEFAULT_FABLE_MODEL"], FLASH);
    }
}

/// `opencode run` 2.6.7: "Invalid value for flag: 2 occurrences".
#[test]
fn opencode_never_repeats_thinking() {
    let mut ctx = ctx(FLASH);
    ctx.extra_args = vec!["--thinking".into()];
    let run = build("opencode", &ctx).unwrap();
    let count = run.argv.iter().filter(|arg| *arg == "--thinking").count();
    assert_eq!(count, 1);
}

#[test]
fn variant_becomes_each_cli_effort_flag() {
    let ctx = ctx(&format!("{FLASH}#high"));
    let run = build("opencode", &ctx).unwrap();
    assert_eq!(
        value_after(&run, "--model"),
        format!("openrouter/{FLASH}#high")
    );
    for (name, flag) in [
        ("claude", "--effort"),
        ("codex", "--effort"),
        ("pi", "--thinking"),
    ] {
        let run = build(name, &ctx).unwrap();
        assert_eq!(value_after(&run, "--model"), FLASH, "{name}");
        assert_eq!(value_after(&run, flag), "high", "{name}");
    }
    let run = build("claude", &ctx).unwrap();
    assert_eq!(run.env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], FLASH);
}

#[test]
fn pi_translates_and_declares_thinking() {
    let mut ctx = ctx("llama/qwen#high");
    ctx.config_root = Some("/cfg".into());
    let models = |ctx: &HarnessRunContext| {
        let run = build("pi", ctx).unwrap();
        let config: Value =
            serde_json::from_slice(&run.files[Path::new("/cfg/models.json")]).unwrap();
        config["providers"]["llama"]["models"].clone()
    };
    assert_eq!(models(&ctx), json!([{ "id": "qwen", "reasoning": true }]));
    ctx.model = "llama/qwen#none".into();
    assert_eq!(models(&ctx), json!([{ "id": "qwen" }]));
    assert_eq!(
        value_after(&build("pi", &ctx).unwrap(), "--thinking"),
        "off"
    );
}

#[test]
fn llama_defaults_to_local_router() {
    let mut ctx = ctx("llama/qwen");
    ctx.config_root = Some("/cfg".into());

    let run = build("opencode", &ctx).unwrap();
    let config: Value = serde_json::from_str(&run.env["OPENCODE_CONFIG_CONTENT"]).unwrap();
    let llama = &config["providers"]["llama"];
    assert_eq!(llama["settings"]["baseURL"], "http://127.0.0.1:9931/v1");
    assert_eq!(llama["models"], json!({ "qwen": {} }));

    let run = build("codex", &ctx).unwrap();
    assert!(
        run.argv
            .contains(&"model_providers.llama.base_url=\"http://127.0.0.1:9931/v1\"".into())
    );
    assert!(!run.argv.iter().any(|arg| arg.contains(".auth.")));

    let run = build("claude", &ctx).unwrap();
    assert_eq!(run.env["ANTHROPIC_BASE_URL"], "http://127.0.0.1:9931");

    let run = build("pi", &ctx).unwrap();
    let config: Value = serde_json::from_slice(&run.files[Path::new("/cfg/models.json")]).unwrap();
    assert_eq!(
        config["providers"]["llama"]["baseUrl"],
        "http://127.0.0.1:9931/v1"
    );
}

#[test]
fn litellm_uses_configured_url_and_keeps_nested_model() {
    let mut ctx = with_env(
        ctx("litellm/deepseek/deepseek-flash"),
        &[
            ("LITELLM_BASE_URL", "https://llm.example/"),
            ("LITELLM_API_KEY", SECRET),
        ],
    );
    ctx.config_root = Some("/nonexistent-root".into());
    let run = build("codex", &ctx).unwrap();
    assert_eq!(value_after(&run, "--model"), "deepseek/deepseek-flash");
    assert!(
        run.argv
            .contains(&"model_providers.litellm.base_url=\"https://llm.example/v1\"".into())
    );

    for name in ["opencode", "codex", "pi", "claude"] {
        let run = build(name, &ctx).unwrap();
        assert!(!run.argv.iter().any(|arg| arg.contains(SECRET)), "{name}");
        for bytes in run.files.values() {
            assert!(
                !String::from_utf8_lossy(bytes).contains(SECRET),
                "{name} wrote a key"
            );
        }
        if let Some(config) = run.env.get("OPENCODE_CONFIG_CONTENT") {
            assert!(!config.contains(SECRET));
        }
    }

    ctx.env.remove("LITELLM_BASE_URL");
    assert!(build_err("opencode", &ctx).contains("LITELLM_BASE_URL"));
}

#[test]
fn generated_config_preserves_existing_config() {
    let mut ctx = with_env(
        ctx("llama/qwen#high"),
        &[("OPENCODE_CONFIG_CONTENT", r#"{"instructions":["a.md"]}"#)],
    );
    ctx.config_root = Some("/cfg".into());
    ctx.config_files.insert(
        "models.json".into(),
        br#"{"providers":{"mine":{"baseUrl":"x"}}}"#.to_vec(),
    );

    let run = build("opencode", &ctx).unwrap();
    let config: Value = serde_json::from_str(&run.env["OPENCODE_CONFIG_CONTENT"]).unwrap();
    assert_eq!(config["instructions"], json!(["a.md"]));
    assert_eq!(
        config["providers"]["llama"]["models"],
        json!({ "qwen": {} })
    );

    let run = build("pi", &ctx).unwrap();
    let config: Value = serde_json::from_slice(&run.files[Path::new("/cfg/models.json")]).unwrap();
    assert_eq!(config["providers"]["mine"]["baseUrl"], "x");
    assert!(config["providers"]["llama"].is_object());
}

#[test]
fn oversized_instruction_points_at_file() {
    let mut ctx = ctx("openai/gpt-6.3-astra");
    ctx.instruction = "x".repeat(MAX_ARG_BYTES);
    let run = build("codex", &ctx).unwrap();
    assert!(run.argv.last().unwrap().contains("/task/instruction.md"));
    ctx.instruction_file = PathBuf::new();
    assert!(build_err("codex", &ctx).contains("instruction"));
}

#[test]
fn rejects_unusable_combinations() {
    assert!(build_err("nope", &ctx("openai/x")).contains("unknown harness"));
    assert!(build_err("codex", &ctx("anthropic/claude-opus-5")).contains("cannot reach"));
    assert!(build_err("claude", &ctx("openai/gpt-6.3-astra")).contains("cannot reach"));
    assert!(build_err("pi", &ctx("llama/qwen")).contains("config root"));
    assert!(build_err("opencode", &ctx("")).contains("model is required"));
    assert!(build_err("custom", &ctx("")).contains("needs a command"));
    // Both CLIs would only warn and run at their default level.
    assert!(build_err("claude", &ctx("claude-opus-5-6#turbo")).contains("unknown effort"));
    assert!(build_err("pi", &ctx("openai/gpt-6.3-astra#turbo")).contains("unknown effort"));
    assert!(build_err("codex", &ctx("openai/gpt-6.3-astra#")).contains("variant"));
}

#[test]
fn oracle_needs_no_model() {
    let run = build("oracle", &ctx("")).unwrap();
    assert_eq!(run.argv, ["bash", "/solution/solve.sh"]);
}

#[test]
fn custom_values_are_never_shell_source() {
    let hostile = r#"m'"; echo pwned; $(echo pwned) `echo pwned` * "#;
    let mut ctx = ctx(hostile);
    ctx.workdir = "/a b".into();
    ctx.extra_args = vec!["extra arg".into()];
    ctx.custom_command = Some(
        r#"printf '%s\n' {model} "<{model}>" --file={instruction_file} {workdir} "$@"; echo x | awk '{print "model"}'"#
            .into(),
    );
    let run = build("custom", &ctx).unwrap();
    let output = Command::new(&run.argv[0])
        .args(&run.argv[1..])
        .envs(&run.env)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{hostile}\n<{hostile}>\n--file=/task/instruction.md\n/a b\nextra arg\nmodel\n")
    );
}

#[test]
fn custom_rejects_single_quoted_placeholder() {
    let mut ctx = ctx("m");
    ctx.custom_command = Some("bash -c 'agent {model}'".into());
    assert!(build_err("custom", &ctx).contains("single quotes"));
    // An escaped quote does not open a quoted span.
    ctx.custom_command = Some(r"echo \' {model}".into());
    assert_eq!(
        build("custom", &ctx).unwrap().argv[2],
        r#"echo \' "${TB_MODEL}""#
    );
}
