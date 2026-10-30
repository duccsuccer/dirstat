//! Colours and widget look for the two app modes, following the Windows "Choose your app mode" setting.

use eframe::egui::{self, Color32, CornerRadius, Stroke, Theme, Visuals};

/// The colours of one app mode. Extension swatches are picked by rank, so colours stay with their extension.
pub struct Palette {
    pub bg: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub header: Color32,
    pub rule: Color32,
    /// Borders between panes, and under table headers.
    pub separator: Color32,
    /// Table header rows, a shade off the pane background.
    pub header_bg: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub on_accent: Color32,
    pub selected: Color32,
    pub error: Color32,
    /// Extension colours for the first seven ranks; later ranks and unknown items share `neutral`.
    pub swatches: [Color32; 7],
    pub neutral: Color32,
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

// Built from Alabaster Grey #d8e2dc, Powder Petal #ffe5d9, Pastel Pink #ffcad4, Cherry Blossom #f4acb7 and Dusty Mauve #9d8189.
const LIGHT: Palette = Palette {
    bg: hex(0xfff7f3),
    text: hex(0x4a3d42),
    muted: hex(0x9d8189),
    header: hex(0x9d8189),
    rule: hex(0xf8e8e1),
    separator: hex(0xd8e2dc),
    header_bg: hex(0xffe5d9),
    accent: hex(0xf4acb7),
    accent_hover: hex(0xee9dab),
    on_accent: hex(0x4a3d42),
    selected: hex(0xffcad4),
    error: hex(0xc0394f),
    swatches: [hex(0xf4acb7), hex(0x9d8189), hex(0xd8e2dc), hex(0xffcad4), hex(0xc9a9b1), hex(0xffd6c4), hex(0xa9bdb2)],
    neutral: hex(0xefe6e2),
};

const DARK: Palette = Palette {
    bg: hex(0x221b1e),
    text: hex(0xffe5d9),
    muted: hex(0x9d8189),
    header: hex(0x8a7178),
    rule: hex(0x2e2529),
    separator: hex(0x43383c),
    header_bg: hex(0x2a2226),
    accent: hex(0xf4acb7),
    accent_hover: hex(0xffcad4),
    on_accent: hex(0x3a2a2f),
    selected: hex(0x4b3a41),
    error: hex(0xff8a9a),
    swatches: [hex(0xf4acb7), hex(0x9d8189), hex(0xb4c4ba), hex(0xffcad4), hex(0xc9a9b1), hex(0xf5c9b6), hex(0x7e9488)],
    neutral: hex(0x3b3035),
};

pub fn palette(dark: bool) -> &'static Palette {
    if dark { &DARK } else { &LIGHT }
}

/// Colour of the extension at `rank` (its position in `Tree::exts`).
pub fn swatch(dark: bool, rank: u16) -> Color32 {
    let p = palette(dark);
    p.swatches.get(rank as usize).copied().unwrap_or(p.neutral)
}

/// Dark when the registry's `AppsUseLightTheme` is 0; light when it is 1 or missing (as Windows then shows light apps).
pub fn dark_from_registry(apps_use_light_theme: Option<u32>) -> bool {
    apps_use_light_theme == Some(0)
}

/// Reads the Windows app mode from the registry, as the shell menu does.
pub fn system_dark() -> bool {
    dark_from_registry(crate::actions::apps_use_light_theme())
}

/// Sets both looks, then shows the one the Windows app mode asks for. Call at startup and when the mode may have changed.
pub fn apply(ctx: &egui::Context) {
    ctx.set_visuals_of(Theme::Light, visuals(false));
    ctx.set_visuals_of(Theme::Dark, visuals(true));
    ctx.set_theme(if system_dark() { Theme::Dark } else { Theme::Light });
}

fn visuals(dark: bool) -> Visuals {
    let p = palette(dark);
    let mut v = if dark { Visuals::dark() } else { Visuals::light() };
    v.panel_fill = p.bg;
    v.window_fill = p.bg;
    v.faint_bg_color = p.bg;
    v.extreme_bg_color = p.rule;
    v.selection.bg_fill = p.accent;
    v.selection.stroke.color = p.on_accent;
    v.error_fg_color = p.error;
    v.window_stroke = Stroke::new(1.0, p.rule);
    v.window_corner_radius = CornerRadius::ZERO;
    v.menu_corner_radius = CornerRadius::ZERO;
    for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = CornerRadius::ZERO;
        w.bg_stroke = Stroke::NONE;
        w.fg_stroke.color = p.text;
    }
    v.widgets.inactive.weak_bg_fill = p.bg;
    v.widgets.hovered.weak_bg_fill = p.selected;
    v.widgets.active.weak_bg_fill = p.selected;
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_value_zero_is_dark_and_anything_else_is_light() {
        assert!(dark_from_registry(Some(0)));
        assert!(!dark_from_registry(Some(1)));
        assert!(!dark_from_registry(None));
    }

    #[test]
    fn palette_follows_the_theme() {
        assert_ne!(palette(true).bg, palette(false).bg);
        assert_eq!(palette(true).accent, palette(false).accent, "the accent pink is shared");
        assert_eq!(palette(false).bg, Color32::from_rgb(0xff, 0xf7, 0xf3));
        assert_eq!(palette(true).bg, Color32::from_rgb(0x22, 0x1b, 0x1e));
    }

    #[test]
    fn swatches_are_stable_distinct_and_neutral_past_the_palette() {
        for dark in [false, true] {
            let p = palette(dark);
            let chromatic: std::collections::HashSet<Color32> = p.swatches.iter().copied().collect();
            assert_eq!(chromatic.len(), 7);
            assert!(!chromatic.contains(&p.neutral));
            assert_eq!(swatch(dark, 0), p.swatches[0]);
            assert_eq!(swatch(dark, 7), p.neutral);
            assert_eq!(swatch(dark, u16::MAX), p.neutral);
        }
    }

    #[test]
    fn every_widget_and_window_is_square() {
        for dark in [false, true] {
            let v = visuals(dark);
            for w in [v.widgets.noninteractive, v.widgets.inactive, v.widgets.hovered, v.widgets.active, v.widgets.open] {
                assert_eq!(w.corner_radius, CornerRadius::ZERO);
            }
            assert_eq!(v.window_corner_radius, CornerRadius::ZERO);
            assert_eq!(v.menu_corner_radius, CornerRadius::ZERO);
        }
    }
}
