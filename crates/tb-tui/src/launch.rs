//! Shared run controls for the inline picker and the cockpit. No terminal I/O.
use tb_core::{BaseDirs, RunDefaults, RunSpec};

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
                ["opencode", "claude-code", "codex", "pi", "oracle", "custom"]
                    .map(String::from)
                    .into(),
                vec![],
                ["docker", "local-ns", "modal", "ssh"]
                    .map(String::from)
                    .into(),
                ["1", "3", "5"].map(String::from).into(),
                vec!["none".into()],
            ],
        };
        for model in defaults
            .models
            .iter()
            .cloned()
            .chain(["~deepseek/deepseek-flash-latest".into()])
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
        form.set(Attempts, &defaults.attempts.to_string());
        form
    }
    pub fn set(&mut self, field: Field, value: &str) {
        let options = &mut self.choices[field as usize];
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
            k: self.value(Attempts).parse().expect("numeric attempts"),
            mods: vec![self.value(Mod).into()],
            ..RunSpec::from(&self.defaults)
        }
    }
}

/// Quote literal arguments, including leading tildes in model identifiers.
fn quote(s: &str) -> String {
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
    let mut args = vec!["tb".to_owned(), "run".into()];
    args.extend(spec.tasks.iter().cloned());
    if spec.harnesses == ["oracle"] {
        args.push("--oracle".into());
    } else {
        args.extend(["--harness".into(), spec.harnesses[0].clone()]);
    }
    for model in &spec.models {
        args.extend(["--model".into(), model.clone()]);
    }
    args.extend([
        "--engine".into(),
        spec.engine.clone(),
        "-k".into(),
        spec.k.to_string(),
    ]);
    for layer in &spec.mods {
        args.extend(["--mod".into(), layer.clone()]);
    }
    args.extend_from_slice(extra);
    args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
}
