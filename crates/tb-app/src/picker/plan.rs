//! The CLI composes repeated --mod flags into one stack. Only a matrix axis
//! creates alternatives. The daemon instead expects a vector of complete stacks.
use super::*;
use tb_core::RunSpec;

pub(crate) fn shell(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./~-".contains(&b))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn wire_stack(stack: &str, params: &[(&str, &str)]) -> String {
    if stack == "none" {
        return stack.to_owned();
    }
    let mut layers: Vec<_> = stack
        .split('+')
        .map(|l| {
            let (path, query) = l.split_once('?').unwrap_or((l, ""));
            let mut path = home(path)
                .replace('%', "%25")
                .replace('+', "%2B")
                .replace('?', "%3F");
            if !query.is_empty() {
                path.push('?');
                path.push_str(query);
            }
            path
        })
        .collect();
    if let Some(last) = layers.last_mut() {
        for &(key, value) in params {
            last.push(if last.contains('?') { '&' } else { '?' });
            let value = value
                .replace('%', "%25")
                .replace('+', "%2B")
                .replace('&', "%26");
            last.push_str(&format!("{key}={value}"));
        }
    }
    layers.join("+")
}

impl NewRun {
    /// Count the catalogue union, then apply global tag filters as discover_tasks does.
    /// Paths and unknown selectors require daemon discovery, never guess their size.
    pub fn count(&self, data: &Dataset) -> (usize, bool) {
        let targets = self.targets();
        if targets.is_empty() {
            return (0, false);
        }
        let mut include = vec![];
        let mut exclude = vec![];
        let mut groups = vec![];
        for t in &targets {
            if let Some(tag) = t.strip_prefix("tag:") {
                include.push(tag);
            } else if let Some(tag) = t.strip_prefix("!tag:") {
                exclude.push(tag);
            } else {
                groups.push(t.as_str());
            }
        }
        let matches = |t: &TaskInfo, g: &str| {
            g == "@all" || g.strip_prefix('@') == Some(&t.suite) || g == t.id
        };
        let pending = data.tasks.is_empty()
            || groups
                .iter()
                .any(|g| !data.tasks.iter().any(|t| matches(t, g)));
        let n = data
            .tasks
            .iter()
            .filter(|t| {
                let has = |x: &&str| t.tags.iter().any(|tag| tag.eq_ignore_ascii_case(x));
                (groups.is_empty() || groups.iter().any(|g| matches(t, g)))
                    && (include.is_empty() || include.iter().any(has))
                    && !exclude.iter().any(has)
            })
            .count();
        (n, pending)
    }

    /// Trials the run will start, when the catalogue can say how many tasks it covers.
    pub fn trial_total(&self, data: &Dataset) -> Option<usize> {
        let (tasks, pending) = self.count(data);
        let s = self.spec();
        let per_task =
            s.k as usize * s.models.len().max(1) * s.harnesses.len() * s.mods.len().max(1);
        (!pending).then_some(tasks * per_task)
    }

    /// The run as a product: `4 models × 4 tasks × k=1 = 16 trials · docker`.
    pub fn trials(&self, data: &Dataset) -> String {
        let (tasks, pending) = self.count(data);
        let s = self.spec();
        let axis = |size: usize, label: &str| {
            let plural = match (size, label) {
                (1, _) => "",
                (_, "harness") => "es",
                _ => "s",
            };
            format!("{size} {label}{plural}")
        };
        let mut axes = vec![];
        if !s.models.is_empty() {
            axes.push(axis(s.models.len(), "model"));
        }
        axes.push(if pending {
            "tasks".to_owned()
        } else {
            axis(tasks, "task")
        });
        if s.harnesses.len() > 1 {
            axes.push(axis(s.harnesses.len(), "harness"));
        }
        if s.mods.len() > 1 {
            axes.push(axis(s.mods.len(), "mod"));
        }
        axes.push(format!("k={}", s.k));
        match self.trial_total(data) {
            Some(n) => format!(
                "{} = {n} trial{} \u{b7} {}",
                axes.join(" \u{d7} "),
                if n == 1 { "" } else { "s" },
                s.engine
            ),
            None => format!(
                "{} \u{b7} {} \u{b7} task discovery pending",
                axes.join(" \u{d7} "),
                s.engine
            ),
        }
    }

    /// The path a discovered mod stands for.
    fn mod_path_of(&self, name: &str) -> Option<&str> {
        let known = self.catalog.body.mods.iter().find(|m| m.name == name);
        match known.and_then(|m| m.path.as_deref()) {
            Some(path) => Some(path),
            None if name == "dotagents" => Some(DOTAGENTS),
            None => None,
        }
    }

    fn stacks(&self) -> Vec<&str> {
        if !self.takes_model() {
            return vec![];
        }
        let base = match self.mods.as_str() {
            "none" => "none",
            CUSTOM_MOD => self.mod_path.text.trim(),
            name => self.mod_path_of(name).unwrap_or(name),
        };
        std::iter::once(base)
            .chain(self.alternatives.iter().map(|a| a.text.trim()))
            .collect()
    }

    fn params(&self) -> Vec<(&'static str, &str)> {
        let mut params = vec![];
        if self.stacks().iter().all(|s| *s == "none") {
            return params;
        }
        for (key, input) in [("disable", &self.disable), ("enable", &self.enable)] {
            for item in input
                .text
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                params.push((key, item));
            }
        }
        let set = self.set.text.trim();
        if !set.is_empty() {
            params.push(("set", set));
        }
        if self.strip {
            params.push(("strip-missing-secrets", "true"));
        }
        params
    }

    pub fn command(&self) -> String {
        self.command_parts().join(" ")
    }

    pub fn command_parts(&self) -> Vec<String> {
        Self::format_command(&self.spec(), &self.targets(), &self.stacks(), self.params())
    }

    pub(crate) fn replay(spec: &RunSpec) -> String {
        let stacks = spec.mods.iter().map(String::as_str).collect::<Vec<_>>();
        Self::format_command(spec, &spec.tasks, &stacks, vec![]).join(" ")
    }

    fn format_command(
        spec: &RunSpec,
        targets: &[String],
        stacks: &[&str],
        params: Vec<(&str, &str)>,
    ) -> Vec<String> {
        let mut parts = vec!["tb run".to_string()];
        parts.extend(targets.iter().map(|s| shell(s)));
        let mut axes = vec![];
        match spec.harnesses.as_slice() {
            [one] if one == "oracle" => parts.push("--oracle".into()),
            [one] => parts.push(format!("--harness {}", shell(one))),
            many => axes.push(format!("agent={}", many.join(","))),
        }
        for model in &spec.models {
            parts.push(format!("--model {}", shell(model)));
        }
        match stacks {
            [] => (),
            [one] => parts.push(format!("--mod {}", shell(one))),
            many => axes.push(format!("mod={}", many.join(","))),
        }
        if !axes.is_empty() {
            parts.push(format!("--matrix {}", shell(&axes.join(";"))));
        }
        for (key, v) in params {
            parts.push(if key == "strip-missing-secrets" {
                format!("--mod-{key}")
            } else {
                format!("--mod-{key} {}", shell(v))
            });
        }
        parts.push(format!("--engine {}", shell(&spec.engine)));
        parts.push(format!("-k {}", spec.k));
        if let Some(j) = spec.concurrency {
            parts.push(format!("-j {j}"));
        }
        if let Some(t) = spec.timeout_secs {
            parts.push(format!("--timeout {t}"));
        }
        for tag in &spec.tags {
            parts.push(format!("--tag {}", shell(tag)));
        }
        if spec.notify {
            parts.push("--notify".into());
        }
        if !spec.name.is_empty() {
            parts.push(format!("--name {}", shell(&spec.name)));
        }
        parts
    }

    pub fn spec(&self) -> RunSpec {
        let targets = self.targets();
        let name = match (self.name.text.trim(), targets.as_slice()) {
            ("", [one]) => bare(one).to_owned(),
            ("", [first, rest @ ..]) => format!("{}+{}", bare(first), rest.len()),
            (name, _) => name.to_owned(),
        };
        let params = self.params();
        let profile = self.profile.text.trim();
        RunSpec {
            name,
            tasks: targets.into_iter().filter(|t| t != "@all").collect(),
            harnesses: self.harnesses().map(str::to_owned).collect(),
            models: if self.takes_model() {
                self.models.clone()
            } else {
                vec![]
            },
            mods: self
                .stacks()
                .into_iter()
                .map(|s| wire_stack(s, &params))
                .collect(),
            engine: self.engine.clone(),
            k: self.k.value().round() as u32,
            concurrency: (!self.auto).then(|| self.concurrency.value().round() as u32),
            timeout_secs: (!self.task_default).then(|| self.timeout.value().round() as u64),
            notify: self.notify,
            profile: (!profile.is_empty()).then(|| profile.to_owned()),
            tags: self.tags.tags.clone(),
            ..Default::default()
        }
    }

    fn stack_error(&self) -> Option<(String, &'static str)> {
        let stacks = self.stacks();
        let mods = self.spec().mods;
        for (i, stack) in stacks.iter().enumerate() {
            let input = || {
                if i == 0 {
                    crate::overlays::MOD_INPUT.to_owned()
                } else {
                    format!("stack-{}-input", i - 1)
                }
            };
            if stacks.len() > 1 && stack.contains([',', ';']) {
                return Some((input(), "Matrix paths cannot contain commas or semicolons."));
            }
            for layer in stack.split('+') {
                let (path, query) = layer.split_once('?').unwrap_or((layer, ""));
                if path.trim().is_empty() {
                    return Some((input(), NO_MOD));
                }
                for param in query.split('&').filter(|p| !p.is_empty()) {
                    match param.split_once('=') {
                        Some(("strip-missing-secrets", "true" | "false")) => (),
                        Some(("disable" | "enable" | "set", value)) if !value.is_empty() => (),
                        _ => {
                            return Some((
                                input(),
                                "Use disable, enable, set or strip-missing-secrets.",
                            ));
                        }
                    }
                }
            }
            if mods[..i].contains(&mods[i]) {
                return Some((input(), "Use distinct mod stacks."));
            }
        }
        if self.params().iter().any(|(k, v)| {
            *k == "set"
                && v.split_once('=')
                    .is_none_or(|(key, _)| key.trim().is_empty())
        }) {
            return Some(("mod-set-input".into(), "Set needs path=value."));
        }
        None
    }

    pub fn current_mod_error(&self) -> Option<&'static str> {
        self.mod_error
            .and_then(|_| self.stack_error().map(|(_, msg)| msg))
    }

    /// A collapsed editor still runs the full draft. Flag anything the simple
    /// controls cannot show, including the profile omitted from the CLI.
    pub fn has_advanced_options(&self, defaults: &crate::settings::Defaults) -> bool {
        let spec = self.spec();
        spec.harnesses.len() > 1
            || spec.mods.len() > 1
            || !self.params().is_empty()
            || spec.profile.is_some()
            || !self.name.text.trim().is_empty()
            || !spec.tags.is_empty()
            || spec.notify != defaults.notify
            || spec.timeout_secs != defaults.timeout
            || spec.concurrency != defaults.concurrency
    }

    pub fn error_input(&self) -> String {
        if self.error == Some(NO_TARGET) {
            return crate::overlays::FILTER_INPUT.into();
        }
        if self.error.is_some() {
            return crate::overlays::MODEL_INPUT.into();
        }
        self.stack_error()
            .map_or_else(|| crate::overlays::MOD_INPUT.to_owned(), |(input, _)| input)
    }

    pub fn check(&mut self) -> bool {
        self.error = if self.targets().is_empty() {
            Some(NO_TARGET)
        } else if self.takes_model() && self.models.is_empty() {
            Some(NO_MODEL)
        } else {
            None
        };
        self.mod_error = self.stack_error().map(|(input, msg)| {
            if input != crate::overlays::MOD_INPUT {
                self.advanced = true;
            }
            msg
        });
        self.error.is_none() && self.mod_error.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    #[test]
    fn matrix_count_and_wire_match_the_actual_cartesian_expansion() {
        let data = demo::dataset();
        let mut n = NewRun::default();
        n.only_task(&data.tasks[0].id);
        n.adopt(demo::catalog(), &crate::settings::Defaults::default());
        n.demo_matrix();
        n.k.set(10.);
        n.alternatives[0] = TextEdit::new("./base?disable=skill:a+./top?enable=mcp:b");
        n.set = TextEdit::new("flag=a+b&c%20");
        n.strip = true;
        n.enable = TextEdit::new("mcp:c, skill:d");
        n.profile = TextEdit::new("personal");
        n.name = TextEdit::new("don't $expand");
        assert!(n.check());
        let s = n.spec();
        assert_eq!(s.expand("preview").unwrap().len(), 80);
        assert_eq!(
            n.trials(&data),
            "2 models × 1 task × 2 harnesses × 2 mods × k=10 = 80 trials · docker"
        );
        assert_eq!(s.profile.as_deref(), Some("personal"));
        assert_eq!(
            s.mods,
            [
                "none",
                "./base?disable=skill:a+./top?enable=mcp:b&disable=skill:critique&enable=mcp:c&enable=skill:d&set=flag=a%2Bb%26c%2520&strip-missing-secrets=true"
            ]
        );
        let cli = n.command();
        assert!(!cli.contains("personal"));
        assert!(cli.contains(
            "--matrix 'agent=opencode,codex;mod=none,./base?disable=skill:a+./top?enable=mcp:b'"
        ));
        assert!(cli.contains("--mod-set 'flag=a+b&c%20' --mod-strip-missing-secrets"));
        assert!(cli.contains(r"--tag ablation --notify --name 'don'\''t $expand'"));
    }

    #[test]
    fn bad_variants_reopen_advanced_and_focus_the_problem() {
        let mut n = NewRun::default();
        n.only_task("x");
        for bad in [
            "none",
            "./base+",
            "./a?oops=1",
            "./a?strip-missing-secrets=no",
            "a,b",
        ] {
            n.advanced = false;
            n.alternatives = vec![TextEdit::new(bad)];
            assert!(!n.check(), "{bad}");
            assert!(n.advanced);
            assert_eq!(n.error_input(), "stack-0-input");
        }
        n.alternatives.clear();
        n.toggle_harness("custom");
        n.toggle_harness("opencode");
        assert!(n.check());
        assert_eq!(n.spec().harnesses, ["custom"]);
        assert!(n.spec().models.is_empty());
    }

    #[test]
    fn bounded_limits_and_inherited_values_are_distinct() {
        let mut n = NewRun::default();
        n.apply_defaults(&crate::settings::Defaults {
            k: 1000,
            timeout: Some(1),
            concurrency: Some(257),
            ..Default::default()
        });
        let s = n.spec();
        assert_eq!(
            (s.k, s.timeout_secs, s.concurrency),
            (999, Some(10), Some(256))
        );
        n.auto = true;
        n.task_default = true;
        assert!(!n.command().contains("-j "));
        assert!(!n.command().contains("--timeout"));
    }
}
