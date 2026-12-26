//! The persisted subset of a window. Never serialize launches, drafts or daemon data.
use std::{fs, io, path::PathBuf};

use rune::Tx;
use rune_ui::{Density, DirectionTheme, WorkspaceState};
use serde::{Deserialize, Serialize};

use crate::{app, settings::Defaults, theme, views::trajectory};

#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    theme: String,
    pub dark: bool,
    density: usize,
    pub endpoint: String,
    pub defaults: Defaults,
    pub metric: usize,
    pub wrap: bool,
    pub wall_time: bool,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            theme: theme::DEFAULT.id().into(),
            dark: theme::DEFAULT_DARK,
            density: Density::Compact.index(),
            endpoint: app::DEFAULT_DAEMON.into(),
            defaults: Defaults::default(),
            metric: 0,
            wrap: true,
            wall_time: false,
        }
    }
}

impl Saved {
    pub fn direction(&self) -> DirectionTheme {
        DirectionTheme::from_id(&self.theme).unwrap_or(theme::DEFAULT)
    }
    pub fn density(&self) -> Density {
        Density::ALL
            .get(self.density)
            .copied()
            .unwrap_or(Density::Compact)
    }

    fn normalize(mut self) -> Self {
        self.endpoint = endpoint(&self.endpoint).unwrap_or_else(|| app::DEFAULT_DAEMON.into());
        self.metric = self.metric.min(4);
        let d = &mut self.defaults;
        d.k = d.k.clamp(1, 999);
        d.concurrency = d.concurrency.map(|v| v.clamp(1, 256));
        d.timeout = d.timeout.map(|v| v.clamp(10, 14400));
        d.poll_secs = d.poll_secs.clamp(1, 3600);
        d.preview_lines = d.preview_lines.clamp(40, 200);
        d.x_axis = d.x_axis.min(3);
        if !app::ENGINES.contains(&d.engine.as_str()) {
            d.engine = Defaults::default().engine;
        }
        if !app::HARNESSES.contains(&d.harness.as_str()) {
            d.harness = Defaults::default().harness;
        }
        if d.model.trim().is_empty() {
            d.model = Defaults::default().model;
        }
        self
    }
}

pub fn endpoint(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then(|| url.as_str().trim_end_matches('/').to_owned())
}

pub struct Store {
    pub current: Saved,
    path: Option<PathBuf>,
    due: Option<f64>,
}

impl Store {
    pub fn load(enabled: bool) -> Self {
        let path = enabled
            .then(|| {
                std::env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
                    .map(|p| p.join("tetrabench/ui.json"))
            })
            .flatten();
        let current = path
            .as_ref()
            .and_then(|p| fs::read(p).ok())
            .and_then(|data| serde_json::from_slice::<Saved>(&data).ok())
            .unwrap_or_default()
            .normalize();
        Self {
            current,
            path,
            due: None,
        }
    }

    pub fn set_endpoint(&mut self, value: String) {
        self.current.endpoint = value;
        self.due = Some(0.);
    }

    pub fn update(
        &mut self,
        ws: &WorkspaceState,
        defaults: &Defaults,
        traj: &trajectory::State,
        metric: usize,
        now: f64,
        tx: &mut Tx,
    ) {
        if self.path.is_none() {
            return;
        }
        let s = &mut self.current;
        if s.theme != ws.theme.id()
            || s.dark != ws.is_dark()
            || s.density != ws.density.index()
            || s.metric != metric
            || s.wrap != traj.wrap
            || s.wall_time != traj.wall_time
            || &s.defaults != defaults
        {
            ws.theme.id().clone_into(&mut s.theme);
            s.dark = ws.is_dark();
            s.density = ws.density.index();
            s.metric = metric;
            s.wrap = traj.wrap;
            s.wall_time = traj.wall_time;
            s.defaults.clone_from(defaults);
            self.due = Some(now + 0.35);
        }
        if let Some(due) = self.due {
            if now >= due {
                self.flush();
            } else {
                tx.wake_at(due);
            }
        }
    }

    fn flush(&mut self) {
        if self.due.take().is_none() {
            return;
        }
        let Some(path) = &self.path else {
            return;
        };
        let write = || -> io::Result<()> {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            let temp = path.with_extension(format!("{}.tmp", std::process::id()));
            fs::write(&temp, serde_json::to_vec_pretty(&self.current)?)?;
            fs::rename(temp, path)
        };
        if let Err(e) = write() {
            tracing::warn!("Cannot save UI preferences: {e}");
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_survive_quit_during_the_debounce_window() {
        let dir = std::env::temp_dir().join(format!("tb-app-prefs-{}", std::process::id()));
        let path = dir.join("ui.json");
        let mut store = Store::load(false);
        store.path = Some(path.clone());
        let mut app = app::App::demo();
        app.ws.set_theme(DirectionTheme::WarmPaper);
        app.ws.dark = Some(false);
        app.ws.density = Density::Roomy;
        app.settings.defaults.k = 64;
        app.settings.defaults.concurrency = None;
        app.settings.defaults.timeout = Some(3600);
        app.traj.wrap = false;
        app.traj.wall_time = true;
        store.update(
            &app.ws,
            &app.settings.defaults,
            &app.traj,
            3,
            0.,
            &mut Tx::default(),
        );
        drop(store);
        let restored = serde_json::from_slice::<Saved>(&fs::read(&path).unwrap())
            .unwrap()
            .normalize();
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
        assert_eq!(restored.direction(), app.ws.theme);
        assert_eq!(restored.density(), app.ws.density);
        assert_eq!(restored.defaults, app.settings.defaults);
        assert_eq!(restored.metric, 3);
        assert!(restored.wall_time && !restored.wrap && !restored.dark);
    }

    #[test]
    fn invalid_preferences_cannot_break_the_workspace() {
        let s = serde_json::from_str::<Saved>(
            r#"{"theme":"gone","density":99,"metric":20,
          "defaults":{"k":0,"poll_secs":0,"x_axis":10},"endpoint":"https://user:pw@example.test"}"#,
        )
        .unwrap()
        .normalize();
        assert_eq!(s.direction(), theme::DEFAULT);
        assert_eq!(s.density(), Density::Compact);
        assert_eq!(s.endpoint, app::DEFAULT_DAEMON);
        assert_eq!(s.defaults.k, 1);
        assert_eq!(s.defaults.poll_secs, 1);
        assert!(s.defaults.x_axis < 4 && s.metric < 5);
        assert!(endpoint("file:///tmp/data").is_none());
        assert!(endpoint("https://example.test/?token=secret").is_none());
    }
}
