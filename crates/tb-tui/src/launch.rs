//! Shared run controls for the inline picker and the cockpit. No terminal I/O.
use tb_core::{BaseDirs, RunDefaults, RunSpec};

pub(crate) const HARNESSES: [&str; 6] =
    ["opencode", "claude-code", "codex", "pi", "oracle", "custom"];
pub(crate) const ENGINES: [&str; 6] = ["docker", "local-ns", "modal", "ssh", "plugin", "harbor"];
pub(crate) const FALLBACK_MODEL: &str = "~deepseek/deepseek-flash-latest";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Harness,
    Model,
    Engine,
    Attempts,
    Mod,
}
use Field::*;
pub const FIELDS: [Field; 5] = [Harness, Model, Engine, Attempts, Mod];
impl Field {
    pub fn label(self) -> &'static str {
        match self {
            Harness => "Harness",
            Model => "Model",
            Engine => "Engine",
            Attempts => "Attempts",
            Mod => "Mod",
        }
    }
}

pub struct RunForm {
    defaults: RunDefaults,
    choices: [Vec<String>; 5],
    current: [usize; 5],
}

impl RunForm {
    pub fn new(defaults: &RunDefaults, recent: impl IntoIterator<Item = String>) -> Self {
        let mut form = Self {
            defaults: defaults.clone(),
            current: [0; 5],
            choices: [
                HARNESSES.map(String::from).into(),
                vec![],
                ENGINES.map(String::from).into(),
                vec![defaults.attempts.to_string()],
                vec!["none".into()],
            ],
        };
        for model in defaults
            .models
            .iter()
            .cloned()
            .chain([FALLBACK_MODEL.into()])
            .chain(recent)
        {
            if !model.trim().is_empty() && !model.contains(char::is_control) {
                form.set(Model, &model);
            }
        }
        let dotagents = BaseDirs::detect().home.join("Programming/dotagents");
        if dotagents.is_dir() {
            form.set(Mod, &dotagents.to_string_lossy());
        }
        form.current = [0; 5];
        form.set(Harness, &defaults.harness);
        form.set(Engine, defaults.engine.as_str());
        form
    }
    pub fn set(&mut self, field: Field, value: &str) {
        let options = &mut self.choices[field as usize];
        if field == Attempts {
            if let Ok(n) = value.parse::<u32>()
                && n > 0
            {
                options[0] = n.to_string();
            }
            return;
        }
        self.current[field as usize] =
            options.iter().position(|s| s == value).unwrap_or_else(|| {
                options.push(value.into());
                options.len() - 1
            });
    }
    pub fn cycle(&mut self, field: Field, delta: isize) {
        if !self.editable(field) {
            return;
        }
        let i = field as usize;
        if field == Attempts {
            let n = self.spec_attempts() as usize;
            self.choices[i][0] = n.saturating_add_signed(delta).clamp(1, 999).to_string();
            return;
        }
        self.current[i] =
            (self.current[i] as isize + delta).rem_euclid(self.choices[i].len() as isize) as usize;
    }
    pub fn editable(&self, field: Field) -> bool {
        let harness = &self.choices[Harness as usize][self.current[Harness as usize]];
        match field {
            Model => harness != "oracle",
            Mod => !matches!(harness.as_str(), "oracle" | "custom"),
            _ => true,
        }
    }
    pub fn value(&self, field: Field) -> &str {
        if !self.editable(field) {
            return if field == Mod { "none" } else { "—" };
        }
        let i = field as usize;
        &self.choices[i][self.current[i]]
    }
    fn spec_attempts(&self) -> u32 {
        self.value(Attempts).parse().expect("numeric attempts")
    }
    pub fn spec(&self, targets: &[String]) -> RunSpec {
        let oracle = self.value(Harness) == "oracle";
        RunSpec {
            tasks: targets.to_vec(),
            harnesses: vec![self.value(Harness).into()],
            models: if oracle {
                vec![]
            } else {
                vec![self.value(Model).into()]
            },
            engine: self.value(Engine).into(),
            k: self.spec_attempts(),
            mods: vec![self.value(Mod).into()],
            ..RunSpec::from(&self.defaults)
        }
    }
}

/// Quote literal arguments, including leading tildes in model identifiers.
pub(crate) fn quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@_./:-,+=".contains(&b))
    {
        s.into()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

pub fn command(spec: &RunSpec, extra: &[String]) -> String {
    command_with_defaults(spec, extra, None)
}

fn command_with_defaults(
    spec: &RunSpec,
    extra: &[String],
    defaults: Option<&RunDefaults>,
) -> String {
    let mut args = vec!["tb".to_owned(), "run".into()];
    args.extend(spec.tasks.iter().cloned());
    let mut axes = Vec::new();
    if spec.harnesses.len() > 1 {
        axes.push(format!("harness={}", spec.harnesses.join(",")));
    } else if spec.harnesses == ["oracle"] {
        args.push("--oracle".into());
    } else if let Some(agent) = spec.harnesses.first()
        && defaults.is_none_or(|d| d.harness != *agent)
    {
        args.extend(["--harness".into(), agent.clone()]);
    }
    for model in &spec.models {
        args.extend(["--model".into(), model.clone()]);
    }
    if defaults.is_none_or(|d| d.engine.as_str() != spec.engine) {
        args.extend(["--engine".into(), spec.engine.clone()]);
    }
    if defaults.is_none_or(|d| d.attempts != spec.k) {
        args.extend(["-k".into(), spec.k.to_string()]);
    }
    if spec.mods.len() > 1 {
        axes.push(format!("mod={}", spec.mods.join(",")));
    } else if let Some(layer) = spec.mods.first() {
        args.extend(["--mod".into(), layer.clone()]);
    }
    if !axes.is_empty() {
        args.extend(["--matrix".into(), axes.join(";")]);
    }
    args.extend_from_slice(extra);
    args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
}

/// One alternative per entry. Split query keys before escaping literal values:
/// the daemon splits layers on '+' and decodes only after parsing the query.
pub(crate) fn mod_variant(input: &str) -> Result<String, &'static str> {
    let (path, query) = input.split_once('?').unwrap_or((input, ""));
    if path.is_empty() || (path == "none" && !query.is_empty()) {
        return Err("Expected a mod source before overrides");
    }
    let path = tb_core::expand_tilde(std::path::Path::new(path), &BaseDirs::detect().home);
    let mut out = path
        .to_string_lossy()
        .replace('%', "%25")
        .replace('+', "%2B")
        .replace(',', "%2C")
        .replace(';', "%3B");
    let mut rest = query;
    let mut separator = '?';
    while !rest.is_empty() {
        let Some((key, tail)) = rest.split_once('=') else {
            return Err("Expected disable=, enable=, set= or strip-missing-secrets=");
        };
        let end = tail
            .match_indices('&')
            .find(|(i, _)| {
                ["disable=", "enable=", "set=", "strip-missing-secrets="]
                    .iter()
                    .any(|k| tail[i + 1..].starts_with(k))
            })
            .map_or(tail.len(), |(i, _)| i);
        let value = &tail[..end];
        rest = tail.get(end + 1..).unwrap_or_default();
        match key {
            "disable" | "enable" if !value.is_empty() => {}
            "set" if value.split_once('=').is_some_and(|(k, _)| !k.is_empty()) => {}
            "strip-missing-secrets" if matches!(value, "true" | "false") => {}
            _ => return Err("Use ?disable=skill:name&set=key=value&strip-missing-secrets=true"),
        }
        out.push(separator);
        out.push_str(key);
        out.push('=');
        out.push_str(
            &value
                .replace('%', "%25")
                .replace('+', "%2B")
                .replace('&', "%26")
                .replace(',', "%2C")
                .replace(';', "%3B"),
        );
        separator = '&';
    }
    Ok(out)
}

pub(crate) fn preview(spec: &RunSpec, defaults: &RunDefaults) -> String {
    let mut extra = vec![];
    if let Some(n) = spec.concurrency
        && n != defaults.concurrency
    {
        extra.extend(["-j".into(), n.to_string()]);
    }
    if let Some(n) = spec.timeout_secs
        && spec.timeout_secs != defaults.timeout_secs
    {
        extra.extend(["--timeout".into(), n.to_string()]);
    }
    if !spec.name.is_empty() {
        extra.extend(["--name".into(), spec.name.clone()]);
    }
    for tag in spec.tags.iter().filter(|t| !defaults.tags.contains(t)) {
        extra.extend(["--tag".into(), tag.clone()]);
    }
    if spec.notify {
        extra.push("--notify".into());
    }
    let mut text = command_with_defaults(spec, &extra, Some(defaults));
    if let Some(profile) = &spec.profile {
        text.push_str(&format!(" # approximate: profile {profile} is TUI-only"));
    }
    text.replace(char::is_control, " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_picker_steps_attempts_without_presets() {
        let mut form = RunForm::new(&RunDefaults::default(), []);
        for (step, expected) in [(1, 2), (5, 7), (-5, 2), (-5, 1), (1000, 999)] {
            form.cycle(Attempts, step);
            assert_eq!(form.spec(&[]).k, expected);
        }
        form.set(Attempts, "32");
        form.cycle(Attempts, -1);
        assert_eq!(form.spec(&[]).k, 31);
    }

    #[test]
    fn compact_preview_omits_only_config_defaults() {
        let defaults = RunDefaults::default();
        let mut spec = RunSpec {
            tasks: vec!["cow-snapshot-leak".into()],
            models: vec![FALLBACK_MODEL.into()],
            mods: vec!["none".into()],
            ..RunSpec::from(&defaults)
        };
        let text = preview(&spec, &defaults);
        assert_eq!(
            text,
            "tb run cow-snapshot-leak --model '~deepseek/deepseek-flash-latest' --mod none"
        );
        spec.k = 8;
        spec.harnesses = vec!["codex".into()];
        spec.engine = "ssh".into();
        let text = preview(&spec, &defaults);
        assert!(text.contains("--harness codex"));
        assert!(text.contains("--engine ssh -k 8"));
    }

    #[test]
    fn mod_delimiters_cannot_inject_layers_or_axes() {
        let variant = mod_variant(
            "/mods/x+y%?disable=mcp:a&enable=skill:b&set=foo=a+b&c,d;e%&strip-missing-secrets=true",
        )
        .unwrap();
        assert_eq!(
            variant,
            "/mods/x%2By%25?disable=mcp:a&enable=skill:b&set=foo=a%2Bb%26c%2Cd%3Be%25&strip-missing-secrets=true"
        );
        assert!(mod_variant("/mods?set=missing").is_err());
        assert!(mod_variant("/mods?strip-missing-secrets=yes").is_err());
        assert!(mod_variant("?disable=skill:x").is_err());
    }

    #[test]
    fn preview_uses_one_matrix_and_shell_quotes_each_argument() {
        let spec = RunSpec {
            tasks: vec!["@all".into()],
            models: ["~model", "a b"].map(String::from).into(),
            harnesses: ["opencode", "codex"].map(String::from).into(),
            mods: ["none", "/mods?set=foo=a%2Bb"].map(String::from).into(),
            name: "user's run".into(),
            tags: vec!["nightly".into()],
            concurrency: Some(17),
            timeout_secs: Some(600),
            notify: true,
            ..Default::default()
        };
        assert_eq!(
            preview(&spec, &RunDefaults::default()),
            "tb run @all --model '~model' --model 'a b' --engine local-ns --matrix 'harness=opencode,codex;mod=none,/mods?set=foo=a%2Bb' -j 17 --timeout 600 --name 'user'\\''s run' --tag nightly --notify"
        );
    }
}
