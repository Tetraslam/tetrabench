//! The run being composed in the new-run sheet: which tasks, which models, which runtime.
//! Nothing here draws; `overlays` does that.

mod plan;
pub(crate) use plan::shell;
use rune::{TextEdit, Tx};
use rune_ui::{ScrubNumber, TagInput};
use tb_core::{CatalogHarness, CatalogMod, CatalogModel, CatalogPack, CatalogResponse};

use crate::app::{ENGINES, HARNESSES};
use crate::data::{Catalog, Dataset, TaskInfo};

/// The model a fresh install's settings name, until the daemon says what it runs.
pub const MODELS: [&str; 1] = ["~deepseek/deepseek-flash-latest"];
pub const DOTAGENTS: &str = "~/Programming/dotagents";
/// The mod choice that takes a typed path.
pub const CUSTOM_MOD: &str = "custom";
/// The family filter that keeps models a run has used.
pub const RECENT: &str = "Recent";
/// The suite a first run opens on.
const FIRST_SUITE: &str = "systems-hard";

pub const NO_TARGET: &str = "Pick a task or suite, or enter a selector.";
pub const NO_MODEL: &str = "Choose at least one model.";
pub const NO_MOD: &str = "Enter a mod path.";

pub struct NewRun {
    /// Narrows the task list. Text that reads as a selector is also a target, as typed.
    pub filter: TextEdit,
    /// `@all`: every task the daemon can find.
    pub all: bool,
    /// Whole suites, by name, in catalogue order.
    pub suites: Vec<String>,
    /// Single tasks, by id, in catalogue order.
    pub picked: Vec<String>,
    /// Selectors typed and kept with Enter.
    pub custom: Vec<String>,
    /// The task the arrow keys are on.
    pub cursor: Option<String>,
    /// Reveal the selection once, without snapping back after a user scroll.
    pub reveal_selection: bool,
    /// What the daemon can launch, or what run history implies until it answers.
    pub catalog: Catalog,
    /// The models in the run, in the order they were chosen.
    pub models: Vec<String>,
    /// Narrows the model list. Text with a slash is also a model, as typed.
    pub model_filter: TextEdit,
    /// The family the model list is narrowed to, or [`RECENT`].
    pub family: Option<String>,
    /// The model the arrow keys are on.
    pub model_cursor: Option<String>,
    /// The selection a pack replaced, which pressing the pack again restores.
    before_pack: Option<Vec<String>>,
    pub harness: String,
    pub engine: String,
    pub advanced: bool,
    pub also: Vec<String>,
    pub k: ScrubNumber,
    pub concurrency: ScrubNumber,
    pub timeout: ScrubNumber,
    pub auto: bool,
    pub task_default: bool,
    pub name: TextEdit,
    pub profile: TextEdit,
    pub tags: TagInput,
    pub notify: bool,
    pub alternatives: Vec<TextEdit>,
    pub disable: TextEdit,
    pub enable: TextEdit,
    pub set: TextEdit,
    pub strip: bool,
    /// `none`, a discovered mod's name, or [`CUSTOM_MOD`].
    pub mods: String,
    pub mod_path: TextEdit,
    pub error: Option<&'static str>,
    pub mod_error: Option<&'static str>,
    /// The models, harness, engine or attempts were changed by hand, so the daemon's
    /// defaults no longer replace them.
    pub touched: bool,
    /// The daemon's defaults were taken once.
    adopted: bool,
}

fn integer(value: f64, min: f64, max: f64) -> ScrubNumber {
    ScrubNumber::new(value, min, max, 1.)
        .expect("bounded integer")
        .decimals(0)
}

impl Default for NewRun {
    fn default() -> Self {
        Self {
            filter: TextEdit::new(""),
            all: false,
            suites: Vec::new(),
            picked: Vec::new(),
            custom: Vec::new(),
            cursor: None,
            reveal_selection: false,
            catalog: Catalog::default(),
            models: vec![MODELS[0].to_owned()],
            model_filter: TextEdit::new(""),
            family: None,
            model_cursor: None,
            before_pack: None,
            harness: HARNESSES[0].to_owned(),
            engine: "docker".to_owned(),
            advanced: false,
            also: vec![],
            k: integer(1., 1., 999.),
            concurrency: integer(4., 1., 256.),
            timeout: integer(600., 10., 14400.).unit(" s"),
            auto: false,
            task_default: true,
            name: TextEdit::new(""),
            profile: TextEdit::new(""),
            tags: TagInput::default(),
            notify: false,
            alternatives: vec![],
            disable: TextEdit::new(""),
            enable: TextEdit::new(""),
            set: TextEdit::new(""),
            strip: false,
            mods: "none".to_owned(),
            mod_path: TextEdit::new(""),
            error: None,
            mod_error: None,
            touched: false,
            adopted: false,
        }
    }
}

/// Who makes a model, read off its id. The daemon's catalogue says so itself; this is for
/// models known only from run history.
pub fn family_of(id: &str) -> &'static str {
    let id = id.to_ascii_lowercase();
    if id.starts_with("llama/") {
        return "Local";
    }
    for (name, tokens) in [
        ("Anthropic", ["anthropic", "claude"]),
        ("OpenAI", ["openai", "gpt-"]),
        ("Google", ["google", "gemini"]),
        ("DeepSeek", ["deepseek", "deep-seek"]),
        ("Qwen", ["qwen", "alibaba"]),
        ("GLM", ["glm", "z-ai"]),
        ("xAI", ["grok", "x-ai"]),
    ] {
        if tokens.iter().any(|t| id.contains(t)) {
            return name;
        }
    }
    "Other"
}

/// Harnesses that run no model, for a daemon that does not say.
fn modelless(id: &str) -> bool {
    matches!(id, "oracle" | "noop" | "custom")
}

/// What run history and the built-in lists imply, for a daemon without `/api/catalog`.
pub fn fallback_catalog(data: &Dataset) -> CatalogResponse {
    let mut models: Vec<CatalogModel> = Vec::new();
    let mut runs: Vec<&crate::data::Run> = data.runs.iter().collect();
    runs.sort_by_key(|r| std::cmp::Reverse(r.started_unix));
    for r in runs {
        if r.model.is_empty() || r.model == "oracle" || modelless(&r.harness) {
            continue;
        }
        let stats = r.stats();
        let at = models
            .iter()
            .position(|m| m.id == r.model)
            .unwrap_or_else(|| {
                models.push(CatalogModel {
                    id: r.model.clone(),
                    label: crate::ui::short_model(&r.model).to_owned(),
                    provider: r.model.split('/').next().unwrap_or_default().to_owned(),
                    family: family_of(&r.model).to_owned(),
                    ready: true,
                    source: "history".to_owned(),
                    ..Default::default()
                });
                models.len() - 1
            });
        let m = &mut models[at];
        m.runs += 1;
        if stats.scored > 0 && m.pass_rate.is_none() {
            m.pass_rate = Some(stats.pass_at_1);
            m.avg_cost_usd = Some(stats.cost_per_task);
        }
    }
    CatalogResponse {
        models,
        harnesses: HARNESSES
            .iter()
            .map(|id| CatalogHarness {
                id: (*id).to_owned(),
                label: (*id).to_owned(),
                available: true,
                version: None,
                takes_model: !modelless(id),
            })
            .collect(),
        mods: vec![
            CatalogMod {
                name: "none".to_owned(),
                path: None,
                available: true,
            },
            CatalogMod {
                name: "dotagents".to_owned(),
                path: Some(DOTAGENTS.to_owned()),
                available: true,
            },
        ],
        ..Default::default()
    }
}

/// Whether `token` is a selector `tb run` takes as it stands, rather than words to filter by.
pub fn is_selector(token: &str) -> bool {
    let after = |prefix: &str| {
        token
            .strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty())
    };
    after("@")
        || after("tag:")
        || after("!tag:")
        || after("./")
        || after("../")
        || after("~/")
        || after("/")
}

/// How well `word` finds `t`: 0 inside its id, 1 inside its suite, tags or level, 2 scattered
/// through its id in order.
fn rank(t: &TaskInfo, word: &str) -> Option<u8> {
    let has = |hay: &str| hay.to_lowercase().contains(word);
    if let Some(suite) = word.strip_prefix('@') {
        return t.suite.to_lowercase().contains(suite).then_some(1);
    }
    if let Some(tag) = word
        .strip_prefix("!tag:")
        .or_else(|| word.strip_prefix("tag:"))
    {
        return t
            .tags
            .iter()
            .any(|x| x.to_lowercase().contains(tag))
            .then_some(1);
    }
    // A path finds the task it ends on.
    let word = word
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(word);
    if has(&t.id) {
        Some(0)
    } else if t.suite.to_lowercase().contains(word)
        || t.difficulty.to_lowercase().contains(word)
        || t.tags.iter().any(|x| x.to_lowercase().contains(word))
    {
        Some(1)
    } else {
        let id = t.id.to_lowercase();
        let mut rest = id.chars();
        word.chars().all(|c| rest.any(|x| x == c)).then_some(2)
    }
}

fn home(path: &str) -> String {
    match (path.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) if !home.is_empty() => {
            format!("{}/{rest}", home.trim_end_matches('/'))
        }
        _ => path.to_owned(),
    }
}

/// A target as a run's name wears it: no sigil, and of a path only where it ends.
fn bare(target: &str) -> &str {
    let t = target.trim_start_matches('@').trim_end_matches('/');
    t.rsplit('/').next().unwrap_or(t)
}

impl NewRun {
    /// Something is always chosen when the sheet opens: what was there, else the first suite.
    pub fn seed(&mut self, data: &Dataset) {
        self.backfill(data);
        self.model_filter = TextEdit::new("");
        self.model_cursor = None;
        self.reveal_selection = true;
        self.error = None;
        self.mod_error = None;
        self.filter = TextEdit::new("");
        if !self.targets().is_empty() {
            return;
        }
        let suites = data.suites();
        match suites
            .iter()
            .find(|s| **s == FIRST_SUITE)
            .or_else(|| suites.first())
        {
            Some(suite) => self.suites = vec![(*suite).to_owned()],
            None => self.custom = vec![format!("@{FIRST_SUITE}")],
        }
    }

    /// Exactly this task, and nothing else.
    pub fn only_task(&mut self, id: &str) {
        self.reveal_selection = true;
        self.all = false;
        self.suites.clear();
        self.custom.clear();
        self.picked = vec![id.to_owned()];
        self.cursor = Some(id.to_owned());
        self.filter = TextEdit::new("");
        self.error = None;
    }

    pub fn toggle_all(&mut self) {
        self.all = !self.all;
        if self.all {
            self.suites.clear();
            self.picked.clear();
        }
        self.error = None;
    }

    pub fn toggle_suite(&mut self, data: &Dataset, name: &str) {
        if std::mem::take(&mut self.all) {
            self.suites = vec![name.to_owned()];
        } else if let Some(at) = self.suites.iter().position(|s| s == name) {
            self.suites.remove(at);
        } else {
            self.suites.push(name.to_owned());
        }
        self.picked
            .retain(|id| data.task(id).is_none_or(|t| t.suite != name));
        self.tidy(data);
    }

    /// Ticks or unticks one task. Unticking one inside a chosen suite leaves the rest of it.
    pub fn toggle_task(&mut self, data: &Dataset, id: &str) {
        let Some(task) = data.task(id) else { return };
        let others = |suite: Option<&str>| -> Vec<String> {
            data.tasks
                .iter()
                .filter(|t| t.id != id && suite.is_none_or(|s| t.suite == s))
                .map(|t| t.id.clone())
                .collect()
        };
        if std::mem::take(&mut self.all) {
            self.picked = others(None);
        } else if let Some(at) = self.suites.iter().position(|s| *s == task.suite) {
            self.suites.remove(at);
            self.picked.extend(others(Some(&task.suite)));
        } else if let Some(at) = self.picked.iter().position(|p| p == id) {
            self.picked.remove(at);
        } else {
            self.picked.push(id.to_owned());
        }
        self.cursor = Some(id.to_owned());
        self.tidy(data);
    }

    /// A suite ticked task by task becomes the suite; everything is put in catalogue order.
    fn tidy(&mut self, data: &Dataset) {
        self.error = None;
        for suite in data.suites() {
            let mut of = data.tasks.iter().filter(|t| t.suite == suite);
            if !self.suites.iter().any(|s| s == suite) && of.all(|t| self.picked.contains(&t.id)) {
                self.suites.push(suite.to_owned());
                self.picked
                    .retain(|id| data.task(id).is_none_or(|t| t.suite != suite));
            }
        }
        let suites = data.suites();
        let place = |name: &String| suites.iter().position(|s| s == name).unwrap_or(usize::MAX);
        self.suites.sort_by_key(place);
        self.suites.dedup();
        let at = |id: &String| {
            data.tasks
                .iter()
                .position(|t| t.id == *id)
                .unwrap_or(usize::MAX)
        };
        self.picked.sort_by_key(at);
        self.picked.dedup();
    }

    /// Whether `t` is in the run by a tick, its suite, or `@all`.
    pub fn covers(&self, t: &TaskInfo) -> bool {
        self.all || self.suites.contains(&t.suite) || self.picked.contains(&t.id)
    }

    /// Tasks of `suite` in the run, of how many it has.
    pub fn suite_count(&self, data: &Dataset, suite: &str) -> (usize, usize) {
        let of = || data.tasks.iter().filter(|t| t.suite == suite);
        (of().filter(|t| self.covers(t)).count(), of().count())
    }

    /// The tasks the filter lets through, best match first, catalogue order within a rank.
    pub fn shown<'a>(&self, data: &'a Dataset) -> Vec<&'a TaskInfo> {
        let q = self.filter.text.to_lowercase();
        let words: Vec<&str> = q.split_whitespace().collect();
        let mut out: Vec<(u8, &TaskInfo)> = data
            .tasks
            .iter()
            .filter_map(|t| {
                let mut worst = 0;
                for w in &words {
                    worst = worst.max(rank(t, w)?);
                }
                Some((worst, t))
            })
            .collect();
        out.sort_by_key(|(rank, _)| *rank);
        out.into_iter().map(|(_, t)| t).collect()
    }

    /// The row the arrow keys are on, among those showing.
    pub fn cursor_in(&self, shown: &[&TaskInfo]) -> usize {
        self.cursor
            .as_deref()
            .and_then(|id| shown.iter().position(|t| t.id == id))
            .unwrap_or(0)
    }

    /// Moves the cursor `by` rows and returns the task it lands on.
    pub fn step(&mut self, data: &Dataset, by: isize) -> Option<String> {
        let shown = self.shown(data);
        let last = shown.len().checked_sub(1)?;
        let at = match &self.cursor {
            // Nothing is under the keys yet: the first press lands on the first row.
            None => 0,
            Some(_) => self.cursor_in(&shown).saturating_add_signed(by).min(last),
        };
        let id = shown[at].id.clone();
        self.cursor = Some(id.clone());
        Some(id)
    }

    /// Space, or Enter on words: the task under the keys.
    pub fn toggle_cursor(&mut self, data: &Dataset) -> bool {
        let shown = self.shown(data);
        let Some(id) = shown.get(self.cursor_in(&shown)).map(|t| t.id.clone()) else {
            return false;
        };
        self.toggle_task(data, &id);
        true
    }

    /// The selectors standing in the filter field, which count as typed.
    pub fn typed(&self) -> Vec<&str> {
        let text = self.filter.text.trim();
        if text.split_whitespace().next().is_some_and(is_selector) {
            text.split_whitespace().collect()
        } else {
            Vec::new()
        }
    }

    /// Enter in the filter field: a selector is kept as a target and the field cleared; words
    /// tick the task under the keys.
    pub fn submit(&mut self, data: &Dataset) {
        if self.typed().is_empty() {
            self.toggle_cursor(data);
        } else {
            self.keep_typed(data);
        }
    }

    /// Moves the selectors standing in the filter field into the selection, so they outlast it.
    pub fn keep_typed(&mut self, data: &Dataset) {
        let typed: Vec<String> = self.typed().into_iter().map(str::to_owned).collect();
        if typed.is_empty() {
            return;
        }
        let suites = data.suites();
        for token in typed {
            match token.strip_prefix('@') {
                Some("all") => {
                    if !self.all {
                        self.toggle_all();
                    }
                }
                Some(name) if suites.contains(&name) => {
                    if !self.all && !self.suites.iter().any(|s| s == name) {
                        self.toggle_suite(data, name);
                    }
                }
                _ if self.custom.contains(&token) => {}
                _ => self.custom.push(token),
            }
        }
        self.filter = TextEdit::new("");
        self.error = None;
    }

    pub fn drop_custom(&mut self, at: usize) {
        if at < self.custom.len() {
            self.custom.remove(at);
        }
    }

    pub fn clear(&mut self) {
        self.reveal_selection = false;
        self.all = false;
        self.suites.clear();
        self.picked.clear();
        self.custom.clear();
        self.filter = TextEdit::new("");
        self.cursor = None;
        self.error = None;
    }

    /// Every selector the run is launched with, in the order the command gives them.
    pub fn targets(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if self.all {
            out.push("@all".to_owned());
        }
        out.extend(self.suites.iter().map(|s| format!("@{s}")));
        out.extend(self.picked.iter().cloned());
        out.extend(self.custom.iter().cloned());
        for token in self.typed() {
            // `@all` already covers every suite.
            if !(self.all && token.starts_with('@')) {
                out.push(token.to_owned());
            }
        }
        let mut seen = Vec::new();
        out.retain(|t| {
            let new = !seen.contains(t);
            if new {
                seen.push(t.clone());
            }
            new
        });
        out
    }

    /// What is chosen, in a few words: `@systems-hard`, `2 tasks selected`, `@all + tag:perf`.
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.all {
            parts.push("@all".to_owned());
        }
        match self.suites.as_slice() {
            [] => {}
            [a] => parts.push(format!("@{a}")),
            [a, b] => parts.push(format!("@{a}, @{b}")),
            many => parts.push(format!("{} suites", many.len())),
        }
        let tasks = |n: usize| format!("{n} task{}", if n == 1 { "" } else { "s" });
        let typed = self.typed();
        let extra = self.custom.len() + typed.len();
        if !self.picked.is_empty() {
            parts.push(if parts.is_empty() && extra == 0 {
                format!("{} selected", tasks(self.picked.len()))
            } else {
                tasks(self.picked.len())
            });
        }
        let targets = self.targets();
        parts.extend(
            targets
                .iter()
                .filter(|t| self.custom.contains(t) || typed.contains(&t.as_str()))
                .cloned(),
        );
        if parts.is_empty() {
            "nothing selected".to_owned()
        } else {
            parts.join(" + ")
        }
    }

    pub fn tick(&mut self, tx: &mut Tx) -> bool {
        use rune_ui::Tickable;
        let now = tx.clock();
        Tickable::tick(&mut self.k, now, tx)
            | Tickable::tick(&mut self.concurrency, now, tx)
            | Tickable::tick(&mut self.timeout, now, tx)
    }

    pub fn apply_defaults(&mut self, d: &crate::settings::Defaults) {
        self.engine.clone_from(&d.engine);
        self.harness.clone_from(&d.harness);
        self.also.clear();
        self.models = split_models(&d.model);
        self.before_pack = None;
        self.k.set(d.k.into());
        self.auto = d.concurrency.is_none();
        self.concurrency.set(d.concurrency.unwrap_or(4).into());
        self.task_default = d.timeout.is_none();
        self.timeout.set(d.timeout.unwrap_or(600) as f64);
        self.notify = d.notify;
    }

    /// Takes the daemon's answer. Its defaults fill what neither this window's settings nor
    /// a hand on the sheet has decided, and only the first time.
    pub fn adopt(&mut self, body: CatalogResponse, settings: &crate::settings::Defaults) {
        let first = !std::mem::replace(&mut self.adopted, true);
        if first && !self.touched {
            let d = &body.defaults;
            let stock = crate::settings::Defaults::default();
            if settings.engine == stock.engine && !d.engine.is_empty() {
                self.engine.clone_from(&d.engine);
            }
            if settings.harness == stock.harness && !d.harness.is_empty() {
                self.harness.clone_from(&d.harness);
                self.also.clear();
            }
            if settings.model == stock.model && !d.models.is_empty() {
                self.models.clone_from(&d.models);
            }
            if settings.k == stock.k && d.attempts > 0 {
                self.k.set(d.attempts.into());
            }
            if settings.concurrency == stock.concurrency && d.concurrency > 0 {
                self.auto = false;
                self.concurrency.set(d.concurrency.into());
            }
        }
        self.catalog = Catalog {
            body,
            loaded: true,
            loading: false,
            fault: None,
        };
        if !self.catalog.body.mods.iter().any(|m| m.name == self.mods) && self.mods != CUSTOM_MOD {
            self.mods = "none".to_owned();
        }
    }

    /// Until the daemon answers, the sheet offers what run history implies.
    pub fn backfill(&mut self, data: &Dataset) {
        if !self.catalog.loaded {
            self.catalog.body = fallback_catalog(data);
        }
    }

    pub fn demo_matrix(&mut self) {
        self.advanced = true;
        self.harness = "opencode".to_owned();
        self.also = vec!["codex".to_owned()];
        self.models = self
            .catalog
            .body
            .models
            .iter()
            .take(2)
            .map(|m| m.id.clone())
            .collect();
        self.mods = "none".to_owned();
        self.alternatives = vec![TextEdit::new(DOTAGENTS)];
        self.disable = TextEdit::new("skill:critique");
        self.auto = false;
        self.tags = TagInput::new(["ablation"]);
        self.notify = true;
    }

    // ---- runtime ----

    pub fn harness_info(&self, id: &str) -> Option<&CatalogHarness> {
        self.catalog.body.harnesses.iter().find(|h| h.id == id)
    }

    /// Every harness on offer: the daemon's, then any chosen one it does not list.
    pub fn harness_choices(&self) -> Vec<CatalogHarness> {
        let mut out = self.catalog.body.harnesses.clone();
        if out.is_empty() {
            out = fallback_catalog(&Dataset::default()).harnesses;
        }
        for id in self.harnesses() {
            if !out.iter().any(|h| h.id == id) {
                out.push(CatalogHarness {
                    id: id.to_owned(),
                    label: id.to_owned(),
                    available: true,
                    version: None,
                    takes_model: !modelless(id),
                });
            }
        }
        out
    }

    pub fn harnesses(&self) -> impl Iterator<Item = &str> + '_ {
        std::iter::once(self.harness.as_str()).chain(self.also.iter().map(String::as_str))
    }

    pub fn toggle_harness(&mut self, id: &str) {
        self.touched = true;
        if !self.advanced {
            self.harness = id.to_owned();
            self.also.clear();
        } else if self.harness == id {
            if !self.also.is_empty() {
                self.harness = self.also.remove(0);
            }
        } else if let Some(at) = self.also.iter().position(|x| x == id) {
            self.also.remove(at);
        } else {
            self.also.push(id.to_owned());
        }
    }

    pub fn set_engine(&mut self, kind: &str) {
        self.touched = true;
        self.engine = kind.to_owned();
    }

    /// Engines on offer, usable ones first: the daemon's, else the built-in list.
    pub fn engine_choices(&self, data: &Dataset) -> Vec<(String, crate::data::EngineState)> {
        use crate::data::EngineState;
        let mut out: Vec<(String, EngineState)> = data
            .engines
            .rows
            .iter()
            .map(|r| (r.kind.clone(), r.state()))
            .collect();
        if out.is_empty() {
            out = ENGINES
                .iter()
                .map(|e| ((*e).to_owned(), EngineState::Ready))
                .collect();
        }
        if !out.iter().any(|(kind, _)| *kind == self.engine) {
            out.push((self.engine.clone(), EngineState::Ready));
        }
        out.sort_by_key(|(_, state)| {
            matches!(state, EngineState::Down | EngineState::Unconfigured)
        });
        out
    }

    pub fn takes_model(&self) -> bool {
        self.harnesses().any(|id| {
            self.harness_info(id)
                .map_or_else(|| !modelless(id), |h| h.takes_model)
        })
    }

    pub fn mod_choices(&self) -> Vec<CatalogMod> {
        let mut out = self.catalog.body.mods.clone();
        if out.is_empty() {
            out = fallback_catalog(&Dataset::default()).mods;
        }
        out
    }

    pub fn set_mod(&mut self, name: &str) {
        self.mods = name.to_owned();
        self.mod_error = None;
    }

    // ---- models ----

    pub fn model_info(&self, id: &str) -> Option<&CatalogModel> {
        self.catalog.body.models.iter().find(|m| m.id == id)
    }

    /// A model's short name and who makes it, known to the catalogue or not.
    pub fn model_label(&self, id: &str) -> (String, String) {
        match self.model_info(id) {
            Some(m) if !m.label.is_empty() => (m.label.clone(), m.family.clone()),
            _ => (
                crate::ui::short_model(id).to_owned(),
                family_of(id).to_owned(),
            ),
        }
    }

    pub fn has_model(&self, id: &str) -> bool {
        self.models.iter().any(|m| m == id)
    }

    /// Adds or removes one model. Any number may be in the run.
    pub fn toggle_model(&mut self, id: &str) {
        self.touched = true;
        self.before_pack = None;
        if let Some(at) = self.models.iter().position(|m| m == id) {
            self.models.remove(at);
        } else {
            self.models.push(id.to_owned());
        }
        self.model_cursor = Some(id.to_owned());
        if !self.models.is_empty() && self.error == Some(NO_MODEL) {
            self.error = None;
        }
    }

    /// Whether the run is exactly this pack.
    pub fn pack_on(&self, pack: &CatalogPack) -> bool {
        !pack.models.is_empty()
            && pack.models.len() == self.models.len()
            && pack.models.iter().all(|m| self.has_model(m))
    }

    /// One press makes the run this pack's models; a second gives back what it replaced.
    pub fn toggle_pack(&mut self, id: &str) {
        let Some(pack) = self.catalog.body.packs.iter().find(|p| p.id == id) else {
            return;
        };
        self.touched = true;
        if self.pack_on(pack) {
            self.models = self.before_pack.take().unwrap_or_default();
        } else {
            let pack = pack.models.clone();
            let old = std::mem::replace(&mut self.models, pack);
            self.before_pack.get_or_insert(old);
        }
        if !self.models.is_empty() && self.error == Some(NO_MODEL) {
            self.error = None;
        }
    }

    /// The families worth a filter of their own: the biggest few, the local ones, then
    /// [`RECENT`]. The rest are a word in the filter away.
    pub fn families(&self) -> Vec<String> {
        const MOST: usize = 5;
        let models = &self.catalog.body.models;
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for m in models {
            match counts.iter_mut().find(|(f, _)| *f == m.family) {
                Some((_, n)) => *n += 1,
                None => counts.push((&m.family, 1)),
            }
        }
        let local = counts.iter().any(|(f, _)| *f == "Local");
        counts.retain(|(f, _)| !matches!(*f, "Local" | "Other" | ""));
        // The frontier makers lead; after them the biggest, in the catalogue's order.
        const FRONTIER: [&str; 4] = ["Anthropic", "OpenAI", "Google", "DeepSeek"];
        counts.sort_by_key(|(f, n)| {
            let lead = FRONTIER
                .iter()
                .position(|x| x == f)
                .unwrap_or(FRONTIER.len());
            (lead, std::cmp::Reverse(*n))
        });
        let mut out: Vec<String> = counts
            .iter()
            .take(MOST)
            .map(|(f, _)| (*f).to_owned())
            .collect();
        if local {
            out.push("Local".to_owned());
        }
        if out.len() < 2 {
            out.clear();
        }
        if models.iter().any(|m| m.runs > 0) && models.iter().any(|m| m.runs == 0) {
            out.push(RECENT.to_owned());
        }
        out
    }

    /// The model the filter field spells out, when it is not one the catalogue lists.
    pub fn typed_model(&self) -> Option<&str> {
        let text = self.model_filter.text.trim();
        let whole = !text.contains(char::is_whitespace)
            && text
                .split_once('/')
                .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty());
        (whole && self.model_info(text).is_none()).then_some(text)
    }

    /// The models the filter and family let through, in the catalogue's order.
    pub fn shown_models(&self) -> Vec<&CatalogModel> {
        let q = self.model_filter.text.to_lowercase();
        let words: Vec<&str> = q.split_whitespace().collect();
        self.catalog
            .body
            .models
            .iter()
            .filter(|m| match self.family.as_deref() {
                None => true,
                Some(RECENT) => m.runs > 0,
                Some(f) => m.family == f,
            })
            .filter(|m| {
                let hay = format!("{} {} {}", m.id, m.family, m.provider).to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .collect()
    }

    /// Ids of the rows the model list draws: a typed model first, then the matches.
    pub fn model_rows(&self) -> Vec<String> {
        self.typed_model()
            .map(str::to_owned)
            .into_iter()
            .chain(self.shown_models().into_iter().map(|m| m.id.clone()))
            .collect()
    }

    pub fn model_cursor_in(&self, rows: &[String]) -> usize {
        self.model_cursor
            .as_deref()
            .and_then(|id| rows.iter().position(|r| r == id))
            .unwrap_or(0)
    }

    /// Moves the model cursor `by` rows and returns the model it lands on.
    pub fn step_model(&mut self, by: isize) -> Option<String> {
        let rows = self.model_rows();
        let last = rows.len().checked_sub(1)?;
        let at = match &self.model_cursor {
            None => 0,
            Some(_) => self
                .model_cursor_in(&rows)
                .saturating_add_signed(by)
                .min(last),
        };
        self.model_cursor = Some(rows[at].clone());
        self.model_cursor.clone()
    }

    /// Enter in the model filter: the row under the keys joins or leaves the run. A typed
    /// `provider/model` is taken as it stands and the field cleared.
    pub fn submit_model(&mut self) -> bool {
        let rows = self.model_rows();
        let Some(id) = rows.get(self.model_cursor_in(&rows)).cloned() else {
            return false;
        };
        let typed = self.typed_model() == Some(id.as_str());
        self.toggle_model(&id);
        if typed {
            self.model_filter = TextEdit::new("");
        }
        true
    }

    pub fn set_family(&mut self, family: Option<String>) {
        self.family = family;
        self.model_cursor = None;
    }

    pub fn set_attempts(&mut self, k: u32) {
        self.touched = true;
        self.k.set(k.into());
    }
}

/// `a, b` as the settings field holds several models.
fn split_models(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in text.split(',').map(str::trim).filter(|m| !m.is_empty()) {
        if !out.iter().any(|x| x == m) {
            out.push(m.to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    fn sheet() -> (NewRun, Dataset) {
        let data = demo::dataset();
        let mut n = NewRun::default();
        n.seed(&data);
        (n, data)
    }

    fn suite_ids(data: &Dataset, suite: &str) -> Vec<String> {
        data.tasks
            .iter()
            .filter(|t| t.suite == suite)
            .map(|t| t.id.clone())
            .collect()
    }

    #[test]
    fn the_sheet_opens_on_a_suite_and_keeps_what_was_chosen() {
        let (mut n, data) = sheet();
        assert_eq!(n.targets(), ["@systems-hard"]);
        n.toggle_suite(&data, "perf-extreme");
        n.seed(&data);
        assert_eq!(n.targets(), ["@systems-hard", "@perf-extreme"]);
        // With no catalogue the first suite is still named, as a typed selector.
        let mut blank = NewRun::default();
        blank.seed(&Dataset::default());
        assert_eq!(blank.targets(), ["@systems-hard"]);
    }

    #[test]
    fn suites_and_tasks_toggle_into_the_shortest_selectors() {
        let (mut n, data) = sheet();
        let ids = suite_ids(&data, "systems-hard");
        // Unticking one task of a chosen suite leaves the others, by id.
        n.toggle_task(&data, &ids[0]);
        assert_eq!(n.targets(), ids[1..]);
        assert_eq!(n.summary(), format!("{} tasks selected", ids.len() - 1));
        assert_eq!(
            n.suite_count(&data, "systems-hard"),
            (ids.len() - 1, ids.len())
        );
        // Ticking it back makes the suite whole again.
        n.toggle_task(&data, &ids[0]);
        assert_eq!(n.targets(), ["@systems-hard"]);
        assert_eq!(n.summary(), "@systems-hard");

        let other = suite_ids(&data, "agent-craft");
        n.toggle_task(&data, &other[1]);
        assert_eq!(n.targets(), ["@systems-hard".to_owned(), other[1].clone()]);
        assert_eq!(n.summary(), "@systems-hard + 1 task");

        n.toggle_all();
        assert_eq!(n.targets(), ["@all"]);
        assert_eq!(n.count(&data), (data.tasks.len(), false));
        assert!(
            n.spec().tasks.is_empty(),
            "every task is no selector at all"
        );
        // One suite out of everything is that suite alone.
        n.toggle_suite(&data, "perf-extreme");
        assert_eq!(n.targets(), ["@perf-extreme"]);
        n.clear();
        assert_eq!(n.summary(), "nothing selected");
        assert!(!n.check());
        assert_eq!(n.error, Some(NO_TARGET));
    }

    #[test]
    fn the_filter_finds_tasks_loosely_and_passes_selectors_through() {
        let (mut n, data) = sheet();
        let first = data.tasks[0].id.clone();
        // Scattered letters of an id still find it.
        let scattered: String = first.chars().step_by(2).collect();
        n.filter = TextEdit::new(&scattered);
        assert!(n.shown(&data).iter().any(|t| t.id == first));
        n.filter = TextEdit::new("perf-ext");
        let shown = n.shown(&data);
        assert!(!shown.is_empty() && shown.iter().all(|t| t.suite == "perf-extreme"));
        assert!(n.typed().is_empty(), "words are a filter, not a target");
        n.filter = TextEdit::new("zzzz-no-such-task");
        assert!(n.shown(&data).is_empty());

        // A selector is a target as typed, whether or not anything discovered matches it.
        n.clear();
        for typed in ["tag:perf", "./benchmarks/mine/new-task", "@not-discovered"] {
            n.filter = TextEdit::new(typed);
            assert_eq!(n.targets(), [typed]);
            assert!(n.command().starts_with(&format!("tb run {typed} ")));
        }
        // Enter keeps it and frees the field; a discovered suite lights its chip instead.
        n.submit(&data);
        assert_eq!(n.custom, ["@not-discovered"]);
        assert!(n.filter.text.is_empty());
        n.filter = TextEdit::new("@perf-extreme");
        assert_eq!(
            n.shown(&data).len(),
            suite_ids(&data, "perf-extreme").len(),
            "a suite selector also narrows the list to that suite"
        );
        n.submit(&data);
        assert_eq!(n.suites, ["perf-extreme"]);
        assert_eq!(n.targets(), ["@perf-extreme", "@not-discovered"]);
        assert!(n.count(&data).1);
        n.drop_custom(0);
        assert_eq!(n.targets(), ["@perf-extreme"]);
    }

    #[test]
    fn the_keys_walk_the_list_and_tick_what_they_are_on() {
        let (mut n, data) = sheet();
        n.clear();
        let ids: Vec<String> = data.tasks.iter().map(|t| t.id.clone()).collect();
        assert_eq!(n.step(&data, 1).as_deref(), Some(ids[0].as_str()));
        assert_eq!(n.step(&data, 1).as_deref(), Some(ids[1].as_str()));
        assert!(n.toggle_cursor(&data));
        assert_eq!(n.step(&data, 1).as_deref(), Some(ids[2].as_str()));
        n.submit(&data);
        assert_eq!(n.picked, ids[1..3]);
        assert_eq!(n.step(&data, -9).as_deref(), Some(ids[0].as_str()));
        assert_eq!(
            n.step(&data, 99).as_deref(),
            Some(ids[ids.len() - 1].as_str())
        );
    }

    #[test]
    fn the_mod_stack_is_in_the_command_and_on_the_wire() {
        let (mut n, _) = sheet();
        assert!(n.command().contains(" --mod none "));
        assert_eq!(n.spec().mods, ["none"]);

        n.set_mod("dotagents");
        assert!(n.command().contains(" --mod ~/Programming/dotagents "));
        let sent = n.spec().mods;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].ends_with("/Programming/dotagents") && !sent[0].starts_with('~'));

        n.set_mod(CUSTOM_MOD);
        assert!(!n.check(), "a custom mod needs its path");
        assert_eq!(n.mod_error, Some(NO_MOD));
        n.mod_path = TextEdit::new(" ./mods/lean?disable=skill:critique ");
        assert!(n.check());
        assert!(
            n.command()
                .contains(" --mod './mods/lean?disable=skill:critique' ")
        );
        assert_eq!(n.spec().mods, ["./mods/lean?disable=skill:critique"]);

        // The oracle runs the reference solution: no model, no mods.
        n.toggle_harness("oracle");
        assert!(n.check());
        assert!(!n.command().contains("--mod") && !n.command().contains("--model"));
        assert!(n.spec().mods.is_empty() && n.spec().models.is_empty());
    }

    #[test]
    fn a_pack_is_one_press_and_any_number_of_models_is_a_run() {
        let (mut n, data) = sheet();
        n.adopt(demo::catalog(), &crate::settings::Defaults::default());
        assert_eq!(n.models, [MODELS[0]], "the daemon's default model");
        assert_eq!(
            n.trials(&data),
            "1 model \u{d7} 4 tasks \u{d7} k=1 = 4 trials \u{b7} docker"
        );

        n.toggle_pack("frontier");
        let pack = n.catalog.body.packs[0].clone();
        assert_eq!(n.models, pack.models);
        assert!(n.pack_on(&pack));
        let families: Vec<String> = n.models.iter().map(|m| n.model_label(m).1).collect();
        assert_eq!(families, ["Anthropic", "OpenAI", "Google", "DeepSeek"]);
        assert_eq!(
            n.trials(&data),
            "4 models \u{d7} 4 tasks \u{d7} k=1 = 16 trials \u{b7} docker"
        );
        assert_eq!(n.trial_total(&data), Some(16));
        let spec = n.spec();
        assert_eq!(spec.models, pack.models);
        // One variant a model for each selector; the daemon multiplies by the suite's tasks.
        assert_eq!(spec.expand("preview").unwrap().len(), 4);
        for model in &pack.models {
            assert!(n.command().contains(&format!("--model {model} ")));
        }

        // Individual models adjust the pack freely, and the pack stops being lit.
        n.toggle_model(&pack.models[1]);
        n.toggle_model("llama/gemma-4-27b-q6");
        assert_eq!(n.models.len(), 4);
        assert!(!n.pack_on(&pack) && n.has_model("llama/gemma-4-27b-q6"));

        // Pressing a lit pack gives back what it replaced.
        n.toggle_pack("fast");
        assert_eq!(n.models, n.catalog.body.packs[1].models);
        n.toggle_pack("fast");
        assert_eq!(n.models.len(), 4);
        assert!(n.has_model("llama/gemma-4-27b-q6"));

        n.set_attempts(3);
        n.toggle_all();
        assert_eq!(
            n.trials(&data),
            format!(
                "4 models \u{d7} {} tasks \u{d7} k=3 = {} trials \u{b7} docker",
                data.tasks.len(),
                data.tasks.len() * 12
            )
        );
        // What the catalogue cannot count is never guessed.
        n.clear();
        n.filter = TextEdit::new("./benchmarks/mine");
        assert!(n.trial_total(&data).is_none());
        assert!(n.trials(&data).ends_with("task discovery pending"));

        n.models.clear();
        assert!(!n.check());
        assert_eq!(n.error, Some(NO_MODEL));
        assert_eq!(n.error_input(), crate::overlays::MODEL_INPUT);
    }

    #[test]
    fn the_model_list_filters_by_word_family_and_history() {
        let (mut n, _) = sheet();
        n.adopt(demo::catalog(), &crate::settings::Defaults::default());
        let all = n.catalog.body.models.len();
        assert_eq!(n.shown_models().len(), all);
        assert_eq!(
            n.families(),
            [
                "Anthropic",
                "OpenAI",
                "Google",
                "DeepSeek",
                "GLM",
                "Local",
                RECENT
            ]
        );

        n.model_filter = TextEdit::new("flash");
        let shown: Vec<&str> = n.shown_models().iter().map(|m| m.label.as_str()).collect();
        assert_eq!(
            shown,
            ["deepseek-flash-latest", "glm-5.3-flash", "gemini-3.5-flash"]
        );
        // A family outside the strip is still a word away.
        n.model_filter = TextEdit::new("qwen");
        assert!(n.shown_models().iter().any(|m| m.family == "Qwen"));

        n.model_filter = TextEdit::new("");
        n.set_family(Some("Anthropic".into()));
        assert!(n.shown_models().iter().all(|m| m.family == "Anthropic"));
        assert_eq!(n.shown_models().len(), 3);
        n.set_family(Some(RECENT.into()));
        assert!(n.shown_models().iter().all(|m| m.runs > 0));
        n.set_family(None);

        // Enter takes the row under the keys; the arrows move it.
        n.models.clear();
        assert!(n.submit_model());
        assert_eq!(n.models, ["anthropic/claude-opus-5"]);
        n.step_model(1);
        assert!(n.submit_model());
        assert_eq!(n.models.len(), 2);
        assert!(n.submit_model(), "Enter again takes it back out");
        assert_eq!(n.models, ["anthropic/claude-opus-5"]);

        // A provider/model nobody listed is taken exactly as typed.
        n.model_filter = TextEdit::new("openrouter/acme/new-model-9");
        assert_eq!(n.typed_model(), Some("openrouter/acme/new-model-9"));
        assert_eq!(n.model_rows(), ["openrouter/acme/new-model-9"]);
        n.model_cursor = None;
        assert!(n.submit_model());
        assert!(n.has_model("openrouter/acme/new-model-9"));
        assert!(n.model_filter.text.is_empty());
        assert_eq!(
            n.model_label("openrouter/acme/new-model-9").0,
            "new-model-9"
        );
        // One the catalogue lists is a row like any other, not a typed model.
        n.model_filter = TextEdit::new("openai/gpt-6.3-astra");
        assert_eq!(n.typed_model(), None);
        n.model_filter = TextEdit::new("zzzz");
        assert!(n.model_rows().is_empty() && !n.submit_model());
    }

    #[test]
    fn without_a_catalogue_the_sheet_offers_what_runs_used() {
        let (n, data) = sheet();
        assert!(!n.catalog.loaded);
        let models = &n.catalog.body.models;
        assert!(!models.is_empty(), "run history stands in");
        assert!(models.iter().all(|m| m.runs > 0 && m.id != "oracle"));
        let mut ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), models.len());
        assert!(
            n.catalog.body.packs.is_empty(),
            "packs are the daemon's to build"
        );
        assert!(
            n.harness_choices()
                .iter()
                .any(|h| h.id == "oracle" && !h.takes_model)
        );
        assert!(fallback_catalog(&Dataset::default()).models.is_empty());
        assert!(models.len() <= data.runs.len());
    }

    #[test]
    fn runtime_choices_are_the_daemons_and_keep_what_was_chosen() {
        let (mut n, data) = sheet();
        n.adopt(demo::catalog(), &crate::settings::Defaults::default());
        let harnesses = n.harness_choices();
        let ids: Vec<&str> = harnesses.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "opencode",
                "claude-code",
                "codex",
                "pi",
                "oracle",
                "noop",
                "custom"
            ]
        );
        assert!(!n.harness_info("pi").unwrap().available);
        assert_eq!(
            n.harness_info("opencode").unwrap().version.as_deref(),
            Some("2.6.7")
        );
        for id in ["oracle", "noop", "custom"] {
            n.toggle_harness(id);
            assert!(!n.takes_model(), "{id}");
            assert!(n.spec().models.is_empty() && n.spec().mods.is_empty());
            assert!(n.check(), "{id} needs no model");
        }
        n.toggle_harness("codex");
        assert!(n.takes_model());

        // Usable engines lead; the ones nobody set up follow.
        let engines = n.engine_choices(&data);
        let kinds: Vec<&str> = engines.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            kinds,
            ["local-ns", "docker", "modal", "harbor", "ssh", "plugin"]
        );
        n.set_engine("ssh");
        assert_eq!(n.spec().engine, "ssh");
        // An engine the daemon never listed is still shown once chosen.
        n.set_engine("firecracker");
        assert!(
            n.engine_choices(&data)
                .iter()
                .any(|(k, _)| k == "firecracker")
        );
        let mods: Vec<String> = n.mod_choices().into_iter().map(|m| m.name).collect();
        assert_eq!(mods, ["none", "dotagents"]);
    }

    #[test]
    fn a_run_is_named_for_what_it_runs() {
        let (mut n, data) = sheet();
        assert_eq!(n.spec().name, "systems-hard");
        n.only_task(&data.tasks[3].id);
        assert_eq!(n.spec().name, data.tasks[3].id);
        assert_eq!(n.spec().tasks, [data.tasks[3].id.clone()]);
        n.filter = TextEdit::new("./benchmarks/mine/new-task/");
        assert_eq!(n.spec().name, format!("{}+1", data.tasks[3].id));
    }
}
