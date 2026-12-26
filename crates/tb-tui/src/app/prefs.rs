use super::{KeyCode, KeyEvent, Line, State};
use crate::{
    charts::clip_text,
    launch::{ENGINES, FALLBACK_MODEL, HARNESSES},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use tb_core::{BaseDirs, RunDefaults, RunSpec};

const THEMES: [&str; 2] = ["dark", "light"];
const CHARTS: [&str; 3] = ["auto", "kitty", "braille"];
const METRICS: [&str; 5] = ["pass@1", "pass@k", "pass^k", "cost", "wall"];
const SCALES: [&str; 2] = ["linear", "log"];

// Persist only explicit launch overrides. Project defaults may differ on the next invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Preferences {
    theme: String,
    chart: String,
    k: Option<u32>,
    concurrency: Option<u32>,
    timeout_secs: Option<u64>,
    engine: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    matrix_metric: String,
    pareto_scale: String,
    preview_lines: usize,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: THEMES[0].into(),
            chart: CHARTS[0].into(),
            k: None,
            concurrency: None,
            timeout_secs: None,
            engine: None,
            harness: None,
            model: None,
            matrix_metric: METRICS[0].into(),
            pareto_scale: SCALES[1].into(),
            preview_lines: 2,
        }
    }
}

impl Preferences {
    fn path() -> PathBuf {
        BaseDirs::detect()
            .user_config_path()
            .with_file_name("tui.json")
    }
    fn read(path: &Path) -> anyhow::Result<Self> {
        let bytes = match fs::read(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            result => result?,
        };
        let prefs: Self = serde_json::from_slice(&bytes)?;
        prefs.validate()?;
        Ok(prefs)
    }
    fn save(&self, path: &Path) -> anyhow::Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        tb_core::atomic_write_json(path, self)?;
        Ok(())
    }
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            THEMES.contains(&self.theme.as_str())
                && CHARTS.contains(&self.chart.as_str())
                && METRICS.contains(&self.matrix_metric.as_str())
                && SCALES.contains(&self.pareto_scale.as_str()),
            "Invalid display setting"
        );
        anyhow::ensure!(self.preview_lines > 0, "Preview lines must be positive");
        anyhow::ensure!(
            self.k.is_none_or(|k| (1..=999).contains(&k)),
            "Attempts must be 1–999"
        );
        anyhow::ensure!(
            self.concurrency.is_none_or(|n| n <= 256),
            "Concurrency must be 1–256 or 0 for auto"
        );
        anyhow::ensure!(
            self.timeout_secs
                .is_none_or(|t| t == 0 || (10..=14400).contains(&t)),
            "Timeout must be 10–14400 seconds or 0 for task default"
        );
        for value in [&self.engine, &self.harness, &self.model]
            .into_iter()
            .flatten()
        {
            anyhow::ensure!(
                !value.trim().is_empty() && !value.contains(char::is_control),
                "Invalid launch default"
            );
        }
        Ok(())
    }
    fn spec(&self, defaults: &RunDefaults) -> RunSpec {
        let mut spec = RunSpec::from(defaults);
        spec.k = self.k.unwrap_or(spec.k);
        // Null inherits the project; zero explicitly clears its override.
        spec.concurrency = self.concurrency.or(spec.concurrency).filter(|&n| n != 0);
        spec.timeout_secs = self.timeout_secs.or(spec.timeout_secs).filter(|&n| n != 0);
        if let Some(engine) = &self.engine {
            spec.engine.clone_from(engine);
        }
        if let Some(harness) = &self.harness {
            spec.harnesses = vec![harness.clone()];
        }
        if let Some(model) = &self.model {
            spec.models = vec![model.clone()];
        }
        spec
    }
}

impl State {
    pub(super) fn launch_defaults(&self) -> RunSpec {
        self.prefs.spec(&self.defaults)
    }
    pub(super) fn load_prefs(&mut self) {
        match Preferences::read(&Preferences::path()) {
            Ok(prefs) => self.apply_prefs(prefs),
            Err(err) => {
                self.apply_prefs(Preferences::default());
                self.prefs_error = Some(format!("tui.json: {err}"));
            }
        }
    }
    fn apply_prefs(&mut self, prefs: Preferences) {
        self.light = prefs.theme == "light";
        self.graphics = prefs.chart == "kitty" || (prefs.chart == "auto" && self.auto_graphics);
        self.grid.metric = METRICS
            .iter()
            .position(|&m| m == prefs.matrix_metric)
            .unwrap_or_default();
        self.plot.log = prefs.pareto_scale == "log";
        self.timeline.preview = prefs.preview_lines;
        self.prefs = prefs;
        self.prefs_error = None;
        self.generation = self.generation.wrapping_add(1);
    }
    pub(super) fn settings_key(&mut self, key: &KeyEvent) {
        let Some(mut dialog) = self.settings.take() else {
            return;
        };
        if dialog.input.is_some() {
            dialog.edit(key);
        } else if key.matches("escape") {
            return;
        } else if key.matches("enter") {
            match dialog.draft.save(&dialog.path) {
                Ok(()) => {
                    self.apply_prefs(dialog.draft);
                    return;
                }
                Err(error) => dialog.error = Some(format!("Save failed: {error}")),
            }
        } else {
            dialog.key(self, key);
        }
        self.settings = Some(dialog);
    }
}

#[derive(Clone, Copy)]
enum Field {
    Theme,
    Chart,
    K,
    Concurrency,
    Timeout,
    Engine,
    Harness,
    Model,
    Metric,
    Scale,
    Preview,
}
use Field::*;
const FIELDS: [(Field, &str); 11] = [
    (Theme, "Theme"),
    (Chart, "Chart"),
    (K, "Attempts (k)"),
    (Concurrency, "Concurrency"),
    (Timeout, "Timeout (s)"),
    (Engine, "Engine"),
    (Harness, "Harness"),
    (Model, "Model"),
    (Metric, "Matrix metric"),
    (Scale, "Pareto scale"),
    (Preview, "Preview lines"),
];

pub(super) struct Settings {
    path: PathBuf,
    draft: Preferences,
    row: usize,
    input: Option<String>,
    error: Option<String>,
}

fn cycle(current: &str, choices: &[&str], delta: isize) -> String {
    let index = choices
        .iter()
        .position(|&v| v == current)
        .unwrap_or(if delta > 0 { choices.len() - 1 } else { 0 });
    choices[(index as isize + delta).rem_euclid(choices.len() as isize) as usize].into()
}

pub(super) fn input_tail(text: &str, width: usize) -> String {
    let start = text.chars().count().saturating_sub(width.saturating_sub(1));
    format!("{}▏", text.chars().skip(start).collect::<String>())
}

impl Settings {
    pub(super) fn open(s: &State) -> Self {
        let draft = Preferences {
            theme: THEMES[usize::from(s.light)].into(),
            matrix_metric: METRICS[s.grid.metric].into(),
            pareto_scale: SCALES[usize::from(s.plot.log)].into(),
            preview_lines: s.timeline.preview,
            ..s.prefs.clone()
        };
        Self {
            path: Preferences::path(),
            draft,
            row: 0,
            input: None,
            error: s.prefs_error.clone(),
        }
    }
    pub(super) fn hints(&self) -> &'static str {
        if self.input.is_some() {
            "Enter accept   Ctrl+U clear   Esc cancel"
        } else if matches!(
            FIELDS[self.row].0,
            K | Concurrency | Timeout | Model | Preview
        ) {
            "↑↓ field   ←→ change   i replace   Enter save   Esc cancel"
        } else {
            "↑↓ field   ←→ change   Enter save   Esc cancel"
        }
    }
    fn key(&mut self, s: &State, key: &KeyEvent) {
        self.error = None;
        let field = FIELDS[self.row].0;
        let p = &mut self.draft;
        let spec = p.spec(&s.defaults);
        if key.matches("up") || key.matches("k") || key.matches("shift+tab") {
            self.row = (self.row + FIELDS.len() - 1) % FIELDS.len();
        } else if key.matches("down") || key.matches("j") || key.matches("tab") {
            self.row = (self.row + 1) % FIELDS.len();
        } else if key.matches("backspace") {
            match field {
                K => p.k = None,
                Concurrency => p.concurrency = None,
                Timeout => p.timeout_secs = None,
                Engine => p.engine = None,
                Harness => p.harness = None,
                Model => p.model = None,
                _ => (),
            }
        } else if matches!(field, K | Concurrency | Timeout | Preview | Model) && key.matches("i") {
            self.input = Some(String::new());
        } else if let KeyCode::Char(c) = key.code
            && c.is_ascii_digit()
            && matches!(field, K | Concurrency | Timeout | Preview)
        {
            self.input = Some(c.to_string());
        } else {
            let d = if key.matches("left") || key.matches("h") || key.matches("-") {
                -1
            } else if key.matches("right")
                || key.matches("l")
                || key.matches("space")
                || key.matches("+")
            {
                1
            } else {
                return;
            };
            match field {
                Theme => p.theme = cycle(&p.theme, &THEMES, d),
                Chart => p.chart = cycle(&p.chart, &CHARTS, d),
                Metric => p.matrix_metric = cycle(&p.matrix_metric, &METRICS, d),
                Scale => p.pareto_scale = cycle(&p.pareto_scale, &SCALES, d),
                Engine => p.engine = Some(cycle(&spec.engine, &ENGINES, d)),
                Harness => p.harness = Some(cycle(&spec.harnesses[0], &HARNESSES, d)),
                K => p.k = Some(spec.k.saturating_add_signed(d as i32).clamp(1, 999)),
                Concurrency => {
                    p.concurrency = Some(
                        spec.concurrency
                            .unwrap_or(0)
                            .saturating_add_signed(d as i32)
                            .min(256),
                    )
                }
                Timeout => {
                    let seconds = spec
                        .timeout_secs
                        .unwrap_or(0)
                        .saturating_add_signed(60 * d as i64)
                        .min(14400);
                    p.timeout_secs = Some(if seconds < 10 { 0 } else { seconds })
                }
                Preview => p.preview_lines = p.preview_lines.saturating_add_signed(d).max(1),
                Model => {
                    let mut models = s.defaults.models.clone();
                    models.extend(s.data.trials.values().flatten().map(|t| t.model.clone()));
                    models.retain(|m| !m.trim().is_empty() && !m.contains(char::is_control));
                    models.sort();
                    models.dedup();
                    if models.is_empty() {
                        self.input = Some(String::new());
                    } else {
                        let choices: Vec<_> = models.iter().map(String::as_str).collect();
                        p.model = Some(cycle(
                            spec.models.first().map_or("", String::as_str),
                            &choices,
                            d,
                        ));
                    }
                }
            }
        }
    }
    fn edit(&mut self, key: &KeyEvent) {
        self.error = None;
        let input = self.input.as_mut().unwrap();
        let field = FIELDS[self.row].0;
        if key.matches("escape") {
            self.input = None;
        } else if key.matches("ctrl+u") {
            input.clear();
        } else if key.matches("backspace") {
            input.pop();
        } else if key.matches("enter") {
            let mut draft = self.draft.clone();
            match field {
                Model => draft.model = (!input.trim().is_empty()).then(|| input.trim().to_owned()),
                K => draft.k = Some(input.parse().unwrap_or(0)),
                Concurrency => draft.concurrency = Some(input.parse().unwrap_or(u32::MAX)),
                Timeout => draft.timeout_secs = Some(input.parse().unwrap_or(u64::MAX)),
                Preview => draft.preview_lines = input.parse().unwrap_or(0),
                _ => return,
            }
            match draft.validate() {
                Ok(()) => {
                    self.draft = draft;
                    self.input = None;
                }
                Err(e) => self.error = Some(e.to_string()),
            }
        } else if let KeyCode::Char(c) = key.code
            && !c.is_control()
            && (matches!(field, Model) || c.is_ascii_digit())
        {
            input.push(c);
        }
    }
    pub(super) fn render(&self, s: &State, w: usize, h: usize) -> Vec<Line> {
        let colors = s.palette();
        let p = &self.draft;
        let spec = p.spec(&s.defaults);
        let indent = " ".repeat(w.saturating_sub(72) / 2);
        let width = w.saturating_sub(2 * indent.len() + 2);
        let grouped = h >= FIELDS.len() + 9;
        let mut lines = vec![vec![]; h.saturating_sub(FIELDS.len() + 9) / 2];
        if h >= 4 {
            lines.push(vec![
                (format!("{indent}  Settings"), colors.ink),
                ("   ·   tui.json".into(), colors.muted),
            ]);
            lines.push(vec![]);
        }
        let room = h.saturating_sub(lines.len() + usize::from(h > 1));
        for (i, (field, label)) in FIELDS
            .iter()
            .enumerate()
            .skip((self.row + 1).saturating_sub(room))
            .take(room)
        {
            if grouped
                && let Some(section) = match field {
                    Theme => Some("Display"),
                    K => Some("Launch defaults"),
                    Metric => Some("Views"),
                    _ => None,
                }
            {
                if i > 0 {
                    lines.push(vec![]);
                }
                lines.push(vec![(format!("{indent}  {section}"), colors.accent)]);
            }
            let active = i == self.row;
            let overridden = grouped
                && width >= 48
                && !(active && self.input.is_some())
                && match field {
                    K => p.k.is_some(),
                    Concurrency => p.concurrency.is_some(),
                    Timeout => p.timeout_secs.is_some(),
                    Engine => p.engine.is_some(),
                    Harness => p.harness.is_some(),
                    Model => p.model.is_some(),
                    _ => false,
                };
            let available = width.saturating_sub(18 + 10 * usize::from(overridden));
            let value = if active && let Some(text) = &self.input {
                input_tail(text, available)
            } else {
                match field {
                    Theme => p.theme.clone(),
                    Chart => p.chart.clone(),
                    K => spec.k.to_string(),
                    Concurrency => spec
                        .concurrency
                        .map_or_else(|| "auto".into(), |n| n.to_string()),
                    Timeout => spec
                        .timeout_secs
                        .map_or_else(|| "task default".into(), |t| t.to_string()),
                    Engine => spec.engine.clone(),
                    Harness => spec.harnesses.join(", "),
                    Model if spec.models.is_empty() => FALLBACK_MODEL.into(),
                    Model => spec.models.join(", "),
                    Metric => p.matrix_metric.clone(),
                    Scale => p.pareto_scale.clone(),
                    Preview => p.preview_lines.to_string(),
                }
            };
            let (mark, color) = if active {
                ("› ", colors.accent)
            } else {
                ("  ", colors.muted)
            };
            let value = clip_text(&value.replace(char::is_control, " "), available);
            let mut line = vec![
                (format!("{indent}{mark}{label:<18}"), color),
                (
                    format!("{value:<available$}"),
                    if active { colors.accent } else { colors.ink },
                ),
            ];
            if overridden {
                line.push(("  override".into(), colors.muted));
            }
            lines.push(line);
        }
        if lines.len() + 1 < h {
            lines.push(vec![]);
        }
        let (note, color) = if let Some(error) = &self.error {
            (error.as_str(), colors.warn)
        } else {
            let note = match FIELDS[self.row].0 {
                Theme => "Theme changes take effect when you save.",
                Chart => "Auto detects terminal graphics support.",
                K => "1–999 attempts per task and configuration",
                Concurrency => "0 auto   1–256 workers",
                Timeout => "0 task default   10–14400 seconds",
                Model => "Use a model ID or cycle through recent models.",
                Harness | Engine => "Applies to new runs only.",
                Metric => "Starting metric for the run matrix.",
                Scale => "Starting axis scale for the Pareto chart.",
                Preview => "Number of lines shown in each trace preview.",
            };
            (note, colors.muted)
        };
        let reset = if self.error.is_none()
            && self.input.is_none()
            && matches!(
                FIELDS[self.row].0,
                K | Concurrency | Timeout | Engine | Harness | Model
            ) {
            "   Backspace reset"
        } else {
            ""
        };
        lines.push(vec![(
            format!(
                "{indent}  {}",
                clip_text(
                    &format!("{note}{reset}").replace(char::is_control, " "),
                    width
                )
            ),
            color,
        )]);
        lines.truncate(h);
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentui::testing::TestApp;

    #[test]
    fn long_model_edit_shows_cursor_and_reset_restores_inheritance() {
        for (w, h) in [(96, 28), (120, 36)] {
            let app = TestApp::new(w, h);
            let ui = crate::app::mount(&app, State::default());
            app.press(",");
            for _ in 0..7 {
                app.press("tab");
            }
            app.press("i");
            app.type_text(&format!("provider/{}-variant", "a".repeat(90)));
            let contains = |text: &str| {
                let frame = app.render();
                (0..h).any(|i| frame.row(i.into()).contains(text))
            };
            assert!(contains("-variant▏"));
            app.press("enter");
            assert!(contains("override"));
            app.press("backspace");
            assert!(!contains("override"));
            app.press("escape");
            assert!(ui.borrow().state.launch_defaults().models.is_empty());
        }
    }

    #[test]
    fn settings_round_trip_into_views_and_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tetrabench/tui.json");
        let app = TestApp::new(80, 24);
        let ui = crate::app::mount(&app, State::default());
        for key in [
            ",", "l", "j", "l", "j", "3", "enter", "j", "8", "enter", "j", "9", "0", "enter", "j",
            "l", "j", "l", "j", "i",
        ] {
            app.press(key);
        }
        app.type_text("discard");
        app.press("ctrl+u");
        app.type_text("org/q-model");
        for key in ["enter", "j", "h", "j", "l", "j", "l"] {
            app.press(key);
        }
        let draft = ui.borrow().state.settings.as_ref().unwrap().draft.clone();
        ui.borrow_mut().state.settings.as_mut().unwrap().path = path.clone();
        app.press("enter");
        assert!(ui.borrow().state.settings.is_none());
        assert!(ui.borrow().state.light);
        let prefs = Preferences::read(&path).unwrap();
        assert_eq!(prefs, draft);
        let mut s = State::default();
        s.apply_prefs(prefs);
        assert!(s.light && s.graphics && !s.plot.log);
        assert_eq!((s.grid.metric, s.timeline.preview), (4, 3));
        let spec = s.launch_defaults();
        assert_eq!(
            (spec.k, spec.concurrency, spec.timeout_secs),
            (3, Some(8), Some(90))
        );
        assert_eq!(spec.engine, "local-ns");
        assert_eq!(spec.harnesses, ["claude-code"]);
        assert_eq!(spec.models, ["org/q-model"]);
    }

    #[test]
    fn partial_settings_inherit_and_invalid_write_preserves_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tui.json");
        assert_eq!(Preferences::read(&path).unwrap(), Preferences::default());
        fs::write(&path, r#"{"theme":"light","chart":"braille"}"#).unwrap();
        let mut prefs = Preferences::read(&path).unwrap();
        let defaults = RunDefaults {
            attempts: 7,
            models: vec!["a".into(), "b".into()],
            ..RunDefaults::default()
        };
        assert_eq!(prefs.spec(&defaults), RunSpec::from(&defaults));
        prefs.preview_lines = 0;
        assert!(prefs.save(&path).is_err());
        assert_eq!(Preferences::read(&path).unwrap().theme, "light");
        fs::write(&path, r#"{"k":0}"#).unwrap();
        assert!(Preferences::read(&path).is_err());
    }

    #[test]
    fn explicit_auto_clears_project_limits_without_serializing_zero_to_the_daemon() {
        let defaults = RunDefaults {
            timeout_secs: Some(900),
            ..Default::default()
        };
        let prefs = Preferences {
            concurrency: Some(0),
            timeout_secs: Some(0),
            preview_lines: 12,
            ..Default::default()
        };
        prefs.validate().unwrap();
        let spec = prefs.spec(&defaults);
        assert_eq!((spec.concurrency, spec.timeout_secs), (None, None));
    }
}
