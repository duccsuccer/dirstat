//! File-type pane (top-right): one row per extension, with click-to-isolate in the treemap.

use crate::app::AppState;
use crate::model::{ExtKey, UNACCOUNTED};
use crate::theme::{palette, swatch};
use crate::ui_tree::{
    cells, columns_that_fit, format_count, format_size, header, mono_text, placeholder, row_background, row_height, text,
};
use eframe::egui::{self, Align2, CornerRadius, Rect, Sense, Vec2};
use windows::core::HSTRING;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_TYPENAME, SHGFI_USEFILEATTRIBUTES};

pub const WIDTH: f32 = 400.0;
pub const MIN_WIDTH: f32 = 240.0;

const COLUMNS: [(&str, f32); 6] = [
    ("", 22.0),
    ("EXT", 66.0),
    ("TYPE", 0.0),
    ("ALLOCATED", 88.0),
    ("%", 54.0),
    ("FILES", 74.0),
];
const FLEX: usize = 2;
const FLEX_MIN: f32 = 84.0;

pub fn show(ui: &mut egui::Ui, state: &mut AppState) {
    let Some(loaded) = state.loaded.as_mut() else {
        placeholder(ui, state);
        return;
    };
    let tree = &loaded.tree;
    let type_names = &mut state.type_names;
    let row_h = row_height(ui);
    let widths = COLUMNS.map(|(_, w)| w);
    let shown = columns_that_fit(ui.available_width(), &widths, FLEX, FLEX_MIN);
    let total = tree.dir(tree.root()).size;
    let dark = ui.visuals().dark_mode;
    let pal = palette(dark);
    let mut toggled: Option<u16> = None;

    header(ui, row_h, &COLUMNS[..shown], FLEX);
    egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, row_h, tree.exts().len(), |ui, range| {
        for rank in range {
            let ext = &tree.exts()[rank];
            let rank_u16 = rank as u16;
            let active = loaded.highlighted_ext == Some(rank_u16);
            let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::click());
            let cells = cells(rect, &widths[..shown], FLEX);
            let painter = ui.painter();

            row_background(ui, rect, active, response.hovered());
            let swatch_rect = Rect::from_center_size(cells[0].center(), Vec2::splat(9.0));
            painter
                .with_clip_rect(cells[0])
                .rect_filled(swatch_rect, CornerRadius::same(2), swatch(dark, rank_u16));
            let (name, kind) = ext_columns(&ext.key);
            let kind = match kind {
                Some(label) => label,
                None => match &ext.key {
                    ExtKey::Extension(e) => type_names.entry(e.clone()).or_insert_with(|| shell_type_name(e)).clone(),
                    _ => String::new(),
                },
            };
            mono_text(painter, cells[1], &name, Align2::LEFT_CENTER, pal.text);
            text(painter, cells[2], &kind, Align2::LEFT_CENTER, pal.muted);
            let numbers = [
                (format_size(ext.size), pal.text),
                (format!("{:.1}%", share_of(ext.size, total)), pal.muted),
                (format_count(ext.count), pal.muted),
            ];
            for (cell, (s, color)) in cells[FLEX + 1..].iter().zip(&numbers) {
                mono_text(painter, *cell, s, Align2::RIGHT_CENTER, *color);
            }
            if response.clicked() {
                toggled = Some(rank_u16);
            }
        }
    });

    if let Some(rank) = toggled {
        loaded.highlighted_ext = if loaded.highlighted_ext == Some(rank) { None } else { Some(rank) };
    }
}

/// `part` as a percentage of `whole`; 0 when `whole` is 0.
fn share_of(part: u64, whole: u64) -> f32 {
    if whole == 0 { 0.0 } else { (part as f32 / whole as f32) * 100.0 }
}

/// Extension and file-type column texts for one `Tree::exts` entry. A `None` type means: ask the shell.
pub(crate) fn ext_columns(key: &ExtKey) -> (String, Option<String>) {
    match key {
        ExtKey::None => (String::new(), Some("(no extension)".into())),
        ExtKey::Other => (String::new(), Some("(other)".into())),
        ExtKey::Unaccounted => (String::new(), Some(UNACCOUNTED.into())),
        ExtKey::Extension(ext) => (format!(".{ext}"), None),
    }
}

fn shell_type_name(ext: &str) -> String {
    let mut info = SHFILEINFOW::default();
    let found = unsafe {
        SHGetFileInfoW(
            &HSTRING::from(format!(".{ext}")),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if found == 0 {
        return String::new();
    }
    let len = info.szTypeName.iter().position(|&c| c == 0).unwrap_or(info.szTypeName.len());
    String::from_utf16_lossy(&info.szTypeName[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_columns_name_real_extensions_and_label_the_rest() {
        assert_eq!(ext_columns(&ExtKey::Extension("dll".into())), (".dll".to_string(), None));
        assert_eq!(ext_columns(&ExtKey::Extension("(other)".into())), (".(other)".to_string(), None));
        assert_eq!(ext_columns(&ExtKey::None), (String::new(), Some("(no extension)".into())));
        assert_eq!(ext_columns(&ExtKey::Other), (String::new(), Some("(other)".into())));
        assert_eq!(ext_columns(&ExtKey::Unaccounted), (String::new(), Some(UNACCOUNTED.into())));
    }

    #[test]
    fn default_width_fits_every_column() {
        let fixed: f32 = COLUMNS.iter().map(|&(_, w)| w).sum();
        assert!(fixed + FLEX_MIN <= WIDTH);
    }

    #[test]
    fn narrowest_pane_keeps_extension_and_type() {
        let widths = COLUMNS.map(|(_, w)| w);
        assert_eq!(columns_that_fit(WIDTH, &widths, FLEX, FLEX_MIN), 6);
        assert_eq!(columns_that_fit(MIN_WIDTH, &widths, FLEX, FLEX_MIN), 3);
    }

    #[test]
    fn share_of_is_a_percentage_of_the_whole() {
        assert_eq!(share_of(1, 4), 25.0);
        assert_eq!(share_of(5, 0), 0.0);
        assert_eq!(share_of(10_737_419, 10_737_419), 100.0);
    }

    #[test]
    fn shell_names_a_known_extension() {
        assert!(!shell_type_name("exe").is_empty());
    }
}
