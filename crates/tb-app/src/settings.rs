//! Preferences shared by the settings sheet, new runs and workspace views.

use rune::{El, TextEdit, Tx, col, row};
use rune_ui::{
    Button, ButtonSize, Density, DirectionTheme, ModalPanel, ModalWidth, Paint, ScrubNumber,
    Segmented, SettingsRow, SettingsSection, TextField, Tickable,
};
use serde::{Deserialize, Serialize};

use crate::app::{App, ENGINES, HARNESSES};
use crate::picker::MODELS;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Defaults {
    pub engine: String,
    pub harness: String,
    pub model: String,
    pub k: u32,
    pub concurrency: Option<u32>,
    pub timeout: Option<u64>,
    pub notify: bool,
    pub poll_secs: u32,
    pub preview_lines: usize,
    pub follow: bool,
    pub x_axis: usize,
    pub log: bool,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            engine: ENGINES[0].into(),
            harness: HARNESSES[0].into(),
            model: MODELS[0].into(),
            k: 1,
            concurrency: Some(4),
            timeout: None,
            notify: false,
            poll_secs: 10,
            preview_lines: 40,
            follow: true,
            x_axis: 0,
            log: true,
        }
    }
}

pub struct State {
    pub defaults: Defaults,
    endpoint: TextEdit,
    model: TextEdit,
    experimental: bool,
    directions_open: bool,
    attempts: ScrubNumber,
    concurrency: ScrubNumber,
    timeout: ScrubNumber,
    poll: ScrubNumber,
    lines: ScrubNumber,
}

impl Default for State {
    fn default() -> Self {
        Self::new(Defaults::default(), String::new())
    }
}

impl State {
    pub fn prepare(&mut self) {
        self.lines.set(self.defaults.preview_lines as f64);
        self.model = TextEdit::new(&self.defaults.model);
        self.directions_open = false;
    }

    pub fn new(defaults: Defaults, endpoint: String) -> Self {
        let number = |value, min, max| {
            ScrubNumber::new(value, min, max, 1.)
                .expect("finite integer range")
                .decimals(0)
        };
        Self {
            endpoint: TextEdit::new(&endpoint),
            model: TextEdit::new(&defaults.model),
            experimental: false,
            directions_open: false,
            attempts: number(defaults.k.into(), 1., 999.),
            concurrency: number(defaults.concurrency.unwrap_or_default().into(), 0., 256.),
            timeout: number(defaults.timeout.unwrap_or(600) as f64, 10., 14400.).unit(" s"),
            poll: number(defaults.poll_secs.into(), 1., 3600.).unit(" s"),
            lines: number(defaults.preview_lines as f64, 40., 200.).unit(" lines"),
            defaults,
        }
    }

    pub fn tick(&mut self, tx: &mut Tx) -> bool {
        let model = self.model.text.trim();
        let model = if model.is_empty() { MODELS[0] } else { model };
        if model != self.defaults.model {
            model.clone_into(&mut self.defaults.model);
        }
        let now = tx.clock();
        Tickable::tick(&mut self.attempts, now, tx)
            | Tickable::tick(&mut self.concurrency, now, tx)
            | Tickable::tick(&mut self.timeout, now, tx)
            | Tickable::tick(&mut self.poll, now, tx)
            | Tickable::tick(&mut self.lines, now, tx)
    }
}

fn choice(
    p: Paint,
    key: &str,
    title: &str,
    options: &[&str],
    selected: usize,
    pick: fn(&mut App, usize),
) -> El {
    SettingsRow::new(format!("{key}-row"), title)
        .control(
            Segmented::new(key, options, Some(selected))
                .label(title)
                .compact(true)
                .on_pick(move |s: &mut App, i, _| pick(s, i))
                .build(p),
        )
        .build(p)
}

fn appearance(s: &App, p: Paint) -> El {
    let theme = s.ws.theme;
    let experimental = s.settings.experimental || DirectionTheme::EXPERIMENTAL.contains(&theme);
    let mut section = SettingsSection::new("settings-appearance", "Appearance").row(
        SettingsRow::new("settings-direction-row", "Theme")
            .description("[ ] switch themes outside Trajectory and Diff")
            .control(
                Button::new(theme.label())
                    .key("settings-direction")
                    .size(ButtonSize::Small)
                    .active(s.settings.directions_open)
                    .on_press_tx(|s: &mut App, tx| {
                        s.settings.directions_open = !s.settings.directions_open;
                        if s.settings.directions_open {
                            tx.focus_when_shown(
                                format!("settings-direction-{}", s.ws.theme.index()),
                                true,
                            );
                        }
                    })
                    .build(p),
            )
            .build(p),
    );
    if s.settings.directions_open {
        let themes = if experimental {
            DirectionTheme::all()
        } else {
            DirectionTheme::VANGUARD
        };
        section = section.row(
            row()
                .key("settings-directions")
                .focus_group()
                .w_full()
                .flex_wrap()
                .gap(6.)
                .px(10.)
                .py(10.)
                .children(themes.iter().map(|&t| {
                    Button::new(t.label())
                        .key(format!("settings-direction-{}", t.index()))
                        .size(ButtonSize::Small)
                        .active(theme == t)
                        .on_press_tx(move |s: &mut App, tx| {
                            s.ws.set_theme(t);
                            s.settings.directions_open = false;
                            tx.focus_when_shown("settings-direction", true);
                        })
                        .build(p)
                })),
        );
    }
    section
        .row(
            SettingsRow::new("settings-experimental", "Experimental themes")
                .switch(experimental, |s: &mut App, on| {
                    s.settings.experimental = on;
                    if !on && DirectionTheme::EXPERIMENTAL.contains(&s.ws.theme) {
                        s.ws.set_theme(crate::theme::DEFAULT);
                    }
                })
                .build(p),
        )
        .row(
            SettingsRow::new("settings-dark", "Dark mode")
                .switch_tx(s.ws.is_dark(), |s: &mut App, _, tx| s.ws.toggle_dark(tx))
                .build(p),
        )
        .row(choice(
            p,
            "settings-density",
            "Density",
            &Density::ALL.map(Density::label),
            s.ws.density.index(),
            |s, i| s.ws.density = Density::ALL[i],
        ))
        .build(p)
}

fn runs(s: &App, p: Paint) -> El {
    let state = &s.settings;
    let d = &state.defaults;
    SettingsSection::new("settings-runs", "Run defaults")
        .row(choice(
            p,
            "settings-engine",
            "Engine",
            &ENGINES,
            ENGINES
                .iter()
                .position(|&e| e == d.engine)
                .unwrap_or_default(),
            |s, i| s.settings.defaults.engine = ENGINES[i].into(),
        ))
        .row(choice(
            p,
            "settings-harness",
            "Harness",
            &HARNESSES,
            HARNESSES
                .iter()
                .position(|&h| h == d.harness)
                .unwrap_or_default(),
            |s, i| s.settings.defaults.harness = HARNESSES[i].into(),
        ))
        .row(
            SettingsRow::new("settings-model-row", "Model")
                .control(
                    TextField::new("settings-model", &state.model, |s: &mut App| {
                        &mut s.settings.model
                    })
                    .placeholder(&state.defaults.model)
                    .build(p)
                    .w(280.),
                )
                .build(p),
        )
        .row(
            SettingsRow::new("settings-attempts-row", "Attempts per task")
                .control(
                    state
                        .attempts
                        .on_change(
                            p,
                            "settings-attempts",
                            "Attempts per task",
                            |s: &mut App| &mut s.settings.attempts,
                            |s, n| s.settings.defaults.k = n.round() as u32,
                        )
                        .w(100.),
                )
                .build(p),
        )
        .row(
            SettingsRow::new("settings-concurrency-row", "Concurrency")
                .description("0 uses the daemon default")
                .control(
                    state
                        .concurrency
                        .on_change(
                            p,
                            "settings-concurrency",
                            "Concurrency",
                            |s: &mut App| &mut s.settings.concurrency,
                            |s, n| {
                                s.settings.defaults.concurrency =
                                    Some(n.round() as u32).filter(|&n| n > 0)
                            },
                        )
                        .w(100.),
                )
                .build(p),
        )
        .row(
            SettingsRow::new("settings-timeout-override", "Override task timeout")
                .switch(d.timeout.is_some(), |s: &mut App, on| {
                    s.settings.defaults.timeout =
                        on.then(|| s.settings.timeout.value().round() as u64);
                })
                .build(p),
        )
        .rows(d.timeout.map(|_| {
            SettingsRow::new("settings-timeout-row", "Timeout")
                .control(
                    state
                        .timeout
                        .on_change(
                            p,
                            "settings-timeout",
                            "Timeout in seconds",
                            |s: &mut App| &mut s.settings.timeout,
                            |s, n| s.settings.defaults.timeout = Some(n.round() as u64),
                        )
                        .w(100.),
                )
                .build(p)
        }))
        .row(
            SettingsRow::new("settings-notify", "Notify when a run finishes")
                .switch(d.notify, |s: &mut App, on| s.settings.defaults.notify = on)
                .build(p),
        )
        .build(p)
}

fn reconnect(s: &mut App, tx: &mut Tx) {
    s.reconnect(s.settings.endpoint.text.trim().to_owned(), tx);
}

fn connection(s: &App, p: Paint) -> El {
    let state = &s.settings;
    let daemon = SettingsSection::new("settings-daemon", "Daemon");
    if s.fixture {
        return daemon
            .row(
                SettingsRow::new("settings-demo", "Demo data")
                    .description("Start without --demo to connect to tbd.")
                    .build(p),
            )
            .build(p);
    }
    daemon
        .row(
            SettingsRow::new("settings-endpoint-row", "Endpoint")
                .control(
                    TextField::new("settings-endpoint", &state.endpoint, |s: &mut App| {
                        &mut s.settings.endpoint
                    })
                    .placeholder("http://127.0.0.1:4740")
                    .on_submit(reconnect)
                    .build(p)
                    .w(190.),
                )
                .control(
                    Button::new("Reconnect")
                        .key("settings-reconnect")
                        .on_press_tx(reconnect)
                        .build(p),
                )
                .build(p),
        )
        .row(
            SettingsRow::new("settings-poll-row", "Poll interval")
                .control(
                    state
                        .poll
                        .on_change(
                            p,
                            "settings-poll",
                            "Poll interval in seconds",
                            |s: &mut App| &mut s.settings.poll,
                            |s, n| s.settings.defaults.poll_secs = n.round() as u32,
                        )
                        .w(100.),
                )
                .build(p),
        )
        .build(p)
}

pub fn panel(s: &App, p: Paint) -> El {
    let trajectory = SettingsSection::new("settings-trajectory", "Trajectory")
        .row(
            SettingsRow::new("settings-lines-row", "Tool output fold threshold")
                .control(
                    s.settings
                        .lines
                        .on_change(
                            p,
                            "settings-lines",
                            "Tool output fold threshold, 40 to 200 lines",
                            |s: &mut App| &mut s.settings.lines,
                            |s, n| {
                                s.traj.preview_lines = n.round() as usize;
                                s.settings.defaults.preview_lines = s.traj.preview_lines;
                            },
                        )
                        .w(100.),
                )
                .build(p),
        )
        .row(
            SettingsRow::new("settings-follow", "Follow steps in new live trials")
                .switch(s.settings.defaults.follow, |s: &mut App, on| {
                    s.settings.defaults.follow = on
                })
                .build(p),
        )
        .build(p);
    let pareto = SettingsSection::new("settings-pareto", "Pareto")
        .row(choice(
            p,
            "settings-axis",
            "X axis",
            &["Cost/task", "Total cost", "Median wall", "Tokens/task"],
            s.pareto.x_axis,
            |s, i| {
                s.pareto.x_axis = i;
                s.settings.defaults.x_axis = i;
            },
        ))
        .row(choice(
            p,
            "settings-scale",
            "Scale",
            &["Linear", "Log"],
            usize::from(s.pareto.log),
            |s, i| {
                s.pareto.log = i == 1;
                s.settings.defaults.log = s.pareto.log;
            },
        ))
        .build(p);
    let title = if s.fixture {
        "Settings · demo changes last for this session"
    } else {
        "Settings · changes save automatically"
    };
    let panel = ModalPanel::new("settings-dialog", title, ModalWidth::Wide)
        .close_button_tx(App::close_dialog);
    let section = |mut section: El| {
        if let Some(header) = section
            .children
            .iter_mut()
            .find(|el| el.key_ref() == Some("header"))
            && let Some(label) = header.children.first_mut()
        {
            *label = std::mem::replace(label, row()).font(crate::ui::sans(p, 11.5, 600.));
        }
        section
    };
    let wide = s.win.get().0 >= 960.;
    let pane = |key: &str| {
        let pane = col().key(key.to_owned()).gap(12.);
        if wide {
            pane.flex_basis(0.).grow(1.).min_w(0.)
        } else {
            pane.w_full()
        }
    };
    let body = if wide { row().items_start() } else { col() };
    panel
        .body(
            body.w_full()
                .gap(16.)
                .child(
                    pane("display-settings")
                        .child(section(appearance(s, p)))
                        .child(section(trajectory))
                        .child(section(pareto)),
                )
                .child(
                    pane("run-settings")
                        .child(section(runs(s, p)))
                        .child(section(connection(s, p))),
                ),
        )
        .build(p)
        .max_w(if wide { 1080. } else { ModalWidth::Wide.px() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{self, Dialog};
    use rune::{Env, Runtime};

    #[test]
    fn direction_picker_requires_opt_in_for_experimental_themes() {
        let mut app = App::demo();
        app.ws.set_theme(DirectionTheme::HardwareSpecimen);
        assert!(app.open_dialog(Dialog::Settings));
        let mut rt = Runtime::new(app, app::view, app::WINDOW, Env::new(true, 1.));
        rt.frame(0.);
        rt.settle_all();
        rt.frame(0.1);
        rt.click("settings-direction");
        rt.frame(0.2);
        assert!(rt.presented("settings-direction-23").is_some());
        assert!(rt.presented("settings-direction-24").is_none());
        rt.click("settings-direction-1");
        rt.frame(0.3);
        assert_eq!(rt.state.ws.theme, DirectionTheme::WarmPaper);
        rt.settle_all();
        rt.frame(0.4);
        let switch = rt
            .elements()
            .into_iter()
            .find(|e| {
                !e.exiting
                    && e.path.contains("/settings-experimental/")
                    && e.path.ends_with("/switch")
            })
            .unwrap();
        rt.click(&switch.path);
        rt.frame(0.5);
        rt.click("settings-direction");
        rt.frame(0.6);
        assert!(rt.presented("settings-direction-26").is_some());
    }
}
