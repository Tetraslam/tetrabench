//! The run being composed in the new-run sheet: which tasks, which model, which mods. Nothing
//! here draws; `overlays` does that.

mod plan;
pub(crate) use plan::shell;
use rune::{TextEdit, Tx};
use rune_ui::{ScrubNumber, TagInput};

use crate::app::{ENGINES, HARNESSES};
use crate::data::{Dataset, TaskInfo};

/// Models offered before any run has named one.
pub const MODELS: [&str; 4] = [
    "~deepseek/deepseek-flash-latest",
    "openai/gpt-6.3-astra",
    "claude-opus-5",
    "glm-5.3-flash",
];
/// Limit the number of model shortcuts above the settings.
const MODEL_CHIPS: usize = 6;
pub const MODS: [&str; 3] = ["none", "dotagents", "custom"];
pub const DOTAGENTS: &str = "~/Programming/dotagents";
/// The suite a first run opens on.
const FIRST_SUITE: &str = "systems-hard";

pub const NO_TARGET: &str = "Pick a task or suite, or enter a selector.";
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
    pub model: TextEdit,
    pub harness: usize,
    pub engine: usize,
    pub advanced: bool,
    pub also: Vec<usize>,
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
    /// Index into [`MODS`].
    pub mods: usize,
    pub mod_path: TextEdit,
    pub error: Option<&'static str>,
    pub mod_error: Option<&'static str>,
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
            model: TextEdit::new(MODELS[0]),
            harness: 0,
            engine: ENGINES.iter().position(|e| *e == "docker").unwrap_or(0),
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
            mods: 0,
            mod_path: TextEdit::new(""),
            error: None,
            mod_error: None,
        }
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
        self.engine = ENGINES
            .iter()
            .position(|e| *e == d.engine)
            .unwrap_or(self.engine);
        self.harness = HARNESSES
            .iter()
            .position(|&name| name == d.harness)
            .unwrap_or(0);
        self.also.clear();
        self.model = TextEdit::new(&d.model);
        self.k.set(d.k.into());
        self.auto = d.concurrency.is_none();
        self.concurrency.set(d.concurrency.unwrap_or(4).into());
        self.task_default = d.timeout.is_none();
        self.timeout.set(d.timeout.unwrap_or(600) as f64);
        self.notify = d.notify;
    }

    pub fn demo_matrix(&mut self) {
        self.advanced = true;
        self.harness = 0;
        self.also = vec![2];
        self.model = TextEdit::new(MODELS[..2].join(", "));
        self.mods = 0;
        self.alternatives = vec![TextEdit::new(DOTAGENTS)];
        self.disable = TextEdit::new("skill:critique");
        self.auto = false;
        self.tags = TagInput::new(["ablation"]);
        self.notify = true;
    }

    pub fn harnesses(&self) -> impl Iterator<Item = usize> + '_ {
        std::iter::once(self.harness).chain(self.also.iter().copied())
    }

    pub fn toggle_harness(&mut self, i: usize) {
        if !self.advanced {
            self.harness = i;
            self.also.clear();
        } else if self.harness == i {
            if !self.also.is_empty() {
                self.harness = self.also.remove(0);
            }
        } else if let Some(at) = self.also.iter().position(|&x| x == i) {
            self.also.remove(at);
        } else {
            self.also.push(i);
        }
    }

    pub fn takes_model(&self) -> bool {
        self.harnesses()
            .any(|i| !matches!(HARNESSES[i], "oracle" | "custom"))
    }

    pub fn models(&self) -> Vec<String> {
        let mut out = vec![];
        for m in self
            .model
            .text
            .split(',')
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            if !out.iter().any(|x| x == m) {
                out.push(m.to_owned());
            }
        }
        out
    }

    pub fn toggle_model(&mut self, m: &str) {
        let mut models = self.models();
        if !self.advanced {
            models = vec![m.to_owned()];
        } else if let Some(at) = models.iter().position(|x| x == m) {
            models.remove(at);
        } else {
            models.push(m.to_owned());
        }
        self.model = TextEdit::new(models.join(", "));
    }

    /// Models one click away: the defaults, then whatever the runs on screen were made with.
    pub fn model_choices(data: &Dataset) -> Vec<String> {
        let mut out: Vec<String> = MODELS.iter().map(|m| (*m).to_owned()).collect();
        let mut runs: Vec<&crate::data::Run> = data.runs.iter().collect();
        runs.sort_by_key(|r| std::cmp::Reverse(r.started_unix));
        for r in runs {
            let known = out.contains(&r.model);
            if !known && !r.model.is_empty() && r.harness != "oracle" && r.model != "oracle" {
                out.push(r.model.clone());
            }
        }
        out.truncate(MODEL_CHIPS);
        out
    }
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

        n.mods = 1;
        assert!(n.command().contains(" --mod ~/Programming/dotagents "));
        let sent = n.spec().mods;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].ends_with("/Programming/dotagents") && !sent[0].starts_with('~'));

        n.mods = 2;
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
        n.harness = HARNESSES.iter().position(|&h| h == "oracle").unwrap();
        assert!(n.check());
        assert!(!n.command().contains("--mod") && !n.command().contains("--model"));
        assert!(n.spec().mods.is_empty() && n.spec().models.is_empty());
    }

    #[test]
    fn model_chips_are_the_defaults_then_the_models_runs_used() {
        let data = demo::dataset();
        let models = NewRun::model_choices(&data);
        assert_eq!(models[..MODELS.len()], MODELS);
        assert!(models.len() <= MODEL_CHIPS);
        let mut unique = models.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), models.len());
        assert!(models.iter().all(|m| m != "oracle"));
        assert_eq!(NewRun::model_choices(&Dataset::default()), MODELS);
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
