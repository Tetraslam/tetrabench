//! The Precision Bench Instrument: anodized basalt in the dark, limestone aluminium in
//! daylight, one instrument-teal live accent, and honest pass/fail/warn inks. Built as a
//! `ThemeDraft` of our own; any `rune-ui` direction can stand in while experimenting.

use std::sync::OnceLock;

use rune::{Color, Cx};
use rune_kit::Kit;
use rune_ui::color::{Role, StatusPalette, mix_srgb, srgb};
use rune_ui::theme::{
    BadgeStyle, Density, DirectionTheme, Divider, Idiom, LabelInk, LabelStyle, Marker,
    MotionProfile, Paint, Radii, Selection, ShellLayout, SurfaceStyle, TabStyle, ThemeDraft,
    ThemeSpec, TypeVoice, build_kit,
};
use rune_ui::{ShellStyle, fonts};

/// Corners are machined, not moulded: barely eased.
const RADII: Radii = Radii {
    xs: 1.0,
    sm: 2.0,
    md: 3.0,
    lg: 4.0,
    xl: 6.0,
};

/// The palette, straight from BRIEF.md. `[dark, light]`.
pub mod hex {
    pub const WINDOW: [u32; 2] = [0x101315, 0xECEFEB];
    pub const SIDEBAR: [u32; 2] = [0x14181B, 0xE4E8E3];
    pub const PANEL: [u32; 2] = [0x171C20, 0xF4F6F3];
    pub const CARD: [u32; 2] = [0x1C2227, 0xFAFBF9];
    pub const CONTROL: [u32; 2] = [0x22292F, 0xFFFFFF];
    pub const INK: [u32; 2] = [0xE6ECEF, 0x161D1F];
    pub const MUTED: [u32; 2] = [0x8C9AA3, 0x526066];
    pub const FAINT: [u32; 2] = [0x5C6A73, 0x7D8B91];
    pub const HAIRLINE: [u32; 2] = [0x273138, 0xCFD6D1];
    pub const HAIRLINE_STRONG: [u32; 2] = [0x3A4750, 0xAEB9B3];
    pub const ACCENT: [u32; 2] = [0x2DD4BF, 0x0F766E];
    pub const PASS: [u32; 2] = [0x34D399, 0x15803D];
    pub const FAIL: [u32; 2] = [0xF87171, 0xB91C1C];
    pub const WARN: [u32; 2] = [0xFBBF24, 0xB45309];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BenchTheme {
    /// Our own instrument.
    #[default]
    Instrument,
    /// A stock `rune-ui` direction, for comparison.
    Direction(DirectionTheme),
}

impl BenchTheme {
    pub fn label(self) -> &'static str {
        match self {
            Self::Instrument => "Bench Instrument",
            Self::Direction(d) => d.label(),
        }
    }

    pub fn shell(self) -> ShellStyle {
        match self {
            Self::Instrument => ShellStyle::FlushHairline,
            Self::Direction(d) => d.recommended_shell(),
        }
    }

    /// `[` and `]`: the instrument sits before the first direction and after the last.
    pub fn step(self, by: isize) -> Self {
        let all = DirectionTheme::ALL;
        let n = all.len() as isize + 1;
        let at = match self {
            Self::Instrument => 0,
            Self::Direction(d) => all
                .iter()
                .position(|&t| t == d)
                .map_or(0, |i| i as isize + 1),
        };
        match (at + by).rem_euclid(n) {
            0 => Self::Instrument,
            i => Self::Direction(all[i as usize - 1]),
        }
    }
}

fn status(dark: bool) -> StatusPalette {
    let i = usize::from(!dark);
    let role = |rgb: [u32; 2]| Role::new(srgb(rgb[i]), srgb(rgb[i]));
    StatusPalette {
        success: role(hex::PASS),
        warning: role(hex::WARN),
        danger: role(hex::FAIL),
        info: role(hex::ACCENT),
    }
}

fn draft(dark: bool) -> ThemeDraft {
    let i = usize::from(!dark);
    ThemeDraft::new(dark)
        .surfaces(
            hex::WINDOW[i],
            hex::SIDEBAR[i],
            hex::PANEL[i],
            hex::CARD[i],
            hex::CONTROL[i],
        )
        .inks(hex::INK[i], hex::ACCENT[i])
        .quiet_inks(hex::MUTED[i], hex::FAINT[i])
        .borders(hex::HAIRLINE_STRONG[i], hex::HAIRLINE[i])
        .status(status(dark))
        .shadow(if dark { 0x000000 } else { 0x1C2422 })
        .build_of(SurfaceStyle::TechnicalHairline, 1.0, RADII, false)
        .lift(0.35)
        .tight()
        .voice(
            TypeVoice::new()
                .display(rune::tok::Family::Sans, 600.0, -0.3)
                .body(rune::tok::Family::Sans, 400.0, 550.0)
                .mono(rune::tok::Family::Mono)
                .label(rune::tok::Family::Sans, 550.0, 0.5)
                .label_upper()
                .label_scale(0.92),
        )
        .idiom(
            Idiom::new()
                .selection(Selection::Bar)
                .tab(TabStyle::Underline)
                .label(LabelStyle::Rule, LabelInk::Muted)
                .badge(BadgeStyle::Plain)
                .divider(Divider::Hair)
                .marker(Marker::Dot),
        )
        .sidebar_fade(0.0)
        .feel(
            MotionProfile::Snappy,
            ShellStyle::FlushHairline,
            Density::Compact,
        )
}

fn spec(dark: bool) -> &'static ThemeSpec {
    static SPECS: [OnceLock<ThemeSpec>; 2] = [const { OnceLock::new() }; 2];
    SPECS[usize::from(dark)].get_or_init(|| {
        let mut s = draft(dark).build();
        // The primary action is lit, not filled in: teal ink on a control barely washed with it.
        s.primary_fill = mix_srgb(s.bg_control, s.accent, if dark { 0.14 } else { 0.08 });
        s.primary_ink = s.accent;
        s
    })
}

fn kit(dark: bool, density: Density) -> &'static Kit {
    static KITS: [[OnceLock<Box<Kit>>; 3]; 2] = [const { [const { OnceLock::new() }; 3] }; 2];
    KITS[usize::from(dark)][density.index()]
        .get_or_init(|| Box::new(build_kit(spec(dark), density)))
        .as_ref()
}

/// The instrument's paint without a window, for tests and measurement.
pub fn instrument(dark: bool, density: Density, scale: f32) -> Paint {
    let spec = spec(dark);
    let mut m = density.metrics();
    m.radii = spec.radii;
    Paint {
        theme: DirectionTheme::HardwareSpecimen,
        spec,
        k: kit(dark, density),
        m,
        density,
        hair: 1.0 / scale.max(1.0),
        layout: ShellLayout::default(),
        reduced_motion: false,
    }
}

pub fn paint_for<S>(cx: &Cx<S>, theme: BenchTheme, dark: bool, density: Density) -> Paint {
    match theme {
        BenchTheme::Direction(d) => Paint::from_cx_themed(cx, d, Some(dark), density),
        BenchTheme::Instrument => {
            let mut p = instrument(dark, density, cx.env().scale);
            p.layout = ShellLayout::measure(cx);
            p.reduced_motion = cx.is_reduced_motion();
            p
        }
    }
}

/// What a verdict is drawn in. In our own theme these are the brief's exact inks; in a borrowed
/// direction, that direction's status inks.
#[derive(Clone, Copy, Debug)]
pub struct Verdict {
    pub pass: Color,
    pub fail: Color,
    pub warn: Color,
    pub live: Color,
}

pub fn verdict(p: Paint) -> Verdict {
    Verdict {
        pass: p.success(),
        fail: p.danger(),
        warn: p.warning(),
        live: p.accent(),
    }
}

pub const FONTS: &[&[u8]] = fonts::CORE;

#[cfg(test)]
mod tests {
    use super::*;
    use rune_ui::color::wcag;

    #[test]
    fn the_palette_is_the_briefs() {
        for (dark, i) in [(true, 0), (false, 1)] {
            let s = spec(dark);
            assert_eq!(s.bg_window, srgb(hex::WINDOW[i]));
            assert_eq!(s.bg_sidebar, srgb(hex::SIDEBAR[i]));
            assert_eq!(s.bg_panel, srgb(hex::PANEL[i]));
            assert_eq!(s.bg_card, srgb(hex::CARD[i]));
            assert_eq!(s.bg_control, srgb(hex::CONTROL[i]));
            assert_eq!(s.accent, srgb(hex::ACCENT[i]));
            assert_eq!(s.idiom.selection, Selection::Bar);
            assert_eq!(s.idiom.tab, TabStyle::Underline);
            assert_eq!(s.idiom.label, LabelStyle::Rule);
            assert_eq!(s.idiom.badge, BadgeStyle::Plain);
            assert_eq!(s.idiom.divider, Divider::Hair);
            assert_eq!(s.surface_style, SurfaceStyle::TechnicalHairline);
            assert_eq!(s.motion, MotionProfile::Snappy);
        }
    }

    #[test]
    fn copy_and_verdicts_clear_their_contrast_floors() {
        for dark in [true, false] {
            let p = instrument(dark, Density::Compact, 2.0);
            let v = verdict(p);
            for ground in [p.spec.bg_window, p.spec.bg_panel, p.spec.bg_card] {
                assert!(wcag(p.text(), ground) >= 7.0, "ink dark={dark}");
                assert!(wcag(p.muted(), ground) >= 4.5, "muted dark={dark}");
                assert!(wcag(p.faint(), ground) >= 3.0, "faint dark={dark}");
                for ink in [v.pass, v.fail, v.warn, v.live] {
                    assert!(wcag(ink, ground) >= 4.0, "verdict dark={dark}");
                }
            }
            let primary = wcag(p.spec.primary_ink, p.spec.primary_fill);
            assert!(primary >= 4.5, "primary action dark={dark}: {primary}");
        }
    }

    #[test]
    fn stepping_wraps_through_the_instrument() {
        let all = DirectionTheme::ALL;
        assert_eq!(
            BenchTheme::Instrument.step(1),
            BenchTheme::Direction(all[0])
        );
        assert_eq!(
            BenchTheme::Instrument.step(-1),
            BenchTheme::Direction(all[all.len() - 1])
        );
        assert_eq!(
            BenchTheme::Direction(all[0]).step(-1),
            BenchTheme::Instrument
        );
    }
}
