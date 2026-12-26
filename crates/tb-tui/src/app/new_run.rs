use super::{Command, Data, Line, Matrix, State, Tasks, prefs::input_tail};
use crate::{
    charts::clip_text,
    launch::{ENGINES, FALLBACK_MODEL, HARNESSES, mod_variant, preview},
    views::tasks,
};
use opentui::prelude::{KeyCode, KeyEvent};
use std::collections::BTreeSet;
use tb_core::RunSpec;

#[derive(Copy, Clone, PartialEq, Eq)]
enum Row {
    Targets,
    Model,
    Harness,
    Engine,
    K,
    Concurrency,
    Timeout,
    Mods,
    Name,
    Tags,
    Profile,
    Notify,
}
use Row::*;
const ROWS: [(Row, &str); 12] = [
    (Targets, "Tasks"),
    (Model, "Model"),
    (Harness, "Harness"),
    (Engine, "Engine"),
    (K, "Attempts (k)"),
    (Concurrency, "Concurrency"),
    (Timeout, "Timeout"),
    (Mods, "Mods"),
    (Name, "Name"),
    (Tags, "Tags"),
    (Profile, "Profile"),
    (Notify, "Notify"),
];
const SIMPLE: usize = 5;

impl Row {
    fn range(self) -> Option<(u32, u32)> {
        match self {
            K => Some((1, 999)),
            Concurrency => Some((1, 256)),
            Timeout => Some((10, 14400)),
            _ => None,
        }
    }
    fn custom(self) -> bool {
        matches!(self, Targets | Model | Mods)
    }
}

struct Picker {
    original: Vec<String>,
    filter: String,
    cursor: usize,
}

#[derive(PartialEq)]
enum Edit {
    Filter,
    Custom,
    Value,
}

pub(super) struct NewRun {
    draft: RunSpec,
    targets: Vec<String>,
    models: Vec<String>,
    mods: Vec<String>,
    row: usize,
    advanced: bool,
    preview_only: bool,
    picker: Option<Picker>,
    edit: Option<(Edit, String)>,
    pub sending: bool,
    pub message: Option<String>,
    pub copy: Option<String>,
}

fn unique(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    values
        .into_iter()
        .filter(|s| !s.trim().is_empty() && !s.contains(char::is_control) && seen.insert(s.clone()))
        .collect()
}

impl NewRun {
    pub fn open(s: &State) -> Self {
        let data = &s.data;
        let mut draft = s.launch_defaults();
        draft.tasks = vec![
            if s.screen == Tasks {
                tasks::selected(s)
            } else {
                None
            }
            .unwrap_or("@all")
            .into(),
        ];
        let mut targets = vec!["@all".into()];
        let suites = data
            .suite_names
            .iter()
            .chain(data.suites.values())
            .collect::<BTreeSet<_>>();
        targets.extend(suites.into_iter().map(|suite| format!("@{suite}")));
        targets.extend_from_slice(&data.tasks);
        let tags = data.task_tags.values().flatten().collect::<BTreeSet<_>>();
        targets.extend(tags.into_iter().map(|tag| format!("tag:{tag}")));
        let history = data
            .runs
            .iter()
            .filter_map(|r| data.trials.get(&r.run_id))
            .flatten()
            .map(|t| t.model.clone());
        draft.models = unique(draft.models);
        let models = unique(
            draft
                .models
                .iter()
                .cloned()
                .chain([FALLBACK_MODEL.into()])
                .chain(history),
        );
        if draft.models.is_empty() {
            draft.models.push(models[0].clone());
        }
        if draft.mods.is_empty() {
            draft.mods.push("none".into());
        }
        let mods = unique(
            [
                "none".into(),
                mod_variant("~/Programming/dotagents").unwrap(),
            ]
            .into_iter()
            .chain(draft.mods.iter().cloned()),
        );
        draft.k = draft.k.clamp(1, 999);
        draft.concurrency = draft.concurrency.map(|n| n.clamp(1, 256));
        draft.timeout_secs = draft.timeout_secs.map(|n| n.clamp(10, 14400));
        Self {
            draft,
            targets: unique(targets),
            models,
            mods,
            row: 0,
            advanced: false,
            preview_only: s.demo || s.offline,
            picker: None,
            edit: None,
            sending: false,
            message: None,
            copy: None,
        }
    }

    fn field(&self) -> Row {
        ROWS[self.row].0
    }
    fn rows(&self) -> usize {
        if self.advanced { ROWS.len() } else { SIMPLE }
    }

    fn disabled(&self, row: Row) -> bool {
        match row {
            Model => self.draft.harnesses == ["oracle"],
            Mods => self
                .draft
                .harnesses
                .iter()
                .all(|h| matches!(h.as_str(), "oracle" | "custom")),
            _ => false,
        }
    }

    fn spec(&self) -> RunSpec {
        let mut spec = self.draft.clone();
        if self.disabled(Model) {
            spec.models.clear();
        }
        if self.disabled(Mods) {
            spec.mods = vec!["none".into()];
        }
        spec
    }

    fn number(&self, row: Row) -> u32 {
        match row {
            K => self.draft.k,
            Concurrency => self.draft.concurrency.unwrap_or_default(),
            Timeout => self.draft.timeout_secs.unwrap_or_default() as u32,
            _ => unreachable!(),
        }
    }
    fn set_number(&mut self, n: u32) {
        match self.field() {
            K => self.draft.k = n,
            Concurrency => self.draft.concurrency = (n > 0).then_some(n),
            Timeout => self.draft.timeout_secs = (n > 0).then_some(n.into()),
            _ => unreachable!(),
        }
    }
    fn value(&self, row: Row) -> String {
        let d = &self.draft;
        if self.disabled(row) {
            return "—".into();
        }
        match row {
            Targets => d.tasks.join(", "),
            Model => d.models.join(", "),
            Harness => d.harnesses.join(", "),
            Engine => d.engine.clone(),
            K => d.k.to_string(),
            Concurrency => d.concurrency.map_or("auto".into(), |n| n.to_string()),
            Timeout => d.timeout_secs.map_or("default".into(), |n| format!("{n}s")),
            Mods => d.mods.join(", "),
            Name => d.name.clone(),
            Tags => d.tags.join(", "),
            Profile => d.profile.clone().unwrap_or_default(),
            Notify => if d.notify { "on" } else { "off" }.into(),
        }
    }
    fn choices(&self) -> Vec<&str> {
        let list = match self.field() {
            Targets => &self.targets,
            Model => &self.models,
            Harness => return HARNESSES.to_vec(),
            Engine => return ENGINES.to_vec(),
            Mods => &self.mods,
            _ => return vec![],
        };
        list.iter().map(String::as_str).collect()
    }
    fn visible(&self) -> Vec<&str> {
        let mut items = self.choices();
        if let Some(p) = &self.picker
            && !p.filter.is_empty()
        {
            let q = p.filter.to_lowercase();
            items.retain(|s| s.to_lowercase().contains(&q));
        }
        items
    }
    fn selected(&self) -> &[String] {
        match self.field() {
            Targets => &self.draft.tasks,
            Model => &self.draft.models,
            Harness => &self.draft.harnesses,
            Engine => std::slice::from_ref(&self.draft.engine),
            Mods => &self.draft.mods,
            _ => &[],
        }
    }
    fn select(&mut self, mut values: Vec<String>) {
        match self.field() {
            Targets => self.draft.tasks = values,
            Model => self.draft.models = values,
            Harness => self.draft.harnesses = values,
            Engine => self.draft.engine = values.remove(0),
            Mods => self.draft.mods = values,
            _ => unreachable!(),
        }
    }
    fn toggle(&mut self, item: String) {
        let mut values = self.selected().to_vec();
        if self.field() == Engine || (self.field() == Targets && item == "@all") {
            values = vec![item];
        } else if values.contains(&item) {
            values.retain(|s| s != &item);
        } else {
            if self.field() == Targets {
                values.retain(|s| s != "@all");
            }
            values.push(item);
        }
        self.select(values);
    }
    fn step(&mut self, delta: i32) {
        let row = self.field();
        if let Some((lo, hi)) = row.range() {
            let n = self.number(row);
            let next = n.saturating_add_signed(delta);
            self.set_number(if row != K && n <= lo && delta < 0 {
                0
            } else {
                next.clamp(lo, hi)
            });
        } else if row == Notify {
            self.draft.notify = !self.draft.notify;
        } else if !self.selected().is_empty() {
            let items = self.choices();
            let index = items
                .iter()
                .position(|s| *s == self.selected()[0])
                .unwrap_or_default();
            let index = (index as i32 + delta.signum()).rem_euclid(items.len() as i32);
            self.select(vec![items[index as usize].into()]);
        }
    }
    fn start_picker(&mut self, data: &Data) {
        let cursor = self
            .choices()
            .iter()
            .position(|s| self.selected().iter().any(|v| v == s))
            .unwrap_or_default();
        self.picker = Some(Picker {
            original: self.selected().to_vec(),
            filter: String::new(),
            cursor,
        });
        self.focus_task(data);
    }
    fn focus_task(&mut self, data: &Data) {
        if self.field() != Targets || self.draft.tasks.is_empty() {
            return;
        }
        let Some(task) = matching_tasks(&self.draft.tasks, data).and_then(|mut tasks| tasks.next())
        else {
            return;
        };
        if let Some(cursor) = self.targets.iter().position(|item| item == task) {
            let pick = self.picker.as_mut().unwrap();
            pick.filter.clear();
            pick.cursor = cursor;
        }
    }
    fn picker_key(&mut self, key: &KeyEvent, data: &Data) {
        let p = self.picker.as_ref().unwrap();
        if key.matches("escape") {
            let original = self.picker.take().unwrap().original;
            self.select(original);
        } else if key.matches("enter") {
            if self.field() == Engine {
                let Some(&item) = self.visible().get(p.cursor) else {
                    self.message = Some("Clear the filter to see engines".into());
                    return;
                };
                self.toggle(item.into());
            }
            if self.selected().is_empty() {
                self.message = Some("Select at least one option".into());
            } else {
                self.picker = None;
            }
        } else if key.matches("/") {
            self.edit = Some((Edit::Filter, p.filter.clone()));
        } else if key.matches("ctrl+u") {
            let pick = self.picker.as_mut().unwrap();
            pick.filter.clear();
            pick.cursor = 0;
            self.focus_task(data);
        } else if key.matches("i") && self.field().custom() {
            self.edit = Some((Edit::Custom, p.filter.clone()));
        } else if key.matches("space") {
            if let Some(&item) = self.visible().get(p.cursor) {
                let suite = self.field() == Targets && item.starts_with('@');
                self.toggle(item.into());
                if suite {
                    self.focus_task(data);
                }
            }
        } else if let Some(delta) = movement(key) {
            let n = self.visible().len().max(1);
            self.picker.as_mut().unwrap().cursor =
                (p.cursor as isize + delta).rem_euclid(n as isize) as usize;
        }
    }

    fn commit(&mut self, mode: &Edit, text: &str) -> Result<(), &'static str> {
        let row = self.field();
        let text = text.trim();
        match mode {
            Edit::Filter => {}
            Edit::Custom => {
                if text.is_empty() || text.starts_with('-') {
                    return Err("Enter a value");
                }
                let value = if row == Mods {
                    mod_variant(text)?
                } else {
                    text.into()
                };
                let choices = match row {
                    Targets => &mut self.targets,
                    Model => &mut self.models,
                    Mods => &mut self.mods,
                    _ => unreachable!(),
                };
                if !choices.contains(&value) {
                    choices.push(value.clone());
                }
                let cursor = choices.iter().position(|s| s == &value).unwrap();
                let p = self.picker.as_mut().unwrap();
                p.cursor = cursor;
                p.filter.clear();
                if !self.selected().contains(&value) {
                    self.toggle(value);
                }
            }
            Edit::Value => match row {
                Name => self.draft.name = text.into(),
                Profile => self.draft.profile = (!text.is_empty()).then(|| text.into()),
                Tags => self.draft.tags = unique(text.split(',').map(|s| s.trim().into())),
                _ => {
                    let (lo, hi) = row.range().unwrap();
                    if text.is_empty() && row != K {
                        self.set_number(0);
                    } else if let Ok(n) = text.parse()
                        && (lo..=hi).contains(&n)
                    {
                        self.set_number(n);
                    } else {
                        return Err("Outside allowed range");
                    }
                }
            },
        }
        Ok(())
    }

    fn edit_key(&mut self, key: &KeyEvent) {
        let (mode, mut text) = self.edit.take().unwrap();
        let numeric = self.field().range().is_some();
        if key.matches("escape") {
            if mode == Edit::Filter {
                let p = self.picker.as_mut().unwrap();
                p.filter.clear();
                p.cursor = 0;
            }
            return;
        } else if key.matches("enter") {
            match self.commit(&mode, &text) {
                Ok(()) => return,
                Err(msg) => self.message = Some(msg.into()),
            }
        } else if key.matches("ctrl+u") {
            text.clear();
        } else if key.matches("backspace") {
            text.pop();
        } else if let KeyCode::Char(c) = key.code
            && !c.is_control()
            && (!numeric || c.is_ascii_digit())
        {
            text.push(c);
        }
        if mode == Edit::Filter {
            let p = self.picker.as_mut().unwrap();
            p.filter = text.clone();
            p.cursor = 0;
        }
        self.edit = Some((mode, text));
    }

    /// True only for a launch request, never for Enter inside an editor.
    fn key(&mut self, key: &KeyEvent, defaults: &tb_core::RunDefaults, data: &Data) -> bool {
        self.message = None;
        let row = self.field();
        if self.edit.is_some() {
            let refocus = match &self.edit {
                Some((Edit::Custom, text)) => key.matches("enter") && text.trim().starts_with('@'),
                Some((Edit::Filter, text)) => {
                    key.matches("escape") || (key.matches("enter") && text.is_empty())
                }
                _ => false,
            };
            self.edit_key(key);
            if refocus && self.edit.is_none() {
                self.focus_task(data);
            }
        } else if self.picker.is_some() {
            self.picker_key(key, data);
        } else if key.matches("a") || key.matches("tab") || key.matches("shift+tab") {
            self.advanced = !self.advanced;
            self.row = self.row.min(self.rows() - 1);
        } else if let Some(delta) = movement(key) {
            self.row = (self.row as isize + delta).rem_euclid(self.rows() as isize) as usize;
        } else if key.matches("y") {
            self.copy = Some(preview(&self.spec(), defaults));
        } else if key.matches("ctrl+enter")
            || (key.matches("enter") && matches!(row, Targets | Model | Harness | Engine | Mods))
        {
            return true;
        } else if !self.disabled(row) {
            if let KeyCode::Char(c) = key.code
                && c.is_ascii_digit()
                && row.range().is_some()
            {
                self.edit = Some((Edit::Value, c.to_string()));
            } else if !self.selected().is_empty()
                && (key.matches("space") || key.matches("/") || key.matches("i"))
            {
                self.start_picker(data);
                if !key.matches("space") {
                    self.picker_key(key, data);
                }
            } else if key.matches("enter") || key.matches("space") || key.matches("i") {
                if row == Notify {
                    self.step(1);
                } else {
                    let text = if row.range().is_some() {
                        String::new()
                    } else {
                        self.value(row)
                    };
                    self.edit = Some((Edit::Value, text));
                }
            } else if key.matches("shift+h") {
                self.step(-5);
            } else if key.matches("shift+l") {
                self.step(5);
            } else {
                match key.code {
                    KeyCode::Char('H') => self.step(-5),
                    KeyCode::Char('L') => self.step(5),
                    KeyCode::Char('h' | '-') | KeyCode::Left => self.step(-1),
                    KeyCode::Char('l' | '+') | KeyCode::Right => self.step(1),
                    _ => {}
                }
            }
        }
        false
    }

    pub fn hints(&self) -> &'static str {
        if self.sending {
            return "Submitting…";
        }
        if let Some((mode, _)) = &self.edit {
            return match (mode, self.field()) {
                (Edit::Filter, _) => "Enter finish filter   Ctrl+U clear   Esc cancel",
                (Edit::Custom, Mods) => {
                    "path?disable=skill:x&set=key=value&strip-missing-secrets=true  Enter add"
                }
                (Edit::Custom, _) => "Enter add  Ctrl+U clear  Esc cancel",
                (_, K) => "1–999  Enter save  Esc cancel",
                (_, Concurrency) => "1–256  blank auto  Enter save  Esc cancel",
                (_, Timeout) => "10–14400 seconds  blank default  Enter save  Esc cancel",
                (_, Tags) => "Comma-separated tags  Enter save  Ctrl+U clear  Esc cancel",
                _ => "Enter save  Ctrl+U clear  Esc cancel",
            };
        }
        if self.picker.is_some() {
            return match self.field() {
                Engine => "↑↓ move   / filter   Enter select   Esc cancel",
                Harness => "↑↓ move   Space toggle   / filter   Enter apply   Esc cancel",
                _ => "↑↓ move   Space toggle   / filter   i custom   Enter apply   Esc cancel",
            };
        }
        match (self.field(), self.preview_only) {
            (K | Concurrency | Timeout, true) => {
                "↑↓ field   ←→ ±1   H/L ±5   Enter edit   Tab options   y copy   Esc cancel"
            }
            (K | Concurrency | Timeout, false) => {
                "↑↓ field   ←→ ±1   H/L ±5   Enter edit   Tab options   Ctrl+Enter launch"
            }
            (Name | Tags | Profile | Notify, true) => {
                "↑↓ field   Enter edit   Tab simple   y copy   Esc cancel"
            }
            (Name | Tags | Profile | Notify, false) => {
                "↑↓ field   Enter edit   Tab simple   Ctrl+Enter launch   Esc cancel"
            }
            (row, _) if self.disabled(row) => {
                "↑↓ field   Change Harness to enable this field   Esc cancel"
            }
            (_, true) => "↑↓ field   ←→ cycle   Space pick   Tab options   y copy   Esc cancel",
            (_, false) => {
                "↑↓ field   ←→ cycle   Space pick   Tab options   y copy   Enter launch   Esc cancel"
            }
        }
    }

    pub fn render(&self, s: &State, w: usize, h: usize) -> Vec<Line> {
        let p = s.palette();
        let spec = self.spec();
        let notice = if self.sending {
            Some(("Submitting…", p.accent))
        } else if let Some(msg) = self.message.as_deref() {
            Some((msg, p.warn))
        } else if s.demo {
            Some(("Demo mode · launch disabled", p.muted))
        } else if s.offline {
            Some(("Offline · connect to tbd to launch runs", p.warn))
        } else if s.data.tasks.is_empty() && spec.tasks == ["@all"] {
            Some((
                "No tasks discovered · select Tasks and press i to add a path",
                p.warn,
            ))
        } else {
            None
        };
        let dimensions = if self.picker.is_some() && self.selected().is_empty() {
            Some((0, 0))
        } else {
            trial_count(&spec, &s.data)
        };
        let count = dimensions.map_or_else(
            || "trial count pending discovery".into(),
            |(_, n)| format!("{n} trial{}", if n == 1 { "" } else { "s" }),
        );
        let indent = " ".repeat(w.saturating_sub(88) / 2);
        let width = w.saturating_sub(2 * indent.len() + 2);
        let line = |text: &str, color| {
            vec![(
                format!(
                    "{indent}  {}",
                    clip_text(&text.replace(char::is_control, " "), width)
                ),
                color,
            )]
        };
        let choices = self.picker.as_ref().map(|_| self.visible());
        let mut lines = vec![];
        if h >= 4 {
            let title = if let (Some(pick), Some(items)) = (&self.picker, &choices) {
                let filter = if self.edit.is_none() && !pick.filter.is_empty() {
                    format!("   /{}", pick.filter)
                } else {
                    String::new()
                };
                format!(
                    "{}  {}/{}  ·  {} selected  ·  {count}{filter}",
                    ROWS[self.row].1,
                    (pick.cursor + 1).min(items.len()),
                    items.len(),
                    self.selected().len()
                )
            } else {
                let mut axes = vec![];
                if let Some((tasks, _)) = dimensions {
                    axes.push(format!("{tasks} task{}", if tasks == 1 { "" } else { "s" }));
                }
                for (n, label) in [
                    (spec.models.len(), "models"),
                    (spec.harnesses.len(), "harnesses"),
                    (spec.mods.len(), "mods"),
                ] {
                    if n > 1 {
                        axes.push(format!("{n} {label}"));
                    }
                }
                axes.push(format!("k={}", spec.k));
                let mode = if self.advanced { "advanced" } else { "simple" };
                let full = format!("new run  /  {mode}    {} = {count}", axes.join(" × "));
                if dimensions.is_some() && full.chars().count() <= width {
                    full
                } else {
                    format!("new run  /  {mode}    {count}  ·  k={}", spec.k)
                }
            };
            lines.push(line(&title, p.accent));
        }
        if h >= self.rows() + 6 {
            lines.push(vec![]);
        }
        if let Some((mode, text)) = &self.edit
            && self.picker.is_some()
        {
            let prompt = match mode {
                Edit::Filter => "Filter",
                Edit::Custom => "Add",
                Edit::Value => ROWS[self.row].1,
            };
            lines.push(line(
                &format!(
                    "{prompt}: {}",
                    input_tail(text, width.saturating_sub(prompt.len() + 2))
                ),
                p.ink,
            ));
        }
        let mut footer = vec![];
        if h > lines.len() + 2 && self.picker.is_none() {
            let command = preview(&spec, &s.defaults);
            let text = if spec.profile.is_some() {
                format!("≈ {command}")
            } else {
                command
            };
            if h >= self.rows() + 9 && self.edit.is_none() && !self.sending {
                footer.push(line("Command   ·   y copy", p.accent));
            } else if h >= self.rows() + 9 {
                footer.push(line("Command", p.accent));
            }
            if h >= self.rows() + 13
                && let Some((first, rest)) = wrap_command(&text, width)
            {
                footer.push(line(first, p.ink));
                footer.push(line(rest, p.ink));
            } else {
                footer.push(line(&text, p.ink));
            }
        }
        if let Some((msg, color)) = notice
            && h > lines.len() + 1
        {
            footer.push(line(msg, color));
        }
        let room = h.saturating_sub(lines.len() + footer.len());
        if let (Some(pick), Some(items)) = (&self.picker, choices) {
            if items.is_empty() && room > 0 {
                lines.push(line("No matches · Ctrl+U clears the filter", p.muted));
            }
            let start = pick
                .cursor
                .saturating_sub(room / 2)
                .min(items.len().saturating_sub(room));
            let included = if self.field() == Targets && !spec.tasks.is_empty() {
                matching_tasks(&spec.tasks, &s.data)
                    .map(|tasks| tasks.map(String::as_str).collect::<BTreeSet<_>>())
            } else {
                None
            };
            for (i, item) in items.into_iter().enumerate().skip(start).take(room) {
                let direct = self.selected().iter().any(|s| s == item);
                let implied = !direct && included.as_ref().is_some_and(|ids| ids.contains(item));
                let mark = if direct || implied { "[x]" } else { "[ ]" };
                let active = i == pick.cursor;
                lines.push(line(
                    &format!(
                        "{} {mark} {item}{}",
                        if active { "›" } else { " " },
                        if implied { "  · included" } else { "" }
                    ),
                    if active { p.accent } else { p.ink },
                ));
            }
        } else {
            let start = (self.row + 1).saturating_sub(room);
            let end = self.rows().min(start + room);
            for (i, &(row, label)) in ROWS.iter().enumerate().take(end).skip(start) {
                if self.advanced && room >= self.rows() + 4 {
                    let section = match row {
                        Concurrency => Some("Execution"),
                        Name => Some("Run details"),
                        _ => None,
                    };
                    if let Some(title) = section {
                        lines.push(vec![]);
                        lines.push(line(title, p.accent));
                    }
                }
                let (mark, color) = if i == self.row {
                    ("› ", p.accent)
                } else {
                    ("  ", p.muted)
                };
                let available = width.saturating_sub(16);
                let value = if i == self.row
                    && let Some((Edit::Value, text)) = &self.edit
                {
                    input_tail(text, available)
                } else if self.disabled(row) {
                    "Unused by this harness".into()
                } else {
                    self.value(row).replace(char::is_control, " ")
                };
                let muted = self.disabled(row) || value.is_empty();
                let value = if value.is_empty() {
                    if row == Name { "auto" } else { "optional" }
                } else {
                    &value
                };
                lines.push(vec![
                    (format!("{indent}{mark}{label:<16}"), color),
                    (
                        clip_text(value, available),
                        if muted {
                            p.muted
                        } else if i == self.row {
                            p.accent
                        } else {
                            p.ink
                        },
                    ),
                ]);
            }
        }
        if lines.len() + footer.len() < h {
            lines.push(vec![]);
        }
        lines.extend(footer);
        if self.picker.is_none() {
            let mut padding = vec![vec![]; h.saturating_sub(lines.len()) / 2];
            padding.append(&mut lines);
            lines = padding;
        }
        lines.truncate(h);
        lines
    }
}

fn wrap_command(text: &str, width: usize) -> Option<(&str, &str)> {
    let (limit, next) = text.char_indices().nth(width)?;
    // Keep flags with their values when the pair fits on the next line.
    let split = text
        .rmatch_indices(" --")
        .map(|(i, _)| i)
        .find(|&i| i <= limit)
        .filter(|&i| text[i + 1..].chars().count() <= width)
        .or_else(|| text[..limit + next.len_utf8()].rfind(' '))?;
    Some((&text[..split], &text[split + 1..]))
}

fn movement(key: &KeyEvent) -> Option<isize> {
    if key.matches("up") || key.matches("k") {
        Some(-1)
    } else if key.matches("down") || key.matches("j") {
        Some(1)
    } else {
        None
    }
}

/// Match the discovery union, then apply tag filters once. A path or glob
/// outside the snapshot has an unknown cardinality until daemon discovery.
fn matching_tasks<'a>(
    selectors: &'a [String],
    data: &'a Data,
) -> Option<impl Iterator<Item = &'a String>> {
    let mut tags = vec![];
    let mut excluded = vec![];
    let mut ids = BTreeSet::new();
    let mut suites = BTreeSet::new();
    for selector in selectors {
        if let Some(tag) = selector.strip_prefix("tag:") {
            tags.push(tag);
        } else if let Some(tag) = selector.strip_prefix("!tag:") {
            excluded.push(tag);
        } else if selector == "@all" {
            continue;
        } else if let Some(suite) = selector.strip_prefix('@') {
            if !data.suites.values().any(|s| s == suite) {
                return None;
            }
            suites.insert(suite);
        } else if data.tasks.contains(selector) {
            ids.insert(selector);
        } else {
            return None;
        }
    }
    Some(data.tasks.iter().filter(move |id| {
        let has = |tag: &&str| {
            data.task_tags
                .get(*id)
                .is_some_and(|v| v.iter().any(|t| t.eq_ignore_ascii_case(tag)))
        };
        ((ids.is_empty() && suites.is_empty())
            || ids.contains(id)
            || data
                .suites
                .get(*id)
                .is_some_and(|s| suites.contains(s.as_str())))
            && (tags.is_empty() || tags.iter().any(has))
            && !excluded.iter().any(has)
    }))
}

fn trial_count(spec: &RunSpec, data: &Data) -> Option<(usize, usize)> {
    let tasks = matching_tasks(&spec.tasks, data)?.count();
    let mut matrix = spec.clone();
    matrix.tasks = vec!["preview".into()];
    Some((
        tasks,
        tasks.checked_mul(matrix.expand("preview").ok()?.len())?,
    ))
}

impl State {
    pub(super) fn launch_key(&mut self, key: &KeyEvent) {
        let Some(dialog) = self.new_run.as_mut() else {
            return;
        };
        if dialog.sending {
            return;
        }
        if key.matches("escape") && dialog.edit.is_none() && dialog.picker.is_none() {
            self.new_run = None;
            return;
        }
        if !dialog.key(key, &self.defaults, &self.data) || self.demo || self.offline {
            return;
        }
        let mut spec = dialog.spec();
        if trial_count(&spec, &self.data) == Some((0, 0)) {
            dialog.message = Some("No tasks match these selectors".into());
            return;
        }
        if spec.name.is_empty() {
            spec.name = format!("run-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
        }
        spec.tasks.retain(|s| s != "@all");
        if self
            .tx
            .as_ref()
            .is_some_and(|tx| tx.send(Command::Launch(Box::new(spec))).is_ok())
        {
            dialog.sending = true;
        } else {
            dialog.message = Some("Daemon client unavailable".into());
        }
    }
    // The SSE event, POST acknowledgement and refreshed snapshot can arrive in any order.
    pub(super) fn select_launch(&mut self, snapshot: bool) {
        if let Some(id) = &self.pending_id
            && let Some(i) = self.data.runs.iter().position(|r| &r.run_id == id)
        {
            // Only a snapshot containing the new ID can supersede an in-flight stale load.
            if snapshot {
                self.pending_id = None;
            }
            self.select_screen(Matrix);
            self.run = i;
            self.row = 0;
            self.col = 0;
            self.task_row = 0;
            self.attempt = 0;
            self.baseline();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_wraps_before_the_flag_not_inside_its_value() {
        let command =
            "tb run broken-tui-keybind-audit --model '~deepseek/deepseek-flash-latest' --mod none";
        for width in 74..command.len() {
            let (first, rest) = wrap_command(command, width).unwrap();
            assert_eq!(rest, "--mod none");
            assert_eq!(format!("{first} {rest}"), command);
        }
        assert_eq!(wrap_command(command, command.len()), None);
    }

    #[test]
    fn suite_change_and_reopen_reveal_first_member_without_rewriting_targets() {
        for (w, h) in [(96, 28), (120, 36)] {
            let app = opentui::testing::TestApp::new(w, h);
            let mut state = State {
                offline: true,
                ..Default::default()
            };
            for i in 0..100 {
                let id = format!("task-{i:03}");
                let suite = if i < 70 { "early" } else { "late" };
                state.data.suites.insert(id.clone(), suite.into());
                state.data.tasks.push(id);
            }
            let ui = crate::app::mount(&app, state);
            let focused = |task: &str| {
                let frame = app.render();
                assert!((0..h).any(|i| frame.row(i.into()).contains(&format!("› [x] {task}"))));
            };
            for key in ["n", "space"] {
                app.press(key);
            }
            focused("task-000");
            app.press("/");
            app.type_text("@late");
            for key in ["enter", "space"] {
                app.press(key);
            }
            focused("task-070");
            app.press("j");
            focused("task-071");
            for key in ["enter", "space"] {
                app.press(key);
            }
            focused("task-070");
            assert_eq!(
                ui.borrow().state.new_run.as_ref().unwrap().spec().tasks,
                ["@late"]
            );
            for key in ["escape", "left", "space"] {
                app.press(key);
            }
            focused("task-000");
        }
    }

    #[test]
    fn offline_picker_recovers_from_no_matches_and_keeps_edits_local() {
        for (w, h) in [(96, 28), (120, 36)] {
            let app = opentui::testing::TestApp::new(w, h);
            let ui = crate::app::mount(
                &app,
                State {
                    offline: true,
                    ..Default::default()
                },
            );
            for key in ["n", "tab", "space", "/"] {
                app.press(key);
            }
            app.type_text("missing");
            app.press("enter");
            let frame = || {
                let frame = app.render();
                (0..h)
                    .map(|i| frame.row(i.into()).to_owned())
                    .collect::<String>()
            };
            assert!(frame().contains("No matches"));
            app.press("ctrl+u");
            assert!(frame().contains("[x] @all"));
            for key in ["escape", "j", "j", "j", "space", "j", "enter", "ctrl+enter"] {
                app.press(key);
            }
            let text = frame();
            assert!(
                text.contains("Offline") && text.contains("local-ns") && text.contains("Notify")
            );
            assert!(!ui.borrow().state.new_run.as_ref().unwrap().sending);
        }
    }

    #[test]
    fn overlapping_targets_and_tag_filters_count_each_trial_once() {
        let data = Data {
            tasks: ["a", "b", "c"].map(String::from).into(),
            suites: [("a".into(), "sys".into()), ("b".into(), "sys".into())].into(),
            task_tags: [
                ("a".into(), vec!["rust".into()]),
                ("c".into(), vec!["rust".into()]),
            ]
            .into(),
            ..Default::default()
        };
        let mut spec = RunSpec {
            tasks: ["@sys", "a", "c", "tag:RUST"].map(String::from).into(),
            models: ["model-a", "model-b"].map(String::from).into(),
            harnesses: ["pi", "codex"].map(String::from).into(),
            mods: ["none", "/mods"].map(String::from).into(),
            k: 7,
            ..Default::default()
        };
        assert_eq!(trial_count(&spec, &data), Some((2, 112)));
        spec.tasks = vec!["a".into(), "c".into()];
        assert_eq!(
            trial_count(&spec, &data),
            Some((2, spec.expand("test").unwrap().count()))
        );
        spec.tasks.push("!tag:rust".into());
        assert_eq!(trial_count(&spec, &data), Some((0, 0)));
        spec.tasks.push("./external".into());
        assert_eq!(trial_count(&spec, &data), None);
    }

    #[test]
    fn numeric_bounds_and_optional_resets() {
        let mut dialog = NewRun::open(&State::default());
        for (row, lo, hi) in [(K, 1, 999), (Concurrency, 1, 256), (Timeout, 10, 14400)] {
            dialog.row = ROWS.iter().position(|r| r.0 == row).unwrap();
            dialog.commit(&Edit::Value, &hi.to_string()).unwrap();
            dialog.step(5);
            assert_eq!(dialog.number(row), hi);
            assert!(dialog.commit(&Edit::Value, &(hi + 1).to_string()).is_err());
            assert!(dialog.commit(&Edit::Value, &(lo - 1).to_string()).is_err());
            dialog.set_number(lo);
            dialog.step(-1);
            assert_eq!(dialog.number(row), u32::from(row == K));
            if row != K {
                dialog.step(1);
                assert_eq!(dialog.number(row), lo);
                dialog.commit(&Edit::Value, "").unwrap();
                assert_eq!(dialog.number(row), 0);
            }
        }
    }

    #[test]
    fn alternatives_survive_switching_to_oracle_and_back() {
        let mut dialog = NewRun::open(&State::default());
        dialog.row = ROWS.iter().position(|r| r.0 == Mods).unwrap();
        dialog.start_picker(&Data::default());
        dialog
            .commit(&Edit::Custom, "/tmp/a+b?set=key=a&b")
            .unwrap();
        assert_eq!(dialog.spec().mods, ["none", "/tmp/a%2Bb?set=key=a%26b"]);
        dialog.draft.harnesses = vec!["oracle".into()];
        assert_eq!(dialog.spec().mods, ["none"]);
        assert!(dialog.spec().models.is_empty());
        dialog.draft.harnesses.push("opencode".into());
        assert_eq!(dialog.spec().mods.len(), 2);
        assert_eq!(dialog.spec().models.len(), 1);
    }
}
