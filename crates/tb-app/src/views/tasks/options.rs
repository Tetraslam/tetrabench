use std::collections::{BTreeSet, HashMap};

use rune::TextEdit;
use rune_ui::{ButtonTone, Picker, PickerOption, PickerState, ScrubNumber, TextField};
use tb_core::MineDraftRequest;

use super::*;
use crate::client::Scan;

#[derive(Default)]
struct Choice {
    value: String,
    picker: PickerState,
}

impl Choice {
    fn accepts(&self, value: &str) -> bool {
        self.value.is_empty() || self.value == value
    }
}

pub(super) struct Options {
    pub open: bool,
    suite: Choice,
    tag: Choice,
    difficulty: Choice,
    engine: Choice,
    audit: Choice,
    domain: Choice,
    score: ScrubNumber,
    limit: ScrubNumber,
    output: TextEdit,
    names: HashMap<String, TextEdit>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            open: false,
            suite: Choice::default(),
            tag: Choice::default(),
            difficulty: Choice::default(),
            engine: Choice::default(),
            audit: Choice::default(),
            domain: Choice::default(),
            score: ScrubNumber::new(0., 0., 1., 0.01).unwrap().decimals(2),
            limit: ScrubNumber::new(50., 5., 200., 1.).unwrap().decimals(0),
            output: TextEdit::new("benchmarks/mined"),
            names: HashMap::new(),
        }
    }
}

impl Options {
    pub fn filtered(&self, miner: bool) -> bool {
        if miner {
            !self.domain.value.is_empty() || self.score.value() > 0.
        } else {
            [&self.suite, &self.tag, &self.difficulty]
                .iter()
                .any(|c| !c.value.is_empty())
        }
    }

    pub fn tick(&mut self, tx: &mut Tx) -> bool {
        rune_ui::Tickable::tick(&mut self.score, tx.clock(), tx)
            | rune_ui::Tickable::tick(&mut self.limit, tx.clock(), tx)
    }

    pub fn clear(&mut self, miner: bool) {
        if miner {
            self.domain = Choice::default();
            self.score.set(0.);
        } else {
            self.suite = Choice::default();
            self.tag = Choice::default();
            self.difficulty = Choice::default();
        }
    }

    pub fn includes(&self, task: &TaskInfo) -> bool {
        self.suite.accepts(&task.suite)
            && self.difficulty.accepts(&task.difficulty)
            && (self.tag.value.is_empty() || task.tags.contains(&self.tag.value))
    }

    pub fn includes_session(&self, session: &MineSession) -> bool {
        self.domain.accepts(&session.domain) && session.summary.score >= self.score.value()
    }

    pub fn limit(&self) -> usize {
        self.limit.value().round() as usize
    }

    pub fn engine(&self) -> Option<String> {
        (!self.engine.value.is_empty()).then(|| self.engine.value.clone())
    }

    pub fn cases(&self) -> (bool, bool) {
        (
            self.audit.value != "Noop",
            self.audit.value != "Oracle + mutants",
        )
    }

    pub fn draft(&self, id: &str) -> Result<MineDraftRequest, &'static str> {
        let output = self.output.text.trim();
        if output.is_empty() {
            return Err("Choose an output directory in Options");
        }
        let name = self
            .names
            .get(id)
            .map(|v| v.text.trim())
            .filter(|s| !s.is_empty());
        if name.is_some_and(|s| s.len() > 64) {
            return Err("Use at most 64 characters for the task slug");
        }
        if name.is_some_and(|s| slug(s) != s) {
            return Err("Use lowercase letters, numbers and single hyphens for the task slug");
        }
        Ok(MineDraftRequest {
            session_id: id.into(),
            output_dir: output.into(),
            name: name.map(str::to_owned),
        })
    }
}

fn scan(s: &mut App, tx: &mut Tx) {
    if s.is_demo() {
        let count = ranked(s).len();
        s.toast(Toast::new(format!("{count} matching demo sessions")), tx);
    } else if matches!(s.conn, Conn::Online { .. }) {
        s.tasks.scan_id += 1;
        s.tasks.scanning = true;
        s.send(Req::Scan(Scan {
            id: s.tasks.scan_id,
            min_score: s.tasks.options.score.value(),
            limit: s.tasks.options.limit(),
            query: s.tasks.mine_search.query().trim().to_owned(),
        }));
    } else {
        s.say_offline(tx);
    }
}

pub(super) fn toggle_open(s: &mut App, tx: &mut Tx) {
    s.tasks.options.open ^= true;
    if s.tasks.options.open {
        tx.focus_next_in("studio-settings", true);
    } else {
        tx.blur();
    }
}

/// Keep Rune's native picker for mouse, typeahead, Enter and Escape. Intercept
/// navigation before typeahead so `j` and `k` move the same highlight as arrows.
pub(in crate::views) fn picker_keys(
    layer: &mut Vec<El>,
    key: &'static str,
    items: Vec<PickerOption>,
    access: impl Fn(&mut App) -> &mut PickerState + 'static,
) {
    if let Some(list) = layer.pop() {
        layer.push(list.on_key_preview(move |s: &mut App, ev, tx| {
            let picker = access(s);
            match crate::app::press_of(ev) {
                Some(Press::Down | Press::Right) => picker.select_next(&items),
                Some(Press::Up | Press::Left) => picker.select_prev(&items),
                _ => return false,
            };
            tx.scroll_into_view(rune_ui::picker::option_key(key, picker.highlighted()));
            true
        }));
    }
}

pub(super) fn toggle(s: &App, p: Paint) -> El {
    let o = &s.tasks.options;
    let changed = o.filtered(s.tasks.miner)
        || if s.tasks.miner {
            o.limit() != 50
                || o.output.text != "benchmarks/mined"
                || o.names.values().any(|v| !v.text.is_empty())
        } else {
            !o.engine.value.is_empty() || !o.audit.value.is_empty()
        };
    Button::new(if changed && !o.open {
        "Options •"
    } else {
        "Options"
    })
    .key("studio-options")
    .size(ButtonSize::Small)
    .tone(ButtonTone::Ghost)
    .active(s.tasks.options.open)
    .on_press_tx(toggle_open)
    .build(p)
}

pub(super) fn controls(s: &App, p: Paint, layer: &mut Vec<El>) -> Option<El> {
    let o = &s.tasks.options;
    if !o.open {
        return None;
    }
    let mut pick = |key: &'static str,
                    label: &'static str,
                    choices: BTreeSet<&str>,
                    read: fn(&Options) -> &Choice,
                    write: fn(&mut Options) -> &mut Choice| {
        let mut items = vec![PickerOption::new("", label)];
        items.extend(
            choices
                .into_iter()
                .filter(|v| !v.is_empty())
                .map(|v| PickerOption::new(v, v)),
        );
        let c = read(o);
        let trigger = Picker::new(
            key,
            &items,
            Some(&c.value),
            &c.picker,
            move |s: &mut App| &mut write(&mut s.tasks.options).picker,
        )
        .label(label)
        .on_choose(move |s, id, _| id.clone_into(&mut write(&mut s.tasks.options).value))
        .build(p, layer);
        if c.picker.is_open() {
            picker_keys(layer, key, items, move |s| {
                &mut write(&mut s.tasks.options).picker
            });
        }
        trigger
    };
    let line = || row().w_full().flex_wrap().center_y().gap(8.).px(PAD);
    let mut panel = col()
        .key("studio-settings")
        .w_full()
        .gap(10.)
        .pb(12.)
        .on_key_preview(|s: &mut App, ev, tx| {
            if tx.text_focused() {
                if tx.focus_within("mine-score") || tx.focus_within("mine-limit") {
                    return false;
                }
                match ev.key {
                    rune::Key::Tab if ev.mods.shift => {
                        tx.focus_previous_in("studio-settings", true)
                    }
                    rune::Key::Tab if tx.focus_within("mine-output") => {
                        tx.focus_next_in("studio-settings", true)
                    }
                    rune::Key::Tab | rune::Key::Enter | rune::Key::Escape => toggle_open(s, tx),
                    _ => return false,
                }
                return true;
            }
            let press = crate::app::press_of(ev);
            match press {
                Some(Press::Left | Press::Right)
                    if matches!(tx.focused(), Some("mine-score" | "mine-limit")) =>
                {
                    let (n, step) = if tx.focused() == Some("mine-score") {
                        (&mut s.tasks.options.score, 0.01)
                    } else {
                        (&mut s.tasks.options.limit, 1.)
                    };
                    n.set(
                        n.value()
                            + if press == Some(Press::Left) {
                                -step
                            } else {
                                step
                            },
                    );
                }
                Some(Press::Down | Press::Tab | Press::Right) => {
                    tx.focus_next_in("studio-settings", true)
                }
                Some(Press::Up | Press::Left) => tx.focus_previous_in("studio-settings", true),
                Some(Press::Esc) => toggle_open(s, tx),
                _ => return false,
            }
            true
        });
    if s.tasks.miner {
        panel = panel.child(
            line()
                .child(ui::eyebrow(p, "min score"))
                .child(
                    o.score
                        .build(p, "mine-score", "Minimum score", |s: &mut App| {
                            &mut s.tasks.options.score
                        })
                        .w(78.),
                )
                .child(ui::eyebrow(p, "limit"))
                .child(
                    o.limit
                        .build(p, "mine-limit", "Session limit", |s: &mut App| {
                            &mut s.tasks.options.limit
                        })
                        .w(72.),
                )
                .child(pick(
                    "mine-domain",
                    "All domains",
                    s.data.sessions.iter().map(|m| m.domain.as_str()).collect(),
                    |o| &o.domain,
                    |o| &mut o.domain,
                ))
                .child(
                    Button::new(if s.tasks.scanning {
                        "Scanning…"
                    } else {
                        "Scan"
                    })
                    .key("mine-scan")
                    .size(ButtonSize::Small)
                    .disabled(s.offline() || s.tasks.scanning)
                    .on_press_tx(scan)
                    .build(p),
                ),
        );
        if let Some(m) = selected_session(s).filter(|m| m.drafted.is_none()) {
            panel = panel.child(destination(s, p, &m.summary.session_id));
        }
    } else {
        let tasks = &s.data.tasks;
        panel = panel
            .child(
                line()
                    .child(ui::eyebrow(p, "filter").w(48.))
                    .child(pick(
                        "tasks-suite",
                        "All suites",
                        tasks.iter().map(|t| t.suite.as_str()).collect(),
                        |o| &o.suite,
                        |o| &mut o.suite,
                    ))
                    .child(pick(
                        "tasks-tag",
                        "All tags",
                        tasks
                            .iter()
                            .flat_map(|t| t.tags.iter().map(String::as_str))
                            .collect(),
                        |o| &o.tag,
                        |o| &mut o.tag,
                    ))
                    .child(pick(
                        "tasks-difficulty",
                        "All difficulties",
                        tasks.iter().map(|t| t.difficulty.as_str()).collect(),
                        |o| &o.difficulty,
                        |o| &mut o.difficulty,
                    )),
            )
            .child(
                line()
                    .child(ui::eyebrow(p, "audit").w(48.))
                    .child(pick(
                        "audit-engine",
                        "Auto engine",
                        ["local-ns", "docker"].into(),
                        |o| &o.engine,
                        |o| &mut o.engine,
                    ))
                    .child(pick(
                        "audit-cases",
                        "Oracle + mutants + noop",
                        ["Oracle + mutants", "Noop"].into(),
                        |o| &o.audit,
                        |o| &mut o.audit,
                    ))
                    .child(
                        Button::new("Check")
                            .key("audit-check")
                            .size(ButtonSize::Small)
                            .disabled(
                                s.offline()
                                    || selected_task(s).is_none()
                                    || tasks.iter().any(|t| t.checking),
                            )
                            .on_press_tx(check_selected)
                            .build(p),
                    ),
            );
    }
    Some(panel)
}

fn destination(s: &App, p: Paint, session_id: &str) -> El {
    let id = session_id.to_owned();
    let o = &s.tasks.options;
    let empty = TextEdit::new("");
    row()
        .w_full()
        .px(PAD)
        .gap(8.)
        .child(
            TextField::new("mine-output", &o.output, |s: &mut App| {
                &mut s.tasks.options.output
            })
            .label("Output directory on tbd")
            .build(p)
            .grow(1.)
            .min_w(0.)
            .flex_basis(0.),
        )
        .child(
            TextField::new(
                "mine-slug",
                o.names.get(&id).unwrap_or(&empty),
                move |s: &mut App| {
                    s.tasks
                        .options
                        .names
                        .entry(id.clone())
                        .or_insert_with(|| TextEdit::new(""))
                },
            )
            .label("Task slug")
            .placeholder("Automatic")
            .build(p)
            .grow(1.)
            .min_w(0.)
            .flex_basis(0.),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_drives_options_picker_and_detail_buttons() {
        use rune::{Env, Key, KeyEvent, Runtime};
        let mut app = App::demo();
        app.view = View::Tasks;
        let mut rt = Runtime::new(
            app,
            crate::app::view,
            crate::app::WINDOW,
            Env::new(true, 2.),
        );
        rt.frame(0.);
        let start = |rt: &mut Runtime<App>, press| {
            rt.update(|s, tx| assert!(on_key(s, press, tx)));
            rt.frame(0.1);
        };
        let key = |rt: &mut Runtime<App>, key| {
            rt.key(KeyEvent {
                key,
                mods: Default::default(),
            });
            rt.frame(0.1);
            rt.frame(0.1);
        };
        let focused = |rt: &Runtime<App>| {
            rt.elements()
                .into_iter()
                .find(|e| e.focused)
                .and_then(|e| e.key)
        };
        start(&mut rt, Press::Char('i'));
        assert_eq!(focused(&rt).as_deref(), Some("tasks-suite-trigger"));
        key(&mut rt, Key::Enter);
        key(&mut rt, Key::Text("j".into()));
        key(&mut rt, Key::Enter);
        assert!(!rt.state.tasks.options.suite.value.is_empty());
        key(&mut rt, Key::Tab);
        assert_eq!(focused(&rt).as_deref(), Some("tasks-tag-trigger"));
        key(&mut rt, Key::Escape);
        assert!(!rt.state.tasks.options.open);
        start(&mut rt, Press::Right);
        assert_eq!(focused(&rt).as_deref(), Some("task-run"));
        key(&mut rt, Key::Text("j".into()));
        assert_eq!(focused(&rt).as_deref(), Some("task-check"));
        key(&mut rt, Key::Escape);
        assert!(focused(&rt).is_none());
        start(&mut rt, Press::Tab);
        start(&mut rt, Press::Char('i'));
        key(&mut rt, Key::Text("l".into()));
        assert_eq!(rt.state.tasks.options.score.value(), 0.01);
        key(&mut rt, Key::Tab);
        key(&mut rt, Key::Right);
        assert_eq!(rt.state.tasks.options.limit(), 51);
        for _ in 0..4 {
            key(&mut rt, Key::Tab);
        }
        key(&mut rt, Key::Text("j".into()));
        let id = &selected_session(&rt.state).unwrap().summary.session_id;
        assert_eq!(rt.state.tasks.options.names[id].text, "j");
        key(&mut rt, Key::Escape);
        assert!(!rt.state.tasks.options.open);
        start(&mut rt, Press::Right);
        key(&mut rt, Key::Enter);
        assert!(selected_session(&rt.state).unwrap().drafted.is_some());
    }

    #[test]
    fn audit_and_run_follow_the_intersection_of_facets() {
        let mut s = App::demo();
        s.view = View::Tasks;
        let task = s.data.tasks.iter().find(|t| !t.tags.is_empty()).unwrap();
        let id = task.id.clone();
        let o = &mut s.tasks.options;
        o.suite.value = task.suite.clone();
        o.difficulty.value = task.difficulty.clone();
        o.tag.value = task.tags[0].clone();
        s.tasks.task = Some(id.clone());
        assert_eq!(run_target(&s), Some(id.clone()));
        s.tasks.options.tag.value = "absent".into();
        assert!(run_target(&s).is_none());
        s.tasks.options.clear(false);
        s.conn = Conn::Online {
            version: "test".into(),
        };
        let (bridge, mut requests) = crate::client::Bridge::tap();
        s.bridge = Some(bridge);
        s.tasks.options.engine.value = "local-ns".into();
        s.tasks.options.audit.value = "Oracle + mutants".into();
        check_selected(&mut s, &mut Tx::default());
        assert!(matches!(requests.try_recv(), Ok(Req::CheckTasks {
            tasks, engine: Some(engine), oracle:true, noop:false
        }) if tasks == [id] && engine == "local-ns"));
    }

    #[test]
    fn scan_ranges_and_per_session_draft_names() {
        let mut o = Options::default();
        o.limit.set(500.);
        o.score.set(-1.);
        assert_eq!((o.limit(), o.score.value()), (200, 0.));
        o.limit.set(1.);
        o.score.set(1.2);
        assert_eq!((o.limit(), o.score.value()), (5, 1.));
        o.output = TextEdit::new("some suite");
        o.names.insert("a".into(), TextEdit::new("task-1"));
        o.names.insert("b".into(), TextEdit::new("../other"));
        let req = o.draft("a").unwrap();
        assert_eq!(req.output_dir, std::path::Path::new("some suite"));
        assert_eq!(req.name.as_deref(), Some("task-1"));
        assert!(o.draft("b").is_err());
        assert_eq!(o.draft("c").unwrap().name, None);
    }
}
