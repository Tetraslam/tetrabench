//! Bench defaults and the semantic inks shared by all workspaces.

use rune::Color;
use rune_ui::{DirectionTheme, Paint, WorkspaceState};

pub use rune_ui::fonts::FONTS;

pub const DEFAULT: DirectionTheme = DirectionTheme::HardwareSpecimen;
pub const DEFAULT_DARK: bool = true;

/// Bracket keys include experimental directions, unlike WorkspaceState::step_theme.
pub fn step(ws: &mut WorkspaceState, by: isize) {
    let all = &DirectionTheme::ALL;
    let at = all.iter().position(|&theme| theme == ws.theme).unwrap();
    let offset = by.rem_euclid(all.len() as isize) as usize;
    if offset != 0 {
        ws.set_theme(all[(at + offset) % all.len()]);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Verdict {
    pub pass: Color,
    pub fail: Color,
    pub warn: Color,
    pub live: Color,
}

pub fn work_surface(p: Paint) -> Color {
    if p.dark() {
        p.spec.bg_window
    } else {
        p.spec.bg_panel
    }
}

pub fn verdict(p: Paint) -> Verdict {
    // Status tokens target cards. Tables and traces also put them directly on the window.
    let ink = |color| {
        if rune_ui::color::wcag(color, work_surface(p)) >= 4.5 {
            color
        } else {
            rune_ui::color::mix_srgb(color, p.text(), 0.2)
        }
    };
    let live = p.data_ramp()[0];
    // An accent close to the failure ink cannot also communicate live status.
    let live = if rune_ui::color::delta_e(live, p.danger()) < 0.16 {
        p.spec.status.info.ink
    } else {
        live
    };
    Verdict {
        pass: ink(p.success()),
        fail: ink(p.danger()),
        warn: ink(p.warning()),
        live: ink(live),
    }
}

#[cfg(test)]
pub fn instrument(dark: bool, density: rune_ui::Density, scale: f32) -> Paint {
    Paint::themed(DEFAULT, dark, density, scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figure_and_status_inks_remain_legible_on_the_work_surface() {
        let mut failures = vec![];
        for theme in [
            DEFAULT,
            DirectionTheme::BraunFunctionalism,
            DirectionTheme::TufteDataInk,
            DirectionTheme::WarmPaper,
            DirectionTheme::EvangelionNerv,
        ] {
            for dark in [false, true] {
                let p = Paint::themed(theme, dark, rune_ui::Density::Compact, 1.);
                let v = verdict(p);
                for (name, color) in [
                    ("text", p.text()),
                    ("muted", p.muted()),
                    ("faint", p.faint()),
                    ("pass", v.pass),
                    ("fail", v.fail),
                    ("warn", v.warn),
                    ("live", v.live),
                ] {
                    let ratio = rune_ui::color::wcag(color, work_surface(p));
                    if ratio < 4.5 {
                        failures.push(format!("{theme:?} dark={dark} {name}: {ratio:.2}"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[test]
    fn bracket_keys_cover_the_full_catalogue_in_both_directions() {
        let all = DirectionTheme::ALL;
        let mut ws = WorkspaceState::new(all[0], DEFAULT_DARK);
        for &theme in all.iter().rev() {
            step(&mut ws, -1);
            assert_eq!(ws.theme, theme);
            assert_eq!(ws.shell, theme.recommended_shell());
            assert_eq!(ws.density, theme.recommended_density());
        }
        for theme in all {
            assert_eq!(ws.theme, theme);
            step(&mut ws, 1);
        }
        assert_eq!(ws.theme, all[0]);
        assert!(ws.is_dark());
    }
}
