//! Obsidian Studio colours and widget styling for dark and light app modes,
//! following the Windows "Choose your app mode" setting.

use eframe::egui::{self, Color32, CornerRadius, Stroke, Theme, Visuals};

/// The colours of one app mode. Extension swatches are picked by rank, so colours stay with their extension.
pub struct Palette {
    pub bg: Color32,
    /// Top command bar, status bar, and pane chrome.
    pub chrome: Color32,
    /// Interactive buttons, dropdowns, and cards.
    pub surface: Color32,
    /// Text inputs (search / filter).
    pub input: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub header: Color32,
    pub rule: Color32,
    /// Borders between panes, buttons, and under table headers.
    pub separator: Color32,
    /// Table header rows.
    pub header_bg: Color32,
    pub accent: Color32,
    /// Share bar and capacity bar fill.
    pub bar: Color32,
    /// Share bar and capacity bar track.
    pub bar_track: Color32,
    pub accent_hover: Color32,
    pub on_accent: Color32,
    pub hover: Color32,
    pub selected: Color32,
    pub error: Color32,
    /// Telemetry badge (e.g. "MFT · 0.38s").
    pub badge_bg: Color32,
    pub badge_fg: Color32,
    /// Treemap canvas, folder container fill, and folder border.
    pub tm_bg: Color32,
    pub tm_folder: Color32,
    pub tm_folder_border: Color32,
    /// Extension colours for the first seven ranks; later ranks and unknown items share `neutral`.
    pub swatches: [Color32; 7],
    pub neutral: Color32,
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

const LIGHT: Palette = Palette {
    bg: hex(0xffffff),
    chrome: hex(0xf6f7f9),
    surface: hex(0xffffff),
    input: hex(0xf0f2f5),
    text: hex(0x161922),
    muted: hex(0x667085),
    header: hex(0x667085),
    rule: hex(0xeef1f5),
    separator: hex(0xe1e5ec),
    header_bg: hex(0xf6f7f9),
    accent: hex(0x3b6ff5),
    bar: hex(0x3b6ff5),
    bar_track: hex(0xe8ecf2),
    accent_hover: hex(0x2b5ce0),
    on_accent: hex(0xffffff),
    hover: hex(0xf3f5f9),
    selected: hex(0xe7f0ff),
    error: hex(0xdc2626),
    badge_bg: hex(0xe8f0fe),
    badge_fg: hex(0x2b5ce0),
    tm_bg: hex(0xeef1f5),
    tm_folder: hex(0xf8f9fb),
    tm_folder_border: hex(0xdde2ea),
    swatches: [hex(0x4c7ef3), hex(0x0ea5e9), hex(0x10b981), hex(0xf59e0b), hex(0x8b5cf6), hex(0xec4899), hex(0x94a3b8)],
    neutral: hex(0xcbd5e1),
};

const DARK: Palette = Palette {
    bg: hex(0x0f1115),
    chrome: hex(0x14171d),
    surface: hex(0x191d25),
    input: hex(0x0b0d11),
    text: hex(0xe6eaf2),
    muted: hex(0x848e9f),
    header: hex(0x848e9f),
    rule: hex(0x1b2029),
    separator: hex(0x252a35),
    header_bg: hex(0x14171d),
    accent: hex(0x5b8cff),
    bar: hex(0x5b8cff),
    bar_track: hex(0x1f2430),
    accent_hover: hex(0x739dff),
    on_accent: hex(0xffffff),
    hover: hex(0x1e232e),
    selected: hex(0x1b2b44),
    error: hex(0xf87171),
    badge_bg: hex(0x162938),
    badge_fg: hex(0x67d4ff),
    tm_bg: hex(0x0b0d11),
    tm_folder: hex(0x151922),
    tm_folder_border: hex(0x252a35),
    swatches: [hex(0x5b8cff), hex(0x38bdf8), hex(0x34d399), hex(0xf59e0b), hex(0xa78bfa), hex(0xf472b6), hex(0x64748b)],
    neutral: hex(0x334155),
};

pub fn palette(dark: bool) -> &'static Palette {
    if dark { &DARK } else { &LIGHT }
}

/// Colour of the extension at `rank` (its position in `Tree::exts`).
pub fn swatch(dark: bool, rank: u16) -> Color32 {
    let p = palette(dark);
    p.swatches.get(rank as usize).copied().unwrap_or(p.neutral)
}

/// Blends `a` toward `b` by `t` in `[0.0, 1.0]`.
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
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
    let r = CornerRadius::same(6);
    v.panel_fill = p.bg;
    v.window_fill = p.chrome;
    v.faint_bg_color = p.chrome;
    v.extreme_bg_color = p.input;
    v.selection.bg_fill = p.selected;
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.error_fg_color = p.error;
    v.window_stroke = Stroke::new(1.0, p.separator);
    v.window_corner_radius = CornerRadius::same(8);
    v.menu_corner_radius = r;
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = r;
        w.fg_stroke.color = p.text;
    }
    v.widgets.noninteractive.bg_fill = p.bg;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.separator);
    v.widgets.inactive.weak_bg_fill = p.surface;
    v.widgets.inactive.bg_fill = p.surface;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.separator);
    v.widgets.hovered.weak_bg_fill = p.hover;
    v.widgets.hovered.bg_fill = p.hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.separator);
    v.widgets.active.weak_bg_fill = p.selected;
    v.widgets.active.bg_fill = p.selected;
    v.widgets.active.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.open.weak_bg_fill = p.surface;
    v.widgets.open.bg_fill = p.surface;
    v.widgets.open.bg_stroke = Stroke::new(1.0, p.accent);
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
        assert_eq!(palette(false).bg, Color32::from_rgb(0xff, 0xff, 0xff));
        assert_eq!(palette(true).bg, Color32::from_rgb(0x0f, 0x11, 0x15));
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
    fn widgets_use_crisp_obsidian_rounding() {
        for dark in [false, true] {
            let v = visuals(dark);
            for w in [
                v.widgets.noninteractive,
                v.widgets.inactive,
                v.widgets.hovered,
                v.widgets.active,
                v.widgets.open,
            ] {
                assert_eq!(w.corner_radius, CornerRadius::same(6));
            }
            assert_eq!(v.window_corner_radius, CornerRadius::same(8));
            assert_eq!(v.menu_corner_radius, CornerRadius::same(6));
        }
    }

    /// Mechanical enforcement of the doc rule: "All colours live in src/theme.rs; UI files only read them."
    #[test]
    fn no_hardcoded_rgb_colors_outside_theme() {
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in std::fs::read_dir(src_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            if path.file_name().and_then(|n| n.to_str()) == Some("theme.rs") {
                continue;
            }
            let content = std::fs::read_to_string(&path).unwrap();
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            assert!(
                !prod.contains("Color32::from_rgb") && !prod.contains("Color32::from_hex"),
                "{} hardcodes an RGB color outside src/theme.rs",
                path.display()
            );
        }
    }
}
