use super::{Command, Line, Matrix, State, Tasks};
use crate::launch::{FIELDS, RunForm, command};
use opentui::prelude::KeyEvent;

pub(super) struct NewRun {
    targets: Vec<String>,
    selected: usize,
    row: usize,
    form: RunForm,
    pub sending: bool,
    pub message: Option<String>,
}

impl NewRun {
    pub fn open(s: &State) -> Self {
        let mut targets = vec!["@all".into()];
        let mut suites: Vec<_> = if s.data.suite_names.is_empty() {
            s.data.suites.values().collect()
        } else {
            s.data.suite_names.iter().collect()
        };
        suites.sort();
        suites.dedup();
        targets.extend(suites.into_iter().map(|name| format!("@{name}")));
        let selected = if s.screen == Tasks && s.row < s.data.tasks.len() {
            targets.len() + s.row
        } else {
            0
        };
        targets.extend_from_slice(&s.data.tasks);
        let models = s
            .data
            .runs
            .iter()
            .filter_map(|r| s.data.trials.get(&r.run_id))
            .flatten()
            .map(|t| t.model.clone());
        let form = RunForm::new(&s.defaults, models);
        Self {
            targets,
            selected,
            row: 0,
            form,
            sending: false,
            message: None,
        }
    }
    fn spec(&self) -> tb_core::RunSpec {
        self.form
            .spec(std::slice::from_ref(&self.targets[self.selected]))
    }
    pub fn render(&self, s: &State, w: usize, h: usize) -> Vec<Line> {
        let p = s.palette();
        let mut lines = vec![];
        for (i, (label, value)) in std::iter::once(("Target", self.targets[self.selected].as_str()))
            .chain(FIELDS.map(|f| (f.label(), self.form.value(f))))
            .enumerate()
        {
            let (mark, c) = if i == self.row {
                ("▌", p.accent)
            } else {
                (" ", p.muted)
            };
            lines.push(vec![
                (format!(" {mark} {label:<12}"), c),
                (value.to_string(), p.ink),
            ]);
        }
        let notice = if self.sending {
            Some("Submitting…")
        } else if s.demo {
            Some("Demo mode · cannot launch runs")
        } else if s.offline {
            Some("Offline · connect to tbd to launch runs")
        } else if s.data.tasks.is_empty() {
            Some("No tasks discovered · refresh before launching")
        } else {
            self.message.as_deref()
        };
        if let Some(text) = notice {
            lines.push(vec![(format!("   {text}"), p.warn)]);
        }
        lines.push(vec![]);
        let preview = command(&self.spec(), &[]);
        let chars: Vec<char> = preview.chars().collect();
        for chunk in chars.chunks(w.saturating_sub(4).max(1)) {
            lines.push(vec![(
                format!("   {}", chunk.iter().collect::<String>()),
                p.accent,
            )]);
        }
        lines
            .into_iter()
            .skip((self.row + 1).saturating_sub(h))
            .collect()
    }
}

impl State {
    pub(super) fn launch_key(&mut self, key: &KeyEvent) {
        let Some(dialog) = self.new_run.as_mut() else {
            return;
        };
        if dialog.sending {
            return;
        }
        if key.matches("escape") {
            self.new_run = None;
            return;
        }
        let n = FIELDS.len() + 1;
        if key.matches("up") || key.matches("k") || key.matches("shift+tab") {
            dialog.row = (dialog.row + n - 1) % n;
        } else if key.matches("down") || key.matches("j") || key.matches("tab") {
            dialog.row = (dialog.row + 1) % n;
        } else if key.matches("enter") {
            if self.demo || self.offline || self.data.tasks.is_empty() {
                return;
            }
            let mut spec = dialog.spec();
            spec.name = format!("run-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
            // Empty selectors mean every configured root on the daemon, as in `tb run @all`.
            if spec.tasks == ["@all"] {
                spec.tasks.clear();
            }
            if self
                .tx
                .as_ref()
                .is_some_and(|tx| tx.send(Command::Launch(Box::new(spec))).is_ok())
            {
                dialog.sending = true;
            } else {
                dialog.message = Some("Daemon client unavailable".into());
            }
        } else {
            let delta = if key.matches("left") || key.matches("h") {
                -1
            } else if key.matches("right") || key.matches("l") || key.matches("space") {
                1
            } else {
                return;
            };
            dialog.message = None;
            if dialog.row == 0 {
                dialog.selected = (dialog.selected as isize + delta)
                    .rem_euclid(dialog.targets.len() as isize)
                    as usize;
            } else {
                dialog.form.cycle(FIELDS[dialog.row - 1], delta);
            }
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
