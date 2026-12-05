pub mod actions;
pub mod app;
pub mod model;
pub mod scan;
pub mod theme;
pub mod treemap;
pub mod ui_legend;
pub mod ui_tree;
pub mod ui_treemap;

const ICON_SIDE: u32 = 64;
const ICON_RGBA: &[u8] = include_bytes!("../assets/icon_64.rgba");
const _: () = assert!(ICON_RGBA.len() == (ICON_SIDE * ICON_SIDE * 4) as usize);

fn app_icon() -> eframe::egui::IconData {
    eframe::egui::IconData { rgba: ICON_RGBA.to_vec(), width: ICON_SIDE, height: ICON_SIDE }
}

pub fn run() -> eframe::Result {
    eframe::run_native(
        "dirstat",
        eframe::NativeOptions {
            viewport: eframe::egui::ViewportBuilder::default()
                .with_inner_size([1400.0, 860.0])
                .with_icon(app_icon()),
            ..Default::default()
        },
        Box::new(|cc| {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            theme::apply(&cc.egui_ctx);
            let mut state = app::AppState::new();
            if let Ok(RawWindowHandle::Win32(handle)) = cc.window_handle().map(|h| h.as_raw()) {
                state.hwnd = handle.hwnd.get();
            }
            Ok(Box::new(state))
        }),
    )
}
