//! Application state, the scan lifecycle, and the Obsidian Studio chrome (command bar, breadcrumbs, status bar).

use crate::actions::{self, AppItem, Chosen, Entry};
use crate::model::{DirId, NodeId, Tree};
use crate::scan::{self, ScanEvent, ScanHandle, ScanMode, ScanTarget};
use crate::theme::{self, palette};
use crate::{
    ui_legend, ui_tree,
    ui_treemap::{self, is_within, TreemapCache},
};
use eframe::egui::{self, CornerRadius, FontId, RichText, Stroke, Vec2};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::time::Instant;
use windows::Win32::Foundation::HWND;

/// Confirmation prompt state for pressing Delete (Recycle Bin) or Shift+Delete (permanent) on one or more items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDelete {
    pub ids: Vec<NodeId>,
    pub permanent: bool,
}

/// Rename dialog state triggered by F2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRename {
    pub id: NodeId,
    pub new_name: String,
    pub focus_requested: bool,
}

/// Which size metric the tree share bars emphasize.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum SizeMetric {
    #[default]
    Allocated,
    Logical,
}

/// A scan currently running in the background. Dropping it cancels the scan and closes its channel.
pub struct ActiveScan {
    pub target: ScanTarget,
    pub handle: ScanHandle,
    pub rx: Receiver<ScanEvent>,
    pub progress: (u64, u64),
    pub disk: Option<(u64, u64)>,
    pub started: Instant,
}

/// A completed scan currently displayed in the UI. All `NodeId`/`DirId` fields belong exclusively to `tree`.
pub struct LoadedScan {
    pub target: ScanTarget,
    pub tree: Tree,
    pub mode: ScanMode,
    pub skipped: u64,
    pub disk: Option<(u64, u64)>,
    pub secs: Option<f32>,
    /// Primary (focused) selected item.
    pub selected: Option<NodeId>,
    /// Full set of selected items (supports Ctrl+Click, Shift+Click, Ctrl+A, Shift+Arrows).
    pub selection: HashSet<NodeId>,
    /// Range anchor for Shift+Click / Shift+Arrow selection.
    pub selection_anchor: Option<NodeId>,
    /// Monotonic revision bumped whenever `selection` changes (O(1) treemap highlight invalidation).
    pub selection_rev: u64,
    pub expanded: HashSet<NodeId>,
    /// The folder the treemap shows; typed as [`DirId`] so it can never name a file.
    pub treemap_root: DirId,
    pub treemap_cache: Option<TreemapCache>,
    /// Set by a treemap click; the tree pane scrolls to `selected` once, then clears it.
    pub scroll_to_selected: bool,
    /// Item right-clicked in the last frame, and whether Shift was held; its shell menu opens in the next frame.
    pub pending_menu: Option<(NodeId, bool)>,
    /// Active tree filter query (case-insensitive substring).
    pub filter: String,
    /// Active size metric toggle (`Allocated` vs `Logical`).
    pub size_metric: SizeMetric,
    /// Optional extension rank clicked in the legend to isolate in the treemap.
    pub highlighted_ext: Option<u16>,
    /// Pending confirmation dialog triggered by Delete / Shift+Delete.
    pub pending_delete: Option<PendingDelete>,
    /// Pending rename dialog triggered by F2.
    pub pending_rename: Option<PendingRename>,
    /// Focus the filter input on the next frame (Ctrl+F / Ctrl+E / F3).
    pub focus_filter: bool,
    /// Back/forward navigation stacks for treemap zoom (Alt+Left / Alt+Right).
    pub zoom_back: Vec<DirId>,
    pub zoom_forward: Vec<DirId>,
    /// Cached visible rows for `ui_tree`, rebuilt only when `rows_dirty` is set.
    pub visible_rows: Vec<(NodeId, usize)>,
    pub rows_dirty: bool,
}

impl LoadedScan {
    pub fn new(
        target: ScanTarget,
        tree: Tree,
        mode: ScanMode,
        skipped: u64,
        disk: Option<(u64, u64)>,
        secs: Option<f32>,
    ) -> Self {
        let root = tree.root();
        Self {
            target,
            expanded: HashSet::from([root.as_node()]),
            treemap_root: root,
            tree,
            mode,
            skipped,
            disk,
            secs,
            selected: None,
            selection: HashSet::new(),
            selection_anchor: None,
            selection_rev: 0,
            treemap_cache: None,
            scroll_to_selected: false,
            pending_menu: None,
            filter: String::new(),
            size_metric: SizeMetric::Allocated,
            highlighted_ext: None,
            pending_delete: None,
            pending_rename: None,
            focus_filter: false,
            zoom_back: Vec::new(),
            zoom_forward: Vec::new(),
            visible_rows: Vec::new(),
            rows_dirty: true,
        }
    }

    pub fn invalidate_treemap(&mut self) {
        self.treemap_cache = None;
    }

    pub fn invalidate_rows(&mut self) {
        self.rows_dirty = true;
    }

    pub fn zoom_to(&mut self, dir: DirId) {
        if self.treemap_root != dir {
            self.zoom_back.push(self.treemap_root);
            self.zoom_forward.clear();
            self.treemap_root = dir;
            self.invalidate_treemap();
        }
    }

    /// Navigates back in treemap zoom history (Alt+Left), skipping any detached folders.
    pub fn navigate_back(&mut self) -> bool {
        while let Some(prev) = self.zoom_back.pop() {
            if self.tree.is_attached(prev.as_node()) && prev != self.treemap_root {
                self.zoom_forward.push(self.treemap_root);
                self.treemap_root = prev;
                self.invalidate_treemap();
                return true;
            }
        }
        false
    }

    /// Navigates forward in treemap zoom history (Alt+Right), skipping any detached folders.
    pub fn navigate_forward(&mut self) -> bool {
        while let Some(next) = self.zoom_forward.pop() {
            if self.tree.is_attached(next.as_node()) && next != self.treemap_root {
                self.zoom_back.push(self.treemap_root);
                self.treemap_root = next;
                self.invalidate_treemap();
                return true;
            }
        }
        false
    }

    /// Replaces selection with a single item and sets both focus and range anchor.
    pub fn select_only(&mut self, id: NodeId) {
        self.selection.clear();
        self.selection.insert(id);
        self.selected = Some(id);
        self.selection_anchor = Some(id);
        self.selection_rev = self.selection_rev.wrapping_add(1);
    }

    /// Toggles `id` in `selection` (Ctrl+Click / Ctrl+Space).
    pub fn toggle_select(&mut self, id: NodeId) {
        if !self.selection.remove(&id) {
            self.selection.insert(id);
        }
        self.selected = Some(id);
        self.selection_anchor = Some(id);
        self.selection_rev = self.selection_rev.wrapping_add(1);
    }

    /// Selects the contiguous visible-row range from `selection_anchor` (or `selected`) to `target`.
    /// When `additive` is true (Ctrl+Shift+Click), adds the range to the existing selection; otherwise replaces it.
    pub fn select_range_to(&mut self, target: NodeId, additive: bool) {
        self.ensure_rows();
        let anchor = self.selection_anchor.or(self.selected).unwrap_or(target);
        let a_idx = self.visible_rows.iter().position(|&(r, _)| r == anchor);
        let b_idx = self.visible_rows.iter().position(|&(r, _)| r == target);
        if !additive {
            self.selection.clear();
        }
        match (a_idx, b_idx) {
            (Some(a), Some(b)) => {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                for &(id, _) in &self.visible_rows[lo..=hi] {
                    self.selection.insert(id);
                }
            }
            _ => {
                self.selection.insert(target);
            }
        }
        self.selected = Some(target);
        if self.selection_anchor.is_none() {
            self.selection_anchor = Some(anchor);
        }
        self.selection_rev = self.selection_rev.wrapping_add(1);
    }

    /// Selects all currently visible rows (Ctrl+A).
    pub fn select_all_visible(&mut self) {
        self.ensure_rows();
        self.selection.clear();
        for &(id, _) in &self.visible_rows {
            self.selection.insert(id);
        }
        if self.selected.is_none() {
            self.selected = self.visible_rows.first().map(|&(id, _)| id);
            self.selection_anchor = self.selected;
        }
        self.selection_rev = self.selection_rev.wrapping_add(1);
    }

    /// Clears all selected items.
    pub fn clear_selection(&mut self) {
        if !self.selection.is_empty() || self.selected.is_some() {
            self.selection.clear();
            self.selected = None;
            self.selection_anchor = None;
            self.selection_rev = self.selection_rev.wrapping_add(1);
        }
    }

    /// Handles a click on `id` using Windows Explorer modifier rules (`Shift`, `Ctrl`, `Ctrl+Shift`).
    pub fn click_select(&mut self, id: NodeId, ctrl: bool, shift: bool) {
        match (ctrl, shift) {
            (_, true) => self.select_range_to(id, ctrl),
            (true, false) => self.toggle_select(id),
            (false, false) => self.select_only(id),
        }
    }

    /// Returns the top-level selected nodes (excluding any node whose ancestor is also selected),
    /// preventing double-counting in totals and double-deletion in batch delete.
    pub fn top_level_selection(&self) -> Vec<NodeId> {
        let mut out = Vec::new();
        for &id in &self.selection {
            if !self.tree.is_attached(id) {
                continue;
            }
            let mut ancestor_selected = false;
            let mut cur = self.tree.node(id).parent;
            while let Some(p) = cur {
                if self.selection.contains(&p.as_node()) {
                    ancestor_selected = true;
                    break;
                }
                cur = self.tree.dir(p).parent;
            }
            if !ancestor_selected {
                out.push(id);
            }
        }
        out.sort_unstable();
        out
    }

    /// Ensures `visible_rows` is up to date before keyboard navigation reads it.
    pub fn ensure_rows(&mut self) {
        if self.rows_dirty {
            self.visible_rows = ui_tree::filtered_visible_rows(&self.tree, &self.expanded, &self.filter);
            self.rows_dirty = false;
        }
    }
}

pub struct AppState {
    pub loaded: Option<LoadedScan>,
    pub active: Option<ActiveScan>,
    /// Most recently requested scan target (for the Rescan button).
    pub last_target: Option<ScanTarget>,
    pub error: Option<String>,
    /// The main window, as the shell menu's owner; 0 when unknown.
    pub hwnd: isize,
    /// File type names the shell gave for each extension, so it is asked once per extension.
    pub type_names: HashMap<String, String>,
    /// The system theme and window focus at the last frame; the Windows app mode is read again when either changes.
    pub theme_key: Option<(Option<egui::Theme>, bool)>,
    /// The drives as "C: Local Disk", read at startup.
    pub drives: Vec<(char, String)>,
    /// What the Scan button scans: C: (or the first drive) at startup, then whatever the Select dropdown picked.
    pub choice: Option<ScanTarget>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        let drives: Vec<(char, String)> = logical_drives()
            .into_iter()
            .map(|letter| (letter, drive_label(letter, &shell_display_name(letter))))
            .collect();
        AppState {
            loaded: None,
            active: None,
            last_target: None,
            error: None,
            hwnd: 0,
            type_names: HashMap::new(),
            theme_key: None,
            choice: drives
                .iter()
                .find(|&&(letter, _)| letter == 'C')
                .or(drives.first())
                .map(|&(letter, _)| ScanTarget::Volume(letter)),
            drives,
        }
    }

    #[cfg(test)]
    pub(crate) fn start_detached(&mut self, target: ScanTarget, disk: Option<(u64, u64)>) -> Sender<ScanEvent> {
        self.active = None;
        self.error = None;
        self.last_target = Some(target.clone());
        let (tx, rx) = channel();
        self.active = Some(ActiveScan {
            target,
            handle: ScanHandle::detached(),
            rx,
            progress: (0, 0),
            disk,
            started: Instant::now(),
        });
        tx
    }

    pub fn begin_scan(&mut self, target: ScanTarget, ctx: &egui::Context) {
        self.active = None;
        self.error = None;
        self.last_target = Some(target.clone());
        let (tx, rx) = channel();
        let disk = disk_space(&match &target {
            ScanTarget::Volume(letter) => PathBuf::from(format!(r"{letter}:\")),
            ScanTarget::Folder(path) => path.clone(),
        });
        let ctx = ctx.clone();
        let handle = scan::start(target.clone(), tx, Box::new(move || ctx.request_repaint()));
        self.active = Some(ActiveScan { target, handle, rx, progress: (0, 0), disk, started: Instant::now() });
    }

    pub fn context_menu(&mut self, id: NodeId, extended: bool) {
        let Some(loaded) = &self.loaded else { return };
        let tree = &loaded.tree;
        if !tree.is_attached(id) || !has_menu(tree, id) {
            return;
        }
        let path = actions::shell_path(tree.path(id));
        let entries = menu_entries(tree, id, loaded.treemap_root);
        let shell = has_shell_menu(tree, id);
        match actions::show_context_menu(HWND(self.hwnd as *mut _), Path::new(&path), extended, &entries, shell) {
            Ok(Chosen::Shell) => self.forget_if_gone(id, exists),
            Ok(Chosen::App(item)) => self.app_item(id, item),
            Ok(Chosen::Nothing) => {}
            Err(e) => self.error = Some(format!("{path}: {}", e.message())),
        }
    }

    fn app_item(&mut self, id: NodeId, item: AppItem) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        let tree = &loaded.tree;
        let path = actions::shell_path(tree.path(id));
        let dir = actions::shell_path(tree.path(tree.folder_of(id).as_node()));
        let result = match item {
            AppItem::Explore => {
                actions::explore(Path::new(&path), !tree.node(id).is_dir()).map_err(|e| format!("{path}: {e}"))
            }
            AppItem::CommandPrompt => actions::command_prompt(Path::new(&dir)).map_err(|e| format!("{dir}: {e}")),
            AppItem::CopyPath => actions::copy_text(&path).map_err(|e| format!("{path}: {e}")),
            AppItem::Export => {
                let Some(file) = rfd::FileDialog::new()
                    .set_file_name("dirstat-export.csv")
                    .add_filter("CSV", &["csv"])
                    .save_file()
                else {
                    return;
                };
                std::fs::write(&file, csv_export(tree, id)).map_err(|e| format!("{}: {e}", file.display()))
            }
            AppItem::CopyInfo => actions::copy_text(&info_line(tree, id)).map_err(|e| format!("{path}: {e}")),
            AppItem::ZoomIn => {
                let target = tree.folder_of(id);
                loaded.zoom_to(target);
                Ok(())
            }
            AppItem::ZoomOut => {
                let target = zoom_out_root(tree, loaded.treemap_root);
                loaded.zoom_to(target);
                Ok(())
            }
        };
        if let Err(e) = result {
            self.error = Some(e);
        }
    }

    pub(crate) fn forget_if_gone(&mut self, id: NodeId, exists: impl FnOnce(&Path) -> bool) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        let tree = &mut loaded.tree;
        if !tree.is_attached(id) || !has_shell_menu(tree, id) || exists(Path::new(&tree.path(id))) {
            return;
        }
        let parent = tree.node(id).parent;
        tree.remove(id);
        loaded.selection.retain(|&n| tree.is_attached(n));
        if loaded.selected.is_some_and(|s| !tree.is_attached(s)) {
            loaded.selected = parent.map(DirId::as_node);
            if let Some(p) = loaded.selected {
                if loaded.selection.is_empty() {
                    loaded.selection.insert(p);
                }
            }
        }
        if loaded.selection_anchor.is_some_and(|a| !tree.is_attached(a)) {
            loaded.selection_anchor = loaded.selected;
        }
        loaded.selection_rev = loaded.selection_rev.wrapping_add(1);
        // Extension ranks may have shifted after `remove` re-sorted `exts`.
        loaded.highlighted_ext = None;
        if !tree.is_attached(loaded.treemap_root.as_node()) {
            loaded.treemap_root = parent.unwrap_or(tree.root());
        }
        loaded.invalidate_treemap();
        loaded.invalidate_rows();
    }

    /// Opens the delete confirmation prompt for all selected deletable items (excluding root, unaccounted, and
    /// descendants of another already-selected folder).
    pub(crate) fn request_delete_selected(&mut self, permanent: bool) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        let mut ids: Vec<NodeId> = loaded
            .top_level_selection()
            .into_iter()
            .filter(|&id| has_shell_menu(&loaded.tree, id))
            .collect();
        if ids.is_empty() {
            if let Some(id) = loaded.selected {
                if loaded.tree.is_attached(id) && has_shell_menu(&loaded.tree, id) {
                    ids.push(id);
                }
            }
        }
        if !ids.is_empty() {
            loaded.pending_delete = Some(PendingDelete { ids, permanent });
        }
    }

    /// Executes a confirmed batch delete via `delete_fn`, then removes every deleted item from the tree.
    pub(crate) fn confirm_delete(&mut self, delete_fn: impl FnOnce(HWND, &[&Path], bool) -> Result<(), String>) {
        let Some(pending) = self.loaded.as_mut().and_then(|l| l.pending_delete.take()) else { return };
        let targets: Vec<(NodeId, String)> = {
            let Some(loaded) = &self.loaded else { return };
            pending
                .ids
                .into_iter()
                .filter(|&id| loaded.tree.is_attached(id) && has_shell_menu(&loaded.tree, id))
                .map(|id| (id, actions::shell_path(loaded.tree.path(id))))
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        let path_refs: Vec<&Path> = targets.iter().map(|(_, p)| Path::new(p.as_str())).collect();
        if let Err(e) = delete_fn(HWND(self.hwnd as *mut _), &path_refs, pending.permanent) {
            self.error = Some(e);
        }
        for (id, _) in targets {
            self.forget_if_gone(id, exists);
        }
    }

    /// Opens the rename dialog (F2) for the currently selected item, if it is a real file/folder below the root.
    pub(crate) fn request_rename_selected(&mut self) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        let Some(id) = loaded.selected else { return };
        if loaded.tree.is_attached(id) && has_shell_menu(&loaded.tree, id) {
            let current = loaded.tree.node(id).name.clone();
            loaded.pending_rename = Some(PendingRename { id, new_name: current, focus_requested: true });
        }
    }

    /// Executes a confirmed rename via `rename_fn`, then updates `Tree` in place.
    pub(crate) fn confirm_rename(&mut self, rename_fn: impl FnOnce(&Path, &str) -> Result<(), String>) {
        let Some(pending) = self.loaded.as_mut().and_then(|l| l.pending_rename.take()) else { return };
        let new_name = pending.new_name.trim().to_string();
        let old_path = {
            let Some(loaded) = &self.loaded else { return };
            if !loaded.tree.is_attached(pending.id) || !has_shell_menu(&loaded.tree, pending.id) {
                return;
            }
            if new_name == loaded.tree.node(pending.id).name {
                return;
            }
            actions::shell_path(loaded.tree.path(pending.id))
        };
        match rename_fn(Path::new(&old_path), &new_name) {
            Ok(()) => {
                if let Some(loaded) = self.loaded.as_mut() {
                    loaded.tree.rename(pending.id, new_name);
                    loaded.highlighted_ext = None;
                    loaded.invalidate_treemap();
                    loaded.invalidate_rows();
                }
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Moves tree selection by `delta` visible rows (Up/Down/PageUp/PageDown); with `extend` (Shift), extends range.
    pub(crate) fn move_selection(&mut self, delta: isize, extend: bool) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        loaded.ensure_rows();
        if loaded.visible_rows.is_empty() {
            return;
        }
        let last = loaded.visible_rows.len() - 1;
        let next_idx = match loaded.selected.and_then(|sel| loaded.visible_rows.iter().position(|&(r, _)| r == sel)) {
            Some(cur) => cur.saturating_add_signed(delta).min(last),
            None => if delta >= 0 { 0 } else { last },
        };
        let target = loaded.visible_rows[next_idx].0;
        if extend {
            loaded.select_range_to(target, false);
        } else {
            loaded.select_only(target);
        }
        loaded.scroll_to_selected = true;
    }

    pub(crate) fn select_edge(&mut self, end: bool, extend: bool) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        loaded.ensure_rows();
        let target = if end { loaded.visible_rows.last() } else { loaded.visible_rows.first() };
        if let Some(&(id, _)) = target {
            if extend {
                loaded.select_range_to(id, false);
            } else {
                loaded.select_only(id);
            }
            loaded.scroll_to_selected = true;
        }
    }

    /// Explorer Right Arrow: expand collapsed folder, or move to its first child if already expanded.
    pub(crate) fn arrow_right(&mut self) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        let Some(id) = loaded.selected else { return };
        let node = loaded.tree.node(id);
        if !node.is_dir() || node.children().is_empty() {
            return;
        }
        if loaded.expanded.insert(id) {
            loaded.invalidate_rows();
        } else if let Some(&first_child) = node.children().first() {
            loaded.select_only(first_child);
            loaded.scroll_to_selected = true;
        }
    }

    /// Explorer Left Arrow: collapse expanded folder, or move selection to parent.
    pub(crate) fn arrow_left(&mut self) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        let Some(id) = loaded.selected else { return };
        let node = loaded.tree.node(id);
        if node.is_dir() && loaded.expanded.remove(&id) {
            loaded.invalidate_rows();
        } else if let Some(parent) = node.parent {
            loaded.select_only(parent.as_node());
            loaded.scroll_to_selected = true;
        }
    }

    /// Explorer `*` (NumPad Multiply): iteratively expand all subfolders under the selected folder.
    pub(crate) fn expand_all_under_selected(&mut self) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        let start = loaded.selected.unwrap_or(loaded.tree.root().as_node());
        let mut stack = vec![start];
        let mut changed = false;
        while let Some(id) = stack.pop() {
            let node = loaded.tree.node(id);
            if node.is_dir() && !node.children().is_empty() {
                changed |= loaded.expanded.insert(id);
                for &child in node.children() {
                    if loaded.tree.node(child).is_dir() {
                        stack.push(child);
                    }
                }
            }
        }
        if changed {
            loaded.invalidate_rows();
        }
    }

    /// Explorer type-ahead: pressing a letter/digit jumps to the next visible row starting with that character.
    pub(crate) fn jump_to_prefix(&mut self, ch: char) {
        let Some(loaded) = self.loaded.as_mut() else { return };
        loaded.ensure_rows();
        let n = loaded.visible_rows.len();
        if n == 0 {
            return;
        }
        let target_lower = ch.to_ascii_lowercase();
        let start = loaded
            .selected
            .and_then(|sel| loaded.visible_rows.iter().position(|&(r, _)| r == sel))
            .map_or(0, |i| (i + 1) % n);
        for offset in 0..n {
            let id = loaded.visible_rows[(start + offset) % n].0;
            if loaded
                .tree
                .node(id)
                .name
                .chars()
                .next()
                .is_some_and(|c| c.to_ascii_lowercase() == target_lower)
            {
                loaded.select_only(id);
                loaded.scroll_to_selected = true;
                return;
            }
        }
    }

    /// Copies all selected items' paths (newline-separated when multiple, matching Explorer's "Copy as path").
    fn copy_selected_path(&mut self) {
        let Some(loaded) = &self.loaded else { return };
        let mut ids: Vec<NodeId> = loaded
            .selection
            .iter()
            .copied()
            .filter(|&id| loaded.tree.is_attached(id) && !loaded.tree.is_unaccounted(id))
            .collect();
        if ids.is_empty() {
            if let Some(id) = loaded.selected {
                if loaded.tree.is_attached(id) && !loaded.tree.is_unaccounted(id) {
                    ids.push(id);
                }
            }
        }
        if ids.is_empty() {
            return;
        }
        ids.sort_unstable();
        let text: String = ids
            .into_iter()
            .map(|id| actions::shell_path(loaded.tree.path(id)))
            .collect::<Vec<_>>()
            .join("\r\n");
        if let Err(e) = actions::copy_text(&text) {
            self.error = Some(format!("copy failed: {e}"));
        }
    }

    pub fn pump(&mut self) {
        loop {
            let Some(active) = self.active.as_mut() else { return };
            let event = match active.rx.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.active = None;
                    self.error = Some("scan stopped unexpectedly".into());
                    return;
                }
            };
            match event {
                ScanEvent::Progress { files, bytes } => active.progress = (files, bytes),
                ScanEvent::Done { tree, mode, skipped } => {
                    let finished = self.active.take().unwrap();
                    let secs = Some(finished.started.elapsed().as_secs_f32());
                    self.loaded = Some(LoadedScan::new(finished.target, tree, mode, skipped, finished.disk, secs));
                    self.error = None;
                    return;
                }
                ScanEvent::Failed(message) => {
                    self.active = None;
                    self.error = Some(message);
                    return;
                }
            }
        }
    }
}

impl eframe::App for AppState {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.pump();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let key = (ui.ctx().system_theme(), ui.input(|i| i.focused));
        if self.theme_key != Some(key) {
            self.theme_key = Some(key);
            theme::apply(ui.ctx());
        }
        if let Some((id, extended)) = self.loaded.as_mut().and_then(|l| l.pending_menu.take()) {
            self.context_menu(id, extended);
        }
        if ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy))) {
            self.copy_selected_path();
        }
        handle_explorer_shortcuts(ui, self);
        let pal = palette(ui.visuals().dark_mode);
        let line = Stroke::new(1.0, pal.separator);

        // 1. Unified Command Bar (chrome surface)
        let top = egui::Panel::top("top_bar")
            .frame(chrome_frame(ui, egui::Margin::symmetric(12, 8)))
            .show(ui, |ui| top_bar(ui, self))
            .response
            .rect;
        ui.painter().hline(top.x_range(), top.bottom() - 0.5, line);

        // 2. Breadcrumb + View Toggle Bar (when a tree is loaded)
        if self.loaded.is_some() {
            let crumbs = egui::Panel::top("breadcrumb_bar")
                .frame(panel_frame(ui, egui::Margin::symmetric(12, 5)))
                .show(ui, |ui| breadcrumb_bar(ui, self))
                .response
                .rect;
            ui.painter().hline(crumbs.x_range(), crumbs.bottom() - 0.5, line);
        }

        // 3. Bottom Status Bar (chrome surface)
        let status = egui::Panel::bottom("status")
            .frame(chrome_frame(ui, egui::Margin::symmetric(12, 4)))
            .show(ui, |ui| status_bar(ui, self))
            .response
            .rect;
        ui.painter().hline(status.x_range(), status.top() + 0.5, line);

        // 4. Cushion Treemap Pane
        let treemap_height = ui.available_rect_before_wrap().height() * 0.40;
        let treemap = egui::Panel::bottom("treemap")
            .frame(egui::Frame::new().fill(pal.tm_bg).inner_margin(egui::Margin::ZERO))
            .resizable(true)
            .default_size(treemap_height)
            .show(ui, |ui| {
                ui.set_min_height(ui.available_height());
                ui_treemap::show(ui, self)
            })
            .response
            .rect;
        ui.painter().hline(treemap.x_range(), treemap.top() + 0.5, line);

        // 5. Right File-Types Legend Pane
        let legend = egui::Panel::right("legend")
            .frame(panel_frame(ui, egui::Margin::ZERO))
            .resizable(true)
            .default_size(ui_legend::WIDTH)
            .min_size(ui_legend::MIN_WIDTH)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui_legend::show(ui, self)
            })
            .response
            .rect;
        ui.painter().vline(legend.left() + 0.5, legend.y_range(), line);

        // 6. Central Directory Tree Pane
        egui::CentralPanel::default().frame(panel_frame(ui, egui::Margin::ZERO)).show(ui, |ui| {
            if self.loaded.is_none() && self.active.is_none() && self.error.is_none() {
                empty_state(ui, self);
            } else {
                ui_tree::show(ui, self);
            }
        });

        // 7. Confirmation Modals (Delete / Shift+Delete, F2 Rename)
        delete_confirm_modal(ui, self);
        rename_modal(ui, self);
    }
}

/// Dispatches all standard Windows File Explorer keyboard & mouse shortcuts.
fn handle_explorer_shortcuts(ui: &mut egui::Ui, state: &mut AppState) {
    let modal_open = state
        .loaded
        .as_ref()
        .is_some_and(|l| l.pending_delete.is_some() || l.pending_rename.is_some());
    if modal_open {
        return;
    }

    // Mouse Back / Forward side buttons (Explorer Extra1 / Extra2)
    let (mouse_back, mouse_fwd) = ui.input(|i| {
        (
            i.pointer.button_clicked(egui::PointerButton::Extra1),
            i.pointer.button_clicked(egui::PointerButton::Extra2),
        )
    });
    if mouse_back {
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.navigate_back();
        }
        return;
    }
    if mouse_fwd {
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.navigate_forward();
        }
        return;
    }

    let (
        key_f5,
        key_ctrl_r,
        key_ctrl_w,
        key_focus_search,
        key_esc,
        key_del,
        key_f2,
        key_enter,
        key_backspace,
        key_up,
        key_down,
        key_left,
        key_right,
        key_home,
        key_end,
        key_pgup,
        key_pgdn,
        key_f10,
        key_ctrl_a,
        key_ctrl_space,
        key_ctrl_shift_c,
        key_ctrl_shift_e,
        typed_char,
        mods,
    ) = ui.input(|i| {
        let m = i.modifiers;
        let typed = i.events.iter().find_map(|e| match e {
            egui::Event::Text(t) if t.chars().count() == 1 => t.chars().next(),
            _ => None,
        });
        (
            i.key_pressed(egui::Key::F5),
            m.command && i.key_pressed(egui::Key::R),
            m.command && i.key_pressed(egui::Key::W),
            (m.command && (i.key_pressed(egui::Key::F) || i.key_pressed(egui::Key::E) || i.key_pressed(egui::Key::L)))
                || (m.alt && i.key_pressed(egui::Key::D))
                || i.key_pressed(egui::Key::F3),
            i.key_pressed(egui::Key::Escape),
            i.key_pressed(egui::Key::Delete),
            i.key_pressed(egui::Key::F2),
            i.key_pressed(egui::Key::Enter),
            i.key_pressed(egui::Key::Backspace),
            i.key_pressed(egui::Key::ArrowUp),
            i.key_pressed(egui::Key::ArrowDown),
            i.key_pressed(egui::Key::ArrowLeft),
            i.key_pressed(egui::Key::ArrowRight),
            i.key_pressed(egui::Key::Home),
            i.key_pressed(egui::Key::End),
            i.key_pressed(egui::Key::PageUp),
            i.key_pressed(egui::Key::PageDown),
            i.key_pressed(egui::Key::F10),
            m.command && !m.shift && !m.alt && i.key_pressed(egui::Key::A),
            m.command && i.key_pressed(egui::Key::Space),
            m.command && m.shift && i.key_pressed(egui::Key::C),
            m.command && m.shift && i.key_pressed(egui::Key::E),
            typed,
            m,
        )
    });

    // Global shortcuts (work even when filter box is focused)
    if key_ctrl_w {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        return;
    }
    if key_f5 || key_ctrl_r {
        let target = state.last_target.as_ref().or(state.loaded.as_ref().map(|l| &l.target)).cloned();
        if let Some(target) = target {
            state.begin_scan(target, ui.ctx());
        }
        return;
    }
    if key_focus_search {
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.focus_filter = true;
        }
        return;
    }
    if key_esc {
        if let Some(loaded) = state.loaded.as_mut() {
            if !loaded.filter.is_empty() {
                loaded.filter.clear();
                loaded.invalidate_rows();
            } else if loaded.highlighted_ext.is_some() {
                loaded.highlighted_ext = None;
            } else if loaded.selection.len() > 1 {
                if let Some(sel) = loaded.selected {
                    loaded.select_only(sel);
                } else {
                    loaded.clear_selection();
                }
            }
        }
        return;
    }

    // Remaining shortcuts are suppressed while typing in a text field (e.g. the filter box).
    if ui.ctx().egui_wants_keyboard_input() {
        return;
    }

    // Ctrl+A: Select all visible rows
    if key_ctrl_a {
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.select_all_visible();
        }
        return;
    }

    // Ctrl+Space: Toggle selection of focused item
    if key_ctrl_space {
        if let Some(loaded) = state.loaded.as_mut() {
            if let Some(id) = loaded.selected {
                loaded.toggle_select(id);
            }
        }
        return;
    }

    // Alt + Arrow navigation (Explorer Back / Forward / Up)
    if mods.alt && key_left {
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.navigate_back();
        }
        return;
    }
    if mods.alt && key_right {
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.navigate_forward();
        }
        return;
    }
    if (mods.alt && key_up) || key_backspace {
        if let Some(loaded) = state.loaded.as_mut() {
            let parent = zoom_out_root(&loaded.tree, loaded.treemap_root);
            loaded.zoom_to(parent);
        }
        return;
    }

    // Alt+Enter: Windows Properties dialog
    if mods.alt && key_enter {
        if let Some((path, hwnd)) = state.loaded.as_ref().and_then(|l| {
            let id = l.selected?;
            if !l.tree.is_attached(id) || l.tree.is_unaccounted(id) {
                return None;
            }
            Some((actions::shell_path(l.tree.path(id)), HWND(state.hwnd as *mut _)))
        }) {
            if let Err(e) = actions::show_properties(hwnd, Path::new(&path)) {
                state.error = Some(e);
            }
        }
        return;
    }

    // Enter: open file with default app, or zoom into & expand folder
    if key_enter && !mods.any() {
        let open_file = state.loaded.as_mut().and_then(|loaded| {
            let id = loaded.selected?;
            if !loaded.tree.is_attached(id) || loaded.tree.is_unaccounted(id) {
                return None;
            }
            if let Some(dir) = loaded.tree.as_dir(id) {
                if loaded.expanded.insert(id) {
                    loaded.invalidate_rows();
                }
                loaded.zoom_to(dir);
                None
            } else {
                Some(actions::shell_path(loaded.tree.path(id)))
            }
        });
        if let Some(path) = open_file {
            if let Err(e) = actions::open_item(HWND(state.hwnd as *mut _), Path::new(&path)) {
                state.error = Some(e);
            }
        }
        return;
    }

    // Delete / Shift+Delete: confirmation prompt (single or multi-select)
    if key_del {
        state.request_delete_selected(mods.shift);
        return;
    }

    // F2: rename selected file or folder
    if key_f2 {
        state.request_rename_selected();
        return;
    }

    // Shift+F10: open native context menu for selected item
    if mods.shift && key_f10 {
        if let Some(loaded) = state.loaded.as_mut() {
            if let Some(id) = loaded.selected {
                if has_menu(&loaded.tree, id) {
                    loaded.pending_menu = Some((id, false));
                    ui.ctx().request_repaint();
                }
            }
        }
        return;
    }

    // Ctrl+Shift+C: Copy as path (all selected items)
    if key_ctrl_shift_c {
        state.copy_selected_path();
        return;
    }

    // Ctrl+Shift+E: Reveal in Windows Explorer
    if key_ctrl_shift_e {
        let target = state.loaded.as_ref().and_then(|l| {
            let id = l.selected?;
            if !l.tree.is_attached(id) || l.tree.is_unaccounted(id) {
                return None;
            }
            Some((actions::shell_path(l.tree.path(id)), !l.tree.node(id).is_dir()))
        });
        if let Some((path, is_file)) = target {
            if let Err(e) = actions::explore(Path::new(&path), is_file) {
                state.error = Some(format!("{path}: {e}"));
            }
        }
        return;
    }

    // Tree navigation (with Shift range extension)
    if key_up {
        state.move_selection(-1, mods.shift);
    } else if key_down {
        state.move_selection(1, mods.shift);
    } else if key_pgup {
        state.move_selection(-20, mods.shift);
    } else if key_pgdn {
        state.move_selection(20, mods.shift);
    } else if key_home {
        state.select_edge(false, mods.shift);
    } else if key_end {
        state.select_edge(true, mods.shift);
    } else if key_right {
        state.arrow_right();
    } else if key_left {
        state.arrow_left();
    } else if let Some(ch) = typed_char {
        match ch {
            '*' => state.expand_all_under_selected(),
            '+' | '=' => state.arrow_right(),
            '-' => state.arrow_left(),
            c if c.is_ascii_alphanumeric() && !mods.command && !mods.alt => state.jump_to_prefix(c),
            _ => {}
        }
    }
}

fn rename_modal(ui: &mut egui::Ui, state: &mut AppState) {
    let is_open = state.loaded.as_ref().is_some_and(|l| l.pending_rename.is_some());
    if !is_open {
        return;
    }
    let pal = palette(ui.visuals().dark_mode);
    let mut confirm = false;
    let mut cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));

    egui::Modal::new(ui.make_persistent_id("rename_modal")).show(ui.ctx(), |ui| {
        ui.set_min_width(380.0);
        ui.set_max_width(460.0);
        if let Some(pending) = state.loaded.as_mut().and_then(|l| l.pending_rename.as_mut()) {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.label(RichText::new("Rename item").size(15.0).strong().color(pal.text));
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut pending.new_name)
                        .desired_width(f32::INFINITY),
                );
                if pending.focus_requested {
                    pending.focus_requested = false;
                    resp.request_focus();
                }
                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    confirm = true;
                }
                ui.add_space(4.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let save_btn = egui::Button::new(RichText::new("Rename").strong().color(pal.on_accent))
                        .fill(pal.accent)
                        .stroke(Stroke::NONE)
                        .min_size(Vec2::new(76.0, 28.0));
                    if ui.add(save_btn).clicked() {
                        confirm = true;
                    }
                    if ui.add(egui::Button::new("Cancel").min_size(Vec2::new(72.0, 28.0))).clicked() {
                        cancel = true;
                    }
                });
            });
        }
    });

    if confirm {
        state.confirm_rename(actions::rename_item);
    } else if cancel {
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.pending_rename = None;
        }
    }
}

fn delete_confirm_modal(ui: &mut egui::Ui, state: &mut AppState) {
    let Some((permanent, count, first_name, first_path, is_dir, total_size, total_files, total_folders)) =
        state.loaded.as_ref().and_then(|loaded| {
            let pending = loaded.pending_delete.as_ref()?;
            let valid: Vec<NodeId> = pending.ids.iter().copied().filter(|&id| loaded.tree.is_attached(id)).collect();
            if valid.is_empty() {
                return None;
            }
            let first = loaded.tree.node(valid[0]);
            let (mut total_size, mut total_files, mut total_folders) = (0u64, 0u64, 0u64);
            for &id in &valid {
                let n = loaded.tree.node(id);
                total_size = total_size.saturating_add(n.size);
                if n.is_dir() {
                    total_files += u64::from(n.files());
                    total_folders += u64::from(n.folders()) + 1;
                } else {
                    total_files += 1;
                }
            }
            Some((
                pending.permanent,
                valid.len(),
                first.name.clone(),
                actions::shell_path(loaded.tree.path(valid[0])),
                first.is_dir(),
                total_size,
                total_files,
                total_folders,
            ))
        })
    else {
        return;
    };

    let pal = palette(ui.visuals().dark_mode);
    let mut confirm = ui.input(|i| i.key_pressed(egui::Key::Enter));
    let mut cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));

    let title = if permanent { "Delete permanently?" } else { "Move to Recycle Bin?" };
    let action_label = if permanent { "Delete Permanently" } else { "Move to Recycle Bin" };

    egui::Modal::new(ui.make_persistent_id("delete_confirm_modal")).show(ui.ctx(), |ui| {
        ui.set_min_width(400.0);
        ui.set_max_width(480.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(RichText::new(title).size(15.0).strong().color(if permanent { pal.error } else { pal.text }));
            if count == 1 {
                let detail = if is_dir {
                    format!(
                        "This folder holds {} files and {} subfolders ({} allocated).",
                        ui_tree::format_count(total_files),
                        ui_tree::format_count(total_folders.saturating_sub(1)),
                        ui_tree::format_size(total_size)
                    )
                } else {
                    format!("Size on disk: {}.", ui_tree::format_size(total_size))
                };
                ui.label(RichText::new(format!("Are you sure you want to delete \"{first_name}\"?")).color(pal.text));
                ui.label(RichText::new(detail).size(11.5).color(pal.muted));
                egui::Frame::new()
                    .fill(pal.input)
                    .stroke(Stroke::new(1.0, pal.separator))
                    .corner_radius(CornerRadius::same(5))
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&first_path).font(FontId::monospace(11.0)).color(pal.muted));
                    });
            } else {
                ui.label(RichText::new(format!("Are you sure you want to delete {count} selected items?")).color(pal.text));
                ui.label(
                    RichText::new(format!(
                        "Total: {} files · {} allocated.",
                        ui_tree::format_count(total_files),
                        ui_tree::format_size(total_size)
                    ))
                    .size(11.5)
                    .color(pal.muted),
                );
            }
            if permanent {
                ui.label(RichText::new("Shift+Delete was pressed — this cannot be undone.").size(11.0).color(pal.error));
            }
            ui.add_space(4.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let delete_btn = egui::Button::new(RichText::new(action_label).strong().color(pal.on_accent))
                    .fill(if permanent { pal.error } else { pal.accent })
                    .stroke(Stroke::NONE)
                    .min_size(Vec2::new(0.0, 28.0));
                if ui.add(delete_btn).clicked() {
                    confirm = true;
                }
                if ui.add(egui::Button::new("Cancel").min_size(Vec2::new(72.0, 28.0))).clicked() {
                    cancel = true;
                }
            });
        });
    });

    if confirm {
        state.confirm_delete(actions::delete_paths);
    } else if cancel {
        if let Some(loaded) = state.loaded.as_mut() {
            loaded.pending_delete = None;
        }
    }
}

pub(crate) fn has_shell_menu(tree: &Tree, id: NodeId) -> bool {
    id != tree.root().as_node() && !tree.is_unaccounted(id)
}

pub(crate) fn has_menu(tree: &Tree, id: NodeId) -> bool {
    !tree.is_unaccounted(id)
}

fn exists(path: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn panel_frame(ui: &egui::Ui, margin: egui::Margin) -> egui::Frame {
    egui::Frame::new().fill(palette(ui.visuals().dark_mode).bg).inner_margin(margin)
}

fn chrome_frame(ui: &egui::Ui, margin: egui::Margin) -> egui::Frame {
    egui::Frame::new().fill(palette(ui.visuals().dark_mode).chrome).inner_margin(margin)
}

fn accent_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let pal = palette(ui.visuals().dark_mode);
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        for (state, fill) in [
            (&mut w.inactive, pal.accent),
            (&mut w.hovered, pal.accent_hover),
            (&mut w.active, pal.accent_hover),
        ] {
            state.weak_bg_fill = fill;
            state.bg_fill = fill;
            state.bg_stroke = Stroke::NONE;
            state.fg_stroke.color = pal.on_accent;
        }
        ui.add_enabled(enabled, egui::Button::new(RichText::new(text).strong()).min_size(Vec2::new(56.0, 26.0)))
    })
    .inner
}

fn surface_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(text).min_size(Vec2::new(0.0, 26.0)))
}

fn empty_state(ui: &mut egui::Ui, state: &mut AppState) {
    let pal = palette(ui.visuals().dark_mode);
    ui.centered_and_justified(|ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.25);
            ui.label(RichText::new("Select a drive or folder to analyze").size(18.0).strong().color(pal.text));
            ui.add_space(6.0);
            ui.label(RichText::new("Fast NTFS MFT scanner with interactive cushion treemap").size(12.5).color(pal.muted));
            ui.add_space(14.0);
            if let Some(target) = state.choice.clone() {
                if accent_button(ui, "Scan Selected Drive", true).clicked() {
                    state.begin_scan(target, ui.ctx());
                }
            }
        });
    });
}

fn top_bar(ui: &mut egui::Ui, state: &mut AppState) {
    let pal = palette(ui.visuals().dark_mode);
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;

            // Left: Drive picker + Scan / Rescan
            let selected = match &state.choice {
                Some(ScanTarget::Volume(letter)) => state
                    .drives
                    .iter()
                    .find(|(l, _)| l == letter)
                    .map_or(format!("{letter}:"), |(_, label)| label.clone()),
                Some(ScanTarget::Folder(path)) => path.display().to_string(),
                None => "Select drive…".to_string(),
            };
            egui::ComboBox::from_id_salt("select").width(190.0).selected_text(selected).show_ui(ui, |ui| {
                for (letter, label) in &state.drives {
                    let on = matches!(state.choice, Some(ScanTarget::Volume(l)) if l == *letter);
                    if ui.selectable_label(on, label).clicked() {
                        state.choice = Some(ScanTarget::Volume(*letter));
                    }
                }
                ui.separator();
                if ui
                    .selectable_label(matches!(state.choice, Some(ScanTarget::Folder(_))), "Select folder…")
                    .clicked()
                {
                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                        state.choice = Some(ScanTarget::Folder(path));
                    }
                }
            });

            if accent_button(ui, "Scan", state.choice.is_some()).clicked() {
                if let Some(target) = state.choice.clone() {
                    state.begin_scan(target, ui.ctx());
                }
            }
            let rescan_target = state.last_target.as_ref().or(state.loaded.as_ref().map(|l| &l.target)).cloned();
            if surface_button(ui, "↻ Rescan", rescan_target.is_some()).clicked() {
                if let Some(target) = rescan_target {
                    state.begin_scan(target, ui.ctx());
                }
            }

            // Right-aligned quick filter input (reserved width)
            let filter_w = if state.loaded.is_some() { 210.0 } else { 0.0 };
            let bar_w = (ui.available_width() - filter_w - 16.0).max(120.0);

            // Center: Inline Storage / Scan Progress Gauge
            ui.allocate_ui_with_layout(Vec2::new(bar_w, 26.0), egui::Layout::top_down(egui::Align::LEFT), |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                let (left_text, right_text, fill_frac) = capacity_summary(state);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(left_text).size(11.0).color(pal.text));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(right_text).font(FontId::monospace(10.5)).color(pal.muted));
                    });
                });
                let (rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 5.0), egui::Sense::hover());
                let painter = ui.painter();
                painter.rect_filled(rect, CornerRadius::same(3), pal.bar_track);
                if let Some(frac) = fill_frac {
                    let w = (rect.width() * frac.clamp(0.0, 1.0)).max(0.0);
                    if w > 0.0 {
                        let fill = egui::Rect::from_min_size(rect.min, Vec2::new(w, rect.height()));
                        painter.rect_filled(fill, CornerRadius::same(3), pal.bar);
                    }
                } else {
                    // Indeterminate animated shimmer while scanning a folder or unknown disk.
                    let t = (ui.input(|i| i.time) as f32 * 0.7).fract();
                    let seg_w = rect.width() * 0.28;
                    let x = rect.left() + (rect.width() - seg_w) * t;
                    let seg = egui::Rect::from_min_size(egui::Pos2::new(x, rect.top()), Vec2::new(seg_w, rect.height()));
                    painter.rect_filled(seg, CornerRadius::same(3), pal.bar);
                    ui.ctx().request_repaint();
                }
            });

            // Right: Quick Filter
            if let Some(loaded) = state.loaded.as_mut() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !loaded.filter.is_empty() && ui.small_button("×").on_hover_text("Clear filter (Esc)").clicked() {
                        loaded.filter.clear();
                        loaded.invalidate_rows();
                    }
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut loaded.filter)
                            .desired_width(175.0)
                            .hint_text("Filter… (Ctrl+F)"),
                    );
                    if loaded.focus_filter {
                        loaded.focus_filter = false;
                        resp.request_focus();
                    }
                    if resp.changed() {
                        loaded.invalidate_rows();
                    }
                });
            }
        });

        if let Some(error) = &state.error {
            ui.add_space(4.0);
            ui.label(RichText::new(error).size(11.5).color(pal.error));
        }
    });
}

/// Interactive breadcrumb trail (`C: › Users › Admin`), telemetry badge, Zoom Out, and Allocated/Logical toggle.
fn breadcrumb_bar(ui: &mut egui::Ui, state: &mut AppState) {
    let Some(loaded) = state.loaded.as_mut() else { return };
    let pal = palette(ui.visuals().dark_mode);
    let crumbs = breadcrumb_trail(&loaded.tree, loaded.treemap_root);
    let mut zoom_target: Option<DirId> = None;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let can_back = !loaded.zoom_back.is_empty();
        let can_fwd = !loaded.zoom_forward.is_empty();
        if ui
            .add_enabled(can_back, egui::Button::new(RichText::new("←").size(12.0).color(if can_back { pal.text } else { pal.muted })).frame(false))
            .on_hover_text("Back (Alt+Left)")
            .clicked()
        {
            loaded.navigate_back();
        }
        if ui
            .add_enabled(can_fwd, egui::Button::new(RichText::new("→").size(12.0).color(if can_fwd { pal.text } else { pal.muted })).frame(false))
            .on_hover_text("Forward (Alt+Right)")
            .clicked()
        {
            loaded.navigate_forward();
        }
        ui.add_space(4.0);
        let last = crumbs.len().saturating_sub(1);
        for (i, &(dir_id, ref name)) in crumbs.iter().enumerate() {
            if i > 0 {
                ui.label(RichText::new("›").size(11.5).color(pal.muted));
            }
            let is_current = i == last;
            let text = if is_current {
                RichText::new(name).size(11.5).strong().color(pal.text)
            } else {
                RichText::new(name).size(11.5).color(pal.muted)
            };
            if ui.add(egui::Button::new(text).frame(false)).clicked() && !is_current {
                zoom_target = Some(dir_id);
            }
        }

        // Telemetry pill badge ("MFT · 0.38s")
        ui.add_space(6.0);
        let badge_text = telemetry_badge(loaded);
        egui::Frame::new()
            .fill(pal.badge_bg)
            .corner_radius(CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.label(RichText::new(badge_text).font(FontId::monospace(10.0)).strong().color(pal.badge_fg));
            });

        // Right-aligned Zoom Out + Allocated / Logical segmented control
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // Segmented control
            egui::Frame::new()
                .fill(pal.chrome)
                .stroke(Stroke::new(1.0, pal.separator))
                .corner_radius(CornerRadius::same(5))
                .inner_margin(egui::Margin::same(2))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (metric, label) in [(SizeMetric::Logical, "Logical"), (SizeMetric::Allocated, "Allocated")] {
                        let active = loaded.size_metric == metric;
                        let fill = if active { pal.selected } else { egui::Color32::TRANSPARENT };
                        let color = if active { pal.text } else { pal.muted };
                        let btn = egui::Button::new(RichText::new(label).size(10.5).color(color))
                            .fill(fill)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(4));
                        if ui.add(btn).clicked() {
                            loaded.size_metric = metric;
                        }
                    }
                });

            ui.add_space(6.0);
            let can_zoom_out = loaded.treemap_root != loaded.tree.root();
            if ui
                .add_enabled(
                    can_zoom_out,
                    egui::Button::new(RichText::new("↑ Zoom Out").size(11.0).color(if can_zoom_out { pal.text } else { pal.muted }))
                        .frame(false),
                )
                .clicked()
            {
                zoom_target = Some(zoom_out_root(&loaded.tree, loaded.treemap_root));
            }
        });
    });

    if let Some(target) = zoom_target {
        loaded.zoom_to(target);
    }
}

fn status_bar(ui: &mut egui::Ui, state: &AppState) {
    let pal = palette(ui.visuals().dark_mode);
    ui.horizontal(|ui| {
        if let Some(loaded) = &state.loaded {
            let left = if loaded.selection.len() > 1 {
                multi_selection_status(loaded)
            } else {
                let id = status_node(&loaded.tree, loaded.selected, loaded.treemap_root);
                selection_status(&loaded.tree, id)
            };
            ui.label(RichText::new(left).size(11.0).color(pal.muted));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let root = loaded.tree.dir(loaded.tree.root());
                let right = match loaded.disk {
                    Some((total, _)) if total > 0 => format!(
                        "{} files · {} / {}",
                        ui_tree::format_count(u64::from(root.files())),
                        ui_tree::format_size(root.size),
                        ui_tree::format_size(total)
                    ),
                    _ => format!(
                        "{} files · {}",
                        ui_tree::format_count(u64::from(root.files())),
                        ui_tree::format_size(root.size)
                    ),
                };
                ui.label(RichText::new(right).font(FontId::monospace(10.5)).color(pal.muted));
            });
        } else if let Some(active) = &state.active {
            ui.label(RichText::new(progress_label(active.progress)).size(11.0).color(pal.muted));
        } else {
            ui.label(RichText::new("Ready").size(11.0).color(pal.muted));
        }
    });
}

/// Returns `(left_label, right_label, bar_fraction)` for the top command bar gauge.
fn capacity_summary(state: &AppState) -> (String, String, Option<f32>) {
    if let Some(active) = &state.active {
        let frac = progress_fraction(state);
        let right = active
            .disk
            .map(|(t, f)| format!("{} free", ui_tree::format_size(f.min(t))))
            .unwrap_or_default();
        return (progress_label(active.progress), right, frac);
    }
    let disk = state.loaded.as_ref().and_then(|l| l.disk);
    if let Some((total, free)) = disk {
        let used = total.saturating_sub(free);
        let frac = if total == 0 { 0.0 } else { used as f32 / total as f32 };
        return (
            format!("{} of {} used ({:.1}%)", ui_tree::format_size(used), ui_tree::format_size(total), frac * 100.0),
            format!("{} free", ui_tree::format_size(free)),
            Some(frac),
        );
    }
    (status_text(state), String::new(), progress_fraction(state))
}

/// Breadcrumb segments from `tree.root()` down to `dir`.
pub(crate) fn breadcrumb_trail(tree: &Tree, dir: DirId) -> Vec<(DirId, String)> {
    let mut out = Vec::new();
    let mut cur = Some(dir);
    while let Some(d) = cur {
        let node = tree.dir(d);
        out.push((d, node.name.clone()));
        cur = node.parent;
    }
    out.reverse();
    out
}

fn telemetry_badge(loaded: &LoadedScan) -> String {
    let mode = match loaded.mode {
        ScanMode::Mft => "MFT",
        ScanMode::Walk => "Walk",
    };
    let mut s = match loaded.secs {
        Some(secs) => format!("{mode} · {secs:.2}s"),
        None => mode.to_string(),
    };
    if loaded.skipped > 0 {
        s += &format!(" · {} skipped", loaded.skipped);
    }
    s
}

/// The line describing scan state: live counters while scanning, empty when an error is shown,
/// else how the loaded scan went.
fn status_text(state: &AppState) -> String {
    if let Some(active) = &state.active {
        return progress_label(active.progress);
    }
    if state.error.is_some() {
        return String::new();
    }
    let Some(loaded) = &state.loaded else { return String::new() };
    let mut text = match loaded.secs {
        Some(secs) => format!("Scan complete in {secs:.2} seconds"),
        None => "Scan complete".to_string(),
    };
    text += match loaded.mode {
        ScanMode::Mft => " (fast, MFT)",
        ScanMode::Walk => " (fallback walk)",
    };
    if let Some(skipped) = skipped_label(loaded) {
        text += &format!("; {skipped}");
    }
    text
}

fn progress_fraction(state: &AppState) -> Option<f32> {
    if let Some(active) = &state.active {
        let (total, free) = active.disk.filter(|_| matches!(active.target, ScanTarget::Volume(_)))?;
        let used = total.saturating_sub(free);
        return (used > 0).then(|| (active.progress.1 as f32 / used as f32).min(0.99));
    }
    if state.error.is_some() {
        return Some(0.0);
    }
    Some(if state.loaded.is_some() { 1.0 } else { 0.0 })
}

pub(crate) fn counts(tree: &Tree, id: NodeId) -> (u64, u64, u64) {
    let node = tree.node(id);
    if node.is_dir() {
        let (files, folders) = (u64::from(node.files()), u64::from(node.folders()));
        (files + folders, files, folders)
    } else {
        (1, 1, 0)
    }
}

pub fn info_line(tree: &Tree, id: NodeId) -> String {
    let node = tree.node(id);
    let (items, files, folders) = counts(tree, id);
    [
        actions::shell_path(tree.path(id)),
        node.logical.to_string(),
        node.size.to_string(),
        items.to_string(),
        files.to_string(),
        folders.to_string(),
    ]
    .join("\t")
}

pub(crate) fn menu_entries(tree: &Tree, id: NodeId, treemap_root: DirId) -> [Entry; 8] {
    [
        Entry::Item(AppItem::Explore, true),
        Entry::Item(AppItem::CommandPrompt, true),
        Entry::Item(AppItem::CopyPath, true),
        Entry::Item(AppItem::Export, true),
        Entry::Item(AppItem::CopyInfo, true),
        Entry::Separator,
        Entry::Item(AppItem::ZoomIn, tree.folder_of(id) != treemap_root),
        Entry::Item(AppItem::ZoomOut, treemap_root != tree.root()),
    ]
}

pub(crate) fn zoom_out_root(tree: &Tree, root: DirId) -> DirId {
    tree.dir(root).parent.unwrap_or(root)
}

pub(crate) fn status_node(tree: &Tree, selected: Option<NodeId>, treemap_root: DirId) -> NodeId {
    match selected {
        Some(id) if is_within(tree, id, treemap_root.as_node()) => id,
        _ => treemap_root.as_node(),
    }
}

pub fn csv_export(tree: &Tree, id: NodeId) -> String {
    let mut out = String::from("\u{feff}Path,Size,Allocated,Items,Files,Folders\r\n");
    let mut stack = vec![id];
    while let Some(current) = stack.pop() {
        let node = tree.node(current);
        let (items, files, folders) = counts(tree, current);
        let fields = [
            csv_field(&actions::shell_path(tree.path(current))),
            node.logical.to_string(),
            node.size.to_string(),
            items.to_string(),
            files.to_string(),
            folders.to_string(),
        ];
        out += &fields.join(",");
        out += "\r\n";
        stack.extend(node.children().iter().rev().copied());
    }
    out
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

pub fn multi_selection_status(loaded: &LoadedScan) -> String {
    let top = loaded.top_level_selection();
    let (mut files, mut size, mut logical) = (0u64, 0u64, 0u64);
    for id in top {
        let n = loaded.tree.node(id);
        files += if n.is_dir() { u64::from(n.files()) } else { 1 };
        size = size.saturating_add(n.size);
        logical = logical.saturating_add(n.logical);
    }
    format!(
        "{} items selected · {} files · {} allocated ({} logical)",
        ui_tree::format_count(loaded.selection.len() as u64),
        ui_tree::format_count(files),
        ui_tree::format_size(size),
        ui_tree::format_size(logical),
    )
}

pub fn selection_status(tree: &Tree, id: NodeId) -> String {
    let node = tree.node(id);
    let files = if node.is_dir() { u64::from(node.files()) } else { 1 };
    format!(
        "Selected: {} · {} files · {} allocated ({} logical)",
        node.name,
        ui_tree::format_count(files),
        ui_tree::format_size(node.size),
        ui_tree::format_size(node.logical),
    )
}

fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let (mut total, mut free) = (0u64, 0u64);
    unsafe { GetDiskFreeSpaceExW(&windows::core::HSTRING::from(path), None, Some(&mut total), Some(&mut free)) }.ok()?;
    Some((total, free))
}

fn skipped_label(loaded: &LoadedScan) -> Option<String> {
    (loaded.skipped > 0).then(|| format!("{} items could not be read", loaded.skipped))
}

fn progress_label((files, bytes): (u64, u64)) -> String {
    format!("Scanning: {} files, {}", ui_tree::format_count(files), ui_tree::format_size(bytes))
}

fn shell_display_name(letter: char) -> String {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
    use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_DISPLAYNAME};
    let mut info = SHFILEINFOW::default();
    let found = unsafe {
        SHGetFileInfoW(
            &HSTRING::from(format!(r"{letter}:\")),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_DISPLAYNAME,
        )
    };
    if found == 0 {
        return String::new();
    }
    let len = info.szDisplayName.iter().position(|&c| c == 0).unwrap_or(info.szDisplayName.len());
    String::from_utf16_lossy(&info.szDisplayName[..len])
}

fn drive_label(letter: char, display: &str) -> String {
    let upper = letter.to_ascii_uppercase();
    let suffix_upper = format!(" ({upper}:)");
    let suffix_lower = format!(" ({}:)", upper.to_ascii_lowercase());
    let name = display
        .strip_suffix(&suffix_upper)
        .or_else(|| display.strip_suffix(&suffix_lower))
        .unwrap_or(display)
        .trim();
    if name.is_empty() { format!("{upper}:") } else { format!("{upper}: {name}") }
}

fn logical_drives() -> Vec<char> {
    use windows::Win32::Storage::FileSystem::GetLogicalDriveStringsW;
    let mut buf = [0u16; 512];
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf[..])) } as usize;
    buf[..len.min(buf.len())]
        .split(|&unit| unit == 0)
        .filter_map(|root| root.first().and_then(|&unit| char::from_u32(unit as u32)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TreeBuilder;

    fn tree() -> Tree {
        TreeBuilder::new("test").finish()
    }

    #[test]
    fn app_starts_idle_with_no_auto_scan_and_manifest_requires_admin() {
        let state = AppState::new();
        assert!(state.loaded.is_none());
        assert!(state.active.is_none());

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifest = std::fs::read_to_string(root.join("dirstat.manifest")).unwrap();
        assert!(manifest.contains("requireAdministrator"));
        let cargo = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(cargo.contains("test = false"), "bin test must stay disabled so `cargo test` runs unelevated");
    }

    #[test]
    fn stale_events_after_rescan_are_ignored() {
        let mut state = AppState::new();
        let first = state.start_detached(ScanTarget::Volume('C'), None);
        let _second = state.start_detached(ScanTarget::Volume('D'), None);
        assert!(first.send(ScanEvent::Done { tree: tree(), mode: ScanMode::Walk, skipped: 0 }).is_err());
        state.pump();
        assert!(state.loaded.is_none());
        assert_eq!(state.active.as_ref().unwrap().progress, (0, 0));
    }

    #[test]
    fn progress_event_updates_counters() {
        let mut state = AppState::new();
        let tx = state.start_detached(ScanTarget::Volume('C'), None);
        tx.send(ScanEvent::Progress { files: 3, bytes: 4096 }).unwrap();
        state.pump();
        assert_eq!(state.active.as_ref().unwrap().progress, (3, 4096));
    }

    #[test]
    fn done_event_sets_loaded_scan_and_mode() {
        let mut state = AppState::new();
        let tx = state.start_detached(ScanTarget::Volume('C'), Some((1000, 400)));
        let tree = tree();
        let root = tree.root();
        tx.send(ScanEvent::Done { tree, mode: ScanMode::Mft, skipped: 2 }).unwrap();
        state.pump();
        assert!(state.active.is_none());
        let loaded = state.loaded.as_ref().unwrap();
        assert_eq!(loaded.mode, ScanMode::Mft);
        assert_eq!(loaded.skipped, 2);
        assert_eq!(loaded.disk, Some((1000, 400)));
        assert_eq!(loaded.expanded, HashSet::from([root.as_node()]));
        assert_eq!(loaded.treemap_root, root);
    }

    #[test]
    fn failed_rescan_preserves_loaded_disk_and_does_not_claim_complete() {
        let mut state = AppState::new();
        let tx1 = state.start_detached(ScanTarget::Volume('C'), Some((1000, 200)));
        tx1.send(ScanEvent::Done { tree: tree(), mode: ScanMode::Mft, skipped: 0 }).unwrap();
        state.pump();
        assert_eq!(state.loaded.as_ref().unwrap().disk, Some((1000, 200)));

        let tx2 = state.start_detached(ScanTarget::Folder(PathBuf::from(r"D:\locked")), Some((5000, 1000)));
        tx2.send(ScanEvent::Failed("cannot read D:\\locked".into())).unwrap();
        state.pump();

        assert!(state.active.is_none());
        assert_eq!(state.error.as_deref(), Some("cannot read D:\\locked"));
        let loaded = state.loaded.as_ref().unwrap();
        assert_eq!(loaded.target, ScanTarget::Volume('C'));
        assert_eq!(loaded.disk, Some((1000, 200)));
        assert_eq!(status_text(&state), "");
        assert_eq!(progress_fraction(&state), Some(0.0));
    }

    fn state_with_file() -> (AppState, DirId, NodeId, NodeId) {
        let mut b = TreeBuilder::new("C:");
        let root = b.root();
        let a = b.add_dir(root, "a");
        let f = b.add_file(a, "f.bin", 10, 10);
        let g = b.add_file(root, "g.bin", 7, 7);
        let mut state = AppState::new();
        let mut loaded = LoadedScan::new(ScanTarget::Volume('C'), b.finish(), ScanMode::Mft, 0, None, None);
        loaded.selected = Some(f);
        state.loaded = Some(loaded);
        (state, a, f, g)
    }

    fn root_size(state: &AppState) -> u64 {
        let tree = &state.loaded.as_ref().unwrap().tree;
        tree.dir(tree.root()).size
    }

    #[test]
    fn breadcrumb_trail_walks_from_root_to_dir() {
        let (state, a, _, _) = state_with_file();
        let tree = &state.loaded.as_ref().unwrap().tree;
        let trail = breadcrumb_trail(tree, a);
        assert_eq!(trail, vec![(tree.root(), "C:".into()), (a, "a".into())]);
    }

    #[test]
    fn item_still_there_after_the_menu_stays() {
        let (mut state, _, f, _) = state_with_file();
        state.forget_if_gone(f, |path| {
            assert_eq!(path, Path::new(r"C:\a\f.bin"));
            true
        });
        assert_eq!(root_size(&state), 17);
        assert_eq!(state.loaded.as_ref().unwrap().selected, Some(f));
    }

    #[test]
    fn item_gone_after_the_menu_leaves_the_tree() {
        let (mut state, a, f, _) = state_with_file();
        state.loaded.as_mut().unwrap().treemap_cache = Some(TreemapCache::empty_for_test());
        state.loaded.as_mut().unwrap().highlighted_ext = Some(0);
        state.forget_if_gone(f, |_| false);
        let loaded = state.loaded.as_ref().unwrap();
        assert_eq!(loaded.tree.dir(a).size, 0);
        assert_eq!(loaded.tree.dir(a).files(), 0);
        assert_eq!(root_size(&state), 7);
        assert!(!loaded.tree.dir(a).children().contains(&f));
        assert_eq!(loaded.selected, Some(a.as_node()));
        assert!(loaded.treemap_cache.is_none());
        assert!(loaded.highlighted_ext.is_none());
    }

    #[test]
    fn delete_shortcut_prompts_for_real_items_and_ignores_root_and_unaccounted() {
        let (mut state, _, f, _) = state_with_file();
        let root = state.loaded.as_ref().unwrap().tree.root().as_node();

        // Root cannot be deleted via Del.
        state.loaded.as_mut().unwrap().selected = Some(root);
        state.request_delete_selected(false);
        assert!(state.loaded.as_ref().unwrap().pending_delete.is_none());

        // Unaccounted item cannot be deleted via Del.
        state.loaded.as_mut().unwrap().tree.add_unaccounted(100);
        let unacc = state.loaded.as_ref().unwrap().tree.dir(state.loaded.as_ref().unwrap().tree.root()).children()[0];
        assert!(state.loaded.as_ref().unwrap().tree.is_unaccounted(unacc));
        state.loaded.as_mut().unwrap().selected = Some(unacc);
        state.request_delete_selected(true);
        assert!(state.loaded.as_ref().unwrap().pending_delete.is_none());

        // Real file opens the confirmation prompt with the right permanent flag.
        state.loaded.as_mut().unwrap().select_only(f);
        state.request_delete_selected(false);
        assert_eq!(state.loaded.as_ref().unwrap().pending_delete, Some(PendingDelete { ids: vec![f], permanent: false }));

        // Confirming calls the delete handler with the item's path and clears `pending_delete`.
        let mut called = None;
        state.confirm_delete(|_, paths, permanent| {
            called = Some((paths.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>(), permanent));
            Ok(())
        });
        assert_eq!(called, Some((vec![PathBuf::from(r"C:\a\f.bin")], false)));
        assert!(state.loaded.as_ref().unwrap().pending_delete.is_none());
    }

    #[test]
    fn multi_select_shift_ctrl_click_ctrl_a_batch_delete_and_type_ahead() {
        let (mut state, a, f, g) = state_with_file();
        let root = state.loaded.as_ref().unwrap().tree.root().as_node();
        // Expand `a` so visible rows are: [root, a, f, g]
        state.loaded.as_mut().unwrap().expanded.insert(a.as_node());
        state.loaded.as_mut().unwrap().invalidate_rows();

        // Click `a`, then Shift+Click `g` -> selects contiguous range [a, f, g].
        state.loaded.as_mut().unwrap().click_select(a.as_node(), false, false);
        state.loaded.as_mut().unwrap().click_select(g, false, true);
        assert_eq!(state.loaded.as_ref().unwrap().selection, HashSet::from([a.as_node(), f, g]));

        // `top_level_selection` excludes `f` because its parent `a` is already selected (no double-counting/deleting!).
        assert_eq!(state.loaded.as_ref().unwrap().top_level_selection(), vec![a.as_node(), g]);
        // Multi-selection status counts `a` (10 B) + `g` (7 B) = 17 B, NOT 27 B!
        assert!(multi_selection_status(state.loaded.as_ref().unwrap()).contains("17 B allocated"));

        // Ctrl+Click `g` toggles it off.
        state.loaded.as_mut().unwrap().click_select(g, true, false);
        assert_eq!(state.loaded.as_ref().unwrap().selection, HashSet::from([a.as_node(), f]));

        // Ctrl+A selects all 4 visible rows.
        state.loaded.as_mut().unwrap().select_all_visible();
        assert_eq!(state.loaded.as_ref().unwrap().selection.len(), 4);

        // Batch delete of `[a, f, g]` (after deselecting root) sends only top-level `[a, g]`.
        state.loaded.as_mut().unwrap().toggle_select(root);
        state.request_delete_selected(true);
        assert_eq!(
            state.loaded.as_ref().unwrap().pending_delete,
            Some(PendingDelete { ids: vec![a.as_node(), g], permanent: true })
        );

        // Type-ahead 'g' jumps to `g.bin`.
        state.loaded.as_mut().unwrap().pending_delete = None;
        state.loaded.as_mut().unwrap().select_only(root);
        state.jump_to_prefix('g');
        assert_eq!(state.loaded.as_ref().unwrap().selected, Some(g));
    }

    #[test]
    fn explorer_navigation_shortcuts_traverse_expand_collapse_and_history() {
        let (mut state, a, f, g) = state_with_file();
        let root = state.loaded.as_ref().unwrap().tree.root();

        // Home / Down / Up / End
        state.select_edge(false, false);
        assert_eq!(state.loaded.as_ref().unwrap().selected, Some(root.as_node()));
        state.move_selection(1, false);
        assert_eq!(state.loaded.as_ref().unwrap().selected, Some(a.as_node()));
        // Right expands `a`, second Right moves into its first child `f`.
        state.arrow_right();
        assert!(state.loaded.as_ref().unwrap().expanded.contains(&a.as_node()));
        state.arrow_right();
        assert_eq!(state.loaded.as_ref().unwrap().selected, Some(f));
        // Shift+Down extends selection from `f` to `g`.
        state.move_selection(1, true);
        assert_eq!(state.loaded.as_ref().unwrap().selection, HashSet::from([f, g]));
        // Left from file `g` moves to parent `root`.
        state.arrow_left();
        assert_eq!(state.loaded.as_ref().unwrap().selected, Some(root.as_node()));
        // Select `a`, collapse it with Left.
        state.loaded.as_mut().unwrap().select_only(a.as_node());
        state.arrow_left();
        assert!(!state.loaded.as_ref().unwrap().expanded.contains(&a.as_node()));
        // End jumps to last visible row (`g`).
        state.select_edge(true, false);
        assert_eq!(state.loaded.as_ref().unwrap().selected, Some(g));

        // Expand all (`*`) expands `a` under root.
        state.loaded.as_mut().unwrap().select_only(root.as_node());
        state.expand_all_under_selected();
        assert!(state.loaded.as_ref().unwrap().expanded.contains(&a.as_node()));

        // Zoom history: zoom into `a`, then Back -> root, Forward -> `a`.
        state.loaded.as_mut().unwrap().zoom_to(a);
        assert_eq!(state.loaded.as_ref().unwrap().treemap_root, a);
        assert!(state.loaded.as_mut().unwrap().navigate_back());
        assert_eq!(state.loaded.as_ref().unwrap().treemap_root, root);
        assert!(state.loaded.as_mut().unwrap().navigate_forward());
        assert_eq!(state.loaded.as_ref().unwrap().treemap_root, a);

        // F2 rename updates the tree node and clears `pending_rename`.
        state.loaded.as_mut().unwrap().select_only(f);
        state.request_rename_selected();
        state.loaded.as_mut().unwrap().pending_rename.as_mut().unwrap().new_name = "renamed.txt".into();
        state.confirm_rename(|_, _| Ok(()));
        assert_eq!(state.loaded.as_ref().unwrap().tree.node(f).name, "renamed.txt");
        assert!(state.loaded.as_ref().unwrap().pending_rename.is_none());
    }

    #[test]
    fn root_is_never_forgotten() {
        let (mut state, _, _, _) = state_with_file();
        let root = state.loaded.as_ref().unwrap().tree.root().as_node();
        state.forget_if_gone(root, |_| panic!("the root must not be checked"));
        assert_eq!(root_size(&state), 17);
    }

    #[test]
    fn detached_item_is_never_checked() {
        let (mut state, a, f, _) = state_with_file();
        state.loaded.as_mut().unwrap().tree.remove(a.as_node());
        state.forget_if_gone(f, |_| panic!("a detached item must not be checked"));
        assert_eq!(root_size(&state), 7);
    }

    #[test]
    fn unaccounted_item_has_no_menu_and_is_never_forgotten() {
        let (mut state, _, f, _) = state_with_file();
        let tree = &mut state.loaded.as_mut().unwrap().tree;
        tree.add_unaccounted(100);
        let item = tree.dir(tree.root()).children()[0];
        assert!(tree.is_unaccounted(item));
        assert!(!has_shell_menu(tree, item));
        assert!(!has_shell_menu(tree, tree.root().as_node()));
        assert!(has_shell_menu(tree, f));
        assert!(!has_menu(tree, item));
        assert!(has_menu(tree, tree.root().as_node()));
        state.forget_if_gone(item, |_| panic!("the unaccounted item must not be checked"));
        assert_eq!(root_size(&state), 100);
    }

    #[test]
    fn rescan_clears_pending_menu() {
        let (mut state, _, f, _) = state_with_file();
        state.loaded.as_mut().unwrap().pending_menu = Some((f, false));
        let tx = state.start_detached(ScanTarget::Volume('C'), None);
        tx.send(ScanEvent::Done { tree: tree(), mode: ScanMode::Walk, skipped: 0 }).unwrap();
        state.pump();
        assert!(state.loaded.as_ref().unwrap().pending_menu.is_none());
    }

    #[test]
    fn info_line_is_tab_separated_for_files_and_folders() {
        let (state, a, f, _) = state_with_file();
        let tree = &state.loaded.as_ref().unwrap().tree;
        assert_eq!(info_line(tree, f), "C:\\a\\f.bin\t10\t10\t1\t1\t0");
        assert_eq!(info_line(tree, a.as_node()), "C:\\a\t10\t10\t1\t1\t0");
        assert_eq!(info_line(tree, tree.root().as_node()), "C:\\\t17\t17\t3\t2\t1");
    }

    #[test]
    fn csv_export_has_bom_header_and_one_row_per_item() {
        let mut b = TreeBuilder::new("C:");
        let root = b.root();
        let dir = b.add_dir(root, "a, \"b\"");
        b.add_file(dir, "line\nbreak.txt", 10, 8);
        b.add_file(root, "plain.bin", 7, 7);
        let tree = b.finish();
        let expected = "\u{feff}Path,Size,Allocated,Items,Files,Folders\r\n\
            C:\\,15,17,3,2,1\r\n\
            \"C:\\a, \"\"b\"\"\",8,10,1,1,0\r\n\
            \"C:\\a, \"\"b\"\"\\line\nbreak.txt\",8,10,1,1,0\r\n\
            C:\\plain.bin,7,7,1,1,0\r\n";
        assert_eq!(csv_export(&tree, tree.root().as_node()), expected);
        assert_eq!(&csv_export(&tree, tree.root().as_node()).as_bytes()[..3], [0xEF, 0xBB, 0xBF]);
    }

    #[test]
    fn csv_field_quotes_only_what_needs_it() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("two\r\nlines"), "\"two\r\nlines\"");
    }

    #[test]
    fn zoom_out_goes_to_the_parent_and_stops_at_the_root() {
        let (state, a, _, _) = state_with_file();
        let tree = &state.loaded.as_ref().unwrap().tree;
        assert_eq!(zoom_out_root(tree, a), tree.root());
        assert_eq!(zoom_out_root(tree, tree.root()), tree.root());
    }

    #[test]
    fn zoom_menu_items_are_grayed_when_they_would_do_nothing() {
        let (state, a, f, g) = state_with_file();
        let tree = &state.loaded.as_ref().unwrap().tree;
        let root = tree.root();
        let zoom = |entries: [Entry; 8]| (entries[6], entries[7]);
        assert_eq!(
            zoom(menu_entries(tree, root.as_node(), root)),
            (Entry::Item(AppItem::ZoomIn, false), Entry::Item(AppItem::ZoomOut, false))
        );
        assert_eq!(zoom(menu_entries(tree, f, a)), (Entry::Item(AppItem::ZoomIn, false), Entry::Item(AppItem::ZoomOut, true)));
        assert_eq!(zoom(menu_entries(tree, g, a)), (Entry::Item(AppItem::ZoomIn, true), Entry::Item(AppItem::ZoomOut, true)));
    }

    #[test]
    fn zoom_actions_move_the_treemap_root_and_drop_its_layout() {
        let (mut state, a, f, _) = state_with_file();
        let root = state.loaded.as_ref().unwrap().tree.root();
        state.loaded.as_mut().unwrap().treemap_cache = Some(TreemapCache::empty_for_test());
        state.app_item(f, AppItem::ZoomIn);
        let loaded = state.loaded.as_ref().unwrap();
        assert_eq!(loaded.treemap_root, a);
        assert!(loaded.treemap_cache.is_none());
        assert_eq!(loaded.selected, Some(f));
        state.app_item(f, AppItem::ZoomOut);
        assert_eq!(state.loaded.as_ref().unwrap().treemap_root, root);
    }

    #[test]
    fn removing_the_treemap_root_moves_it_to_its_parent() {
        let (mut state, a, _, _) = state_with_file();
        let root = state.loaded.as_ref().unwrap().tree.root();
        state.loaded.as_mut().unwrap().treemap_root = a;
        state.forget_if_gone(a.as_node(), |_| false);
        assert_eq!(state.loaded.as_ref().unwrap().treemap_root, root);
    }

    #[test]
    fn removing_another_item_keeps_the_treemap_root() {
        let (mut state, a, _, g) = state_with_file();
        state.loaded.as_mut().unwrap().treemap_root = a;
        state.forget_if_gone(g, |_| false);
        assert_eq!(state.loaded.as_ref().unwrap().treemap_root, a);
    }

    #[test]
    fn status_follows_the_selection_inside_the_treemap_root() {
        let (state, a, f, g) = state_with_file();
        let tree = &state.loaded.as_ref().unwrap().tree;
        assert_eq!(status_node(tree, Some(f), a), f);
        assert_eq!(status_node(tree, Some(g), a), a.as_node());
        assert_eq!(status_node(tree, None, a), a.as_node());
    }

    #[test]
    fn folder_of_is_the_item_or_its_parent() {
        let (state, a, f, _) = state_with_file();
        let tree = &state.loaded.as_ref().unwrap().tree;
        assert_eq!(tree.folder_of(a.as_node()), a);
        assert_eq!(tree.folder_of(f), a);
        assert_eq!(tree.folder_of(tree.root().as_node()), tree.root());
    }

    #[test]
    fn exists_sees_files_and_misses_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("here.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(exists(&file));
        assert!(exists(dir.path()));
        assert!(!exists(&dir.path().join("gone.txt")));
    }

    #[test]
    fn failed_event_sets_error() {
        let mut state = AppState::new();
        let tx = state.start_detached(ScanTarget::Volume('C'), None);
        tx.send(ScanEvent::Failed("cannot read C:\\".into())).unwrap();
        state.pump();
        assert_eq!(state.error.as_deref(), Some("cannot read C:\\"));
        assert!(state.active.is_none());
    }

    #[test]
    fn skipped_items_are_shown_with_the_tree() {
        let mut loaded = LoadedScan::new(ScanTarget::Volume('C'), tree(), ScanMode::Walk, 3, None, None);
        assert_eq!(skipped_label(&loaded).as_deref(), Some("3 items could not be read"));
        loaded.skipped = 0;
        assert_eq!(skipped_label(&loaded), None);
    }

    #[test]
    fn done_event_records_scan_time() {
        let mut state = AppState::new();
        let tx = state.start_detached(ScanTarget::Volume('C'), None);
        tx.send(ScanEvent::Done { tree: tree(), mode: ScanMode::Mft, skipped: 0 }).unwrap();
        state.pump();
        assert!(state.loaded.as_ref().unwrap().secs.is_some_and(|s| s >= 0.0));
        assert!(status_text(&state).starts_with("Scan complete in "), "{}", status_text(&state));
    }

    #[test]
    fn status_text_follows_the_scan() {
        let mut state = AppState::new();
        assert_eq!(status_text(&state), "");
        let tx = state.start_detached(ScanTarget::Volume('C'), None);
        tx.send(ScanEvent::Progress { files: 12, bytes: 1536 }).unwrap();
        state.pump();
        assert_eq!(status_text(&state), "Scanning: 12 files, 1.5 KB");
        state.active = None;
        state.loaded = Some(LoadedScan::new(ScanTarget::Volume('C'), tree(), ScanMode::Walk, 3, None, None));
        assert_eq!(status_text(&state), "Scan complete (fallback walk); 3 items could not be read");
    }

    #[test]
    fn progress_fraction_compares_bytes_with_used_space() {
        let mut state = AppState::new();
        assert_eq!(progress_fraction(&state), Some(0.0));
        let _tx = state.start_detached(ScanTarget::Volume('C'), None);
        assert_eq!(progress_fraction(&state), None);
        state.active.as_mut().unwrap().disk = Some((1000, 600));
        state.active.as_mut().unwrap().progress = (5, 100);
        assert_eq!(progress_fraction(&state), Some(0.25));
        state.active.as_mut().unwrap().progress = (5, 900);
        assert_eq!(progress_fraction(&state), Some(0.99));
        state.active.as_mut().unwrap().target = ScanTarget::Folder(PathBuf::from(r"C:\x"));
        assert_eq!(progress_fraction(&state), None);
        state.active = None;
        state.loaded = Some(LoadedScan::new(ScanTarget::Volume('C'), tree(), ScanMode::Walk, 0, None, None));
        assert_eq!(progress_fraction(&state), Some(1.0));
    }

    #[test]
    fn selection_status_counts_files_and_both_sizes() {
        let (state, a, f, _) = state_with_file();
        let tree = &state.loaded.as_ref().unwrap().tree;
        assert_eq!(selection_status(tree, tree.root().as_node()), "Selected: C: · 2 files · 17 B allocated (17 B logical)");
        assert_eq!(selection_status(tree, a.as_node()), "Selected: a · 1 files · 10 B allocated (10 B logical)");
        assert_eq!(selection_status(tree, f), "Selected: f.bin · 1 files · 10 B allocated (10 B logical)");
    }

    #[test]
    fn drive_label_puts_the_letter_first_case_insensitively() {
        assert_eq!(drive_label('C', "Local Disk (C:)"), "C: Local Disk");
        assert_eq!(drive_label('c', "Local Disk (C:)"), "C: Local Disk");
        assert_eq!(drive_label('E', "gaems (E:)"), "E: gaems");
        assert_eq!(drive_label('F', ""), "F:");
    }

    #[test]
    fn disk_space_reads_the_temp_volume() {
        let (total, free) = disk_space(&std::env::temp_dir()).unwrap();
        assert!(total > 0 && free <= total);
    }

    #[test]
    fn progress_label_formats_bytes() {
        assert_eq!(progress_label((12, 1536)), "Scanning: 12 files, 1.5 KB");
    }

    #[test]
    fn scan_thread_that_dies_without_a_result_is_an_error() {
        let mut state = AppState::new();
        let tx = state.start_detached(ScanTarget::Volume('C'), None);
        tx.send(ScanEvent::Progress { files: 1, bytes: 1 }).unwrap();
        drop(tx);
        state.pump();
        assert_eq!(state.error.as_deref(), Some("scan stopped unexpectedly"));
        assert!(state.active.is_none());
    }

    #[test]
    fn finished_scan_closing_its_channel_is_not_an_error() {
        let mut state = AppState::new();
        let tx = state.start_detached(ScanTarget::Volume('C'), None);
        tx.send(ScanEvent::Done { tree: tree(), mode: ScanMode::Walk, skipped: 0 }).unwrap();
        drop(tx);
        state.pump();
        assert!(state.error.is_none());
        assert!(state.loaded.is_some());
    }
}
