//! Directory tree pane (top-left), and the Obsidian Studio table primitives shared with the file-type pane.

use crate::app::{counts, has_menu, AppState, SizeMetric};
use crate::model::{NodeId, Tree};
use crate::theme::{palette, swatch};
use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use std::collections::HashSet;

const INDENT: f32 = 16.0;
const ARROW_W: f32 = 16.0;
const ICON_W: f32 = 16.0;
const CELL_PAD: f32 = 8.0;

const COLUMNS: [(&str, f32); 7] = [
    ("FOLDER", 0.0),
    ("SHARE", 96.0),
    ("ALLOCATED", 84.0),
    ("SIZE", 80.0),
    ("FILES", 76.0),
    ("ITEMS", 76.0),
    ("FOLDERS", 76.0),
];
const FOLDER_MIN_W: f32 = 200.0;

enum Click {
    Select { id: NodeId, ctrl: bool, shift: bool },
    RightSelect(NodeId),
    Toggle(NodeId),
    Zoom(NodeId),
    Properties(NodeId),
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState) {
    let Some(loaded) = state.loaded.as_mut() else {
        placeholder(ui, state);
        return;
    };
    if loaded.rows_dirty {
        loaded.visible_rows = filtered_visible_rows(&loaded.tree, &loaded.expanded, &loaded.filter);
        loaded.rows_dirty = false;
    }
    let tree = &loaded.tree;
    let rows = &loaded.visible_rows;
    let selected = loaded.selected;
    let selection = &loaded.selection;
    let expanded = &loaded.expanded;
    let metric = loaded.size_metric;
    let filtering = !loaded.filter.trim().is_empty();
    let row_h = row_height(ui);
    let widths = COLUMNS.map(|(_, w)| w);
    let shown = columns_that_fit(ui.available_width(), &widths, 0, FOLDER_MIN_W);
    let dark = ui.visuals().dark_mode;
    let pal = palette(dark);
    let mods = ui.input(|i| i.modifiers);
    let mut click = None;
    let mut menu = None;

    header(ui, row_h, &COLUMNS[..shown], 0);
    let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
    if loaded.scroll_to_selected {
        loaded.scroll_to_selected = false;
        if let Some(row) = selected.and_then(|id| rows.iter().position(|&(r, _)| r == id)) {
            scroll = scroll.vertical_scroll_offset(row as f32 * row_h);
        }
    }
    scroll.show_rows(ui, row_h, rows.len(), |ui, range| {
        for &(id, depth) in rows.iter().skip(range.start).take(range.len()) {
            let node = tree.node(id);
            let expandable = node.is_dir() && !node.children().is_empty();
            let is_selected = selection.contains(&id) || selected == Some(id);
            let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::click());
            let cells = cells(rect, &widths[..shown], 0);
            let arrow_rect = Rect::from_min_size(
                Pos2::new(cells[0].left() + CELL_PAD + depth as f32 * INDENT, rect.top()),
                Vec2::new(ARROW_W, row_h),
            );
            let painter = ui.painter();

            row_background(ui, rect, is_selected, response.hovered());
            if expandable {
                let tint = if response.hovered() { pal.text } else { pal.muted };
                chevron(painter, arrow_rect, filtering || expanded.contains(&id), tint);
            }
            let mid = rect.center().y;
            let icon = Rect::from_center_size(Pos2::new(arrow_rect.right() + ICON_W / 2.0, mid), Vec2::new(11.0, 9.0));
            let icon_color = match node.ext() {
                Some(ext) => swatch(dark, ext.rank()),
                None => if is_selected { pal.accent } else { pal.muted },
            };
            painter.with_clip_rect(cells[0]).rect_filled(icon, CornerRadius::same(2), icon_color);
            let name_pos = Pos2::new(arrow_rect.right() + ICON_W + 4.0, mid);
            painter
                .with_clip_rect(cells[0])
                .text(name_pos, Align2::LEFT_CENTER, &node.name, FontId::proportional(12.0), pal.text);

            if let Some(&cell) = cells.get(1) {
                let pct = share_percent(tree, id, metric);
                share_bar(ui, painter, cell, pct);
            }
            let right_mono = |i: usize, value: String, color: Color32| {
                if let Some(&cell) = cells.get(i) {
                    mono_text(painter, cell, &value, Align2::RIGHT_CENTER, color);
                }
            };
            let (alloc_color, logical_color) = match metric {
                SizeMetric::Allocated => (pal.text, pal.muted),
                SizeMetric::Logical => (pal.muted, pal.text),
            };
            right_mono(2, format_size(node.size), alloc_color);
            right_mono(3, format_size(node.logical), logical_color);
            if node.is_dir() {
                let (items, files, folders) = counts(tree, id);
                right_mono(4, format_count(files), pal.muted);
                right_mono(5, format_count(items), pal.muted);
                right_mono(6, format_count(folders), pal.muted);
            }

            if response.double_clicked() {
                if mods.alt {
                    click = Some(Click::Properties(id));
                } else if node.is_dir() {
                    click = Some(Click::Zoom(id));
                }
            } else if response.clicked() {
                let on_arrow = expandable
                    && !mods.command
                    && !mods.shift
                    && response.interact_pointer_pos().is_some_and(|p| arrow_rect.contains(p));
                click = Some(if on_arrow {
                    Click::Toggle(id)
                } else {
                    Click::Select { id, ctrl: mods.command, shift: mods.shift }
                });
            }
            if response.secondary_clicked() {
                click = Some(Click::RightSelect(id));
                if has_menu(tree, id) {
                    menu = Some(id);
                }
            }
        }
    });

    let mut open_props: Option<String> = None;
    #[allow(clippy::collapsible_match)]
    match click {
        Some(Click::Select { id, ctrl, shift }) => loaded.click_select(id, ctrl, shift),
        Some(Click::RightSelect(id)) => {
            // Preserve multi-selection when right-clicking an item already in the selection.
            if !loaded.selection.contains(&id) {
                loaded.select_only(id);
            } else {
                loaded.selected = Some(id);
            }
        }
        Some(Click::Toggle(id)) => {
            if !loaded.expanded.remove(&id) {
                loaded.expanded.insert(id);
            }
            loaded.invalidate_rows();
        }
        Some(Click::Zoom(id)) => {
            loaded.select_only(id);
            if let Some(dir) = loaded.tree.as_dir(id) {
                loaded.zoom_to(dir);
            }
        }
        Some(Click::Properties(id)) => {
            loaded.select_only(id);
            if !loaded.tree.is_unaccounted(id) {
                open_props = Some(crate::actions::shell_path(loaded.tree.path(id)));
            }
        }
        None => {}
    }
    if let Some(id) = menu {
        loaded.pending_menu = Some((id, mods.shift));
        ui.ctx().request_repaint();
    }
    if let Some(path) = open_props {
        let hwnd = windows::Win32::Foundation::HWND(state.hwnd as *mut _);
        if let Err(e) = crate::actions::show_properties(hwnd, std::path::Path::new(&path)) {
            state.error = Some(e);
        }
    }
}

fn share_percent(tree: &Tree, id: NodeId, metric: SizeMetric) -> f32 {
    match metric {
        SizeMetric::Allocated => tree.percent_of_parent(id),
        SizeMetric::Logical => {
            let node = tree.node(id);
            let Some(parent) = node.parent else { return 100.0 };
            let total = tree.dir(parent).logical;
            if total == 0 { 0.0 } else { (node.logical as f32 / total as f32) * 100.0 }
        }
    }
}

/// Shown instead of the tree while there is none: scan progress, then any error.
pub(crate) fn placeholder(ui: &mut egui::Ui, state: &AppState) {
    let pal = palette(ui.visuals().dark_mode);
    ui.add_space(16.0);
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        ui.vertical(|ui| {
            if state.active.is_some() {
                ui.colored_label(pal.muted, "Scanning…");
            }
            if let Some(error) = &state.error {
                ui.colored_label(pal.error, error);
            }
        });
    });
}

/// Node and depth for each visible row, in display order.
pub fn visible_rows(tree: &Tree, expanded: &HashSet<NodeId>) -> Vec<(NodeId, usize)> {
    let mut rows = Vec::new();
    let mut stack = vec![(tree.root().as_node(), 0)];
    while let Some((id, depth)) = stack.pop() {
        rows.push((id, depth));
        if expanded.contains(&id) {
            for &child in tree.node(id).children().iter().rev() {
                stack.push((child, depth + 1));
            }
        }
    }
    rows
}

/// Zero-allocation ASCII case-insensitive substring match.
fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    let h = haystack.as_bytes();
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.len() > h.len() {
        return false;
    }
    h.windows(needle_lower.len())
        .any(|w| w.iter().zip(needle_lower).all(|(&a, &b)| a.to_ascii_lowercase() == b))
}

/// Like [`visible_rows`], but when `filter` is non-empty, shows all nodes whose name matches `filter`
/// (case-insensitively) along with their ancestors up to the root, using a single top-down DFS
/// with zero per-node string allocations for ASCII queries.
pub fn filtered_visible_rows(tree: &Tree, expanded: &HashSet<NodeId>, filter: &str) -> Vec<(NodeId, usize)> {
    let trimmed = filter.trim();
    if trimmed.is_empty() {
        return visible_rows(tree, expanded);
    }
    let query_lower = trimmed.to_lowercase();
    let ascii_needle = query_lower.is_ascii().then_some(query_lower.as_bytes());

    // Post-order DFS from root to mark nodes that match or have a matching descendant (never visits detached nodes).
    let mut keep = HashSet::new();
    let root = tree.root().as_node();
    let mut stack: Vec<(NodeId, bool)> = vec![(root, false)];
    while let Some((id, visited)) = stack.pop() {
        if visited {
            let node = tree.node(id);
            let self_match = match ascii_needle {
                Some(needle) => contains_ascii_ci(&node.name, needle),
                None => node.name.to_lowercase().contains(&query_lower),
            };
            if self_match || node.children().iter().any(|c| keep.contains(c)) {
                keep.insert(id);
            }
        } else {
            stack.push((id, true));
            for &child in tree.node(id).children() {
                stack.push((child, false));
            }
        }
    }

    let mut rows = Vec::with_capacity(keep.len());
    if !keep.contains(&root) {
        return rows;
    }
    let mut out_stack = vec![(root, 0usize)];
    while let Some((id, depth)) = out_stack.pop() {
        rows.push((id, depth));
        for &child in tree.node(id).children().iter().rev() {
            if keep.contains(&child) {
                out_stack.push((child, depth + 1));
            }
        }
    }
    rows
}

/// Expands every ancestor of `id`; `id` itself is left as it was.
pub fn ensure_visible(tree: &Tree, expanded: &mut HashSet<NodeId>, id: NodeId) {
    let mut cur = tree.node(id).parent;
    while let Some(parent) = cur {
        expanded.insert(parent.as_node());
        cur = tree.dir(parent).parent;
    }
}

/// Human-readable size with 1024-based units, e.g. `1.5 GB`.
/// Promotes to the next unit whenever one-decimal rounding would reach `1024.0`, so values below 1 TB
/// never display as `"1024.0 KB"`, `"1024.0 MB"`, or `"1024.0 GB"`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 1;
    while unit < UNITS.len() - 1 && (value * 10.0).round() >= 10_240.0 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `n` with thousands separators, e.g. `2,541,851`.
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub(crate) fn row_height(ui: &mut egui::Ui) -> f32 {
    ui.spacing_mut().item_spacing.y = 0.0;
    26.0
}

pub(crate) fn columns_that_fit(available: f32, widths: &[f32], flex: usize, flex_min: f32) -> usize {
    assert!(flex < widths.len(), "flex column {flex} out of bounds for {} columns", widths.len());
    let mut fixed: f32 = widths[..flex].iter().sum();
    let mut shown = flex + 1;
    for &w in &widths[flex + 1..] {
        if fixed + w + flex_min > available {
            break;
        }
        fixed += w;
        shown += 1;
    }
    shown
}

/// Splits `row` into one cell per width; column `flex` takes whatever the other widths leave.
/// Every returned cell stays strictly within `[row.left(), row.right()]`.
pub(crate) fn cells(row: Rect, widths: &[f32], flex: usize) -> Vec<Rect> {
    let fixed: f32 = widths.iter().enumerate().filter(|&(i, _)| i != flex).map(|(_, w)| w).sum();
    let mut x = row.left();
    widths
        .iter()
        .enumerate()
        .map(|(i, &w)| {
            let w = if i == flex { (row.width() - fixed).max(0.0) } else { w };
            let right = (x + w).min(row.right());
            let cell = Rect::from_min_max(Pos2::new(x, row.top()), Pos2::new(right, row.bottom()));
            x = right;
            cell
        })
        .collect()
}

pub(crate) fn header(ui: &mut egui::Ui, row_h: f32, columns: &[(&str, f32)], flex: usize) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::hover());
    let widths: Vec<f32> = columns.iter().map(|&(_, w)| w).collect();
    let pal = palette(ui.visuals().dark_mode);
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, pal.header_bg);
    for (i, (cell, (title, _))) in cells(rect, &widths, flex).iter().zip(columns).enumerate() {
        let (x, align) = if i > flex {
            (cell.right() - CELL_PAD, Align2::RIGHT_CENTER)
        } else {
            (cell.left() + CELL_PAD, Align2::LEFT_CENTER)
        };
        painter
            .with_clip_rect(*cell)
            .text(Pos2::new(x, cell.center().y), align, title, FontId::proportional(10.0), pal.header);
    }
    painter.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, pal.separator));
}

pub(crate) fn row_background(ui: &egui::Ui, row: Rect, selected: bool, hovered: bool) {
    let pal = palette(ui.visuals().dark_mode);
    let painter = ui.painter();
    if selected {
        painter.rect_filled(row, 0.0, pal.selected);
    } else if hovered {
        painter.rect_filled(row, 0.0, pal.hover);
    }
    painter.hline(row.x_range(), row.bottom() - 0.5, Stroke::new(1.0, pal.rule));
}

pub(crate) fn text(painter: &egui::Painter, cell: Rect, s: &str, align: Align2, color: Color32) {
    let x = if align == Align2::RIGHT_CENTER { cell.right() - CELL_PAD } else { cell.left() + CELL_PAD };
    painter
        .with_clip_rect(cell)
        .text(Pos2::new(x, cell.center().y), align, s, FontId::proportional(11.5), color);
}

pub(crate) fn mono_text(painter: &egui::Painter, cell: Rect, s: &str, align: Align2, color: Color32) {
    let x = if align == Align2::RIGHT_CENTER { cell.right() - CELL_PAD } else { cell.left() + CELL_PAD };
    painter
        .with_clip_rect(cell)
        .text(Pos2::new(x, cell.center().y), align, s, FontId::monospace(11.0), color);
}

pub(crate) fn share_bar(ui: &egui::Ui, painter: &egui::Painter, cell: Rect, percent: f32) {
    let pal = palette(ui.visuals().dark_mode);
    let track = Rect::from_min_size(
        Pos2::new(cell.left() + CELL_PAD, cell.center().y - 2.0),
        Vec2::new((cell.width() - 2.0 * CELL_PAD).max(0.0), 4.0),
    );
    painter.rect_filled(track, CornerRadius::same(2), pal.bar_track);
    let filled = (percent / 100.0).clamp(0.0, 1.0);
    let w = track.width() * filled;
    if w > 0.0 {
        painter.rect_filled(Rect::from_min_size(track.min, Vec2::new(w, 4.0)), CornerRadius::same(2), pal.bar);
    }
}

pub(crate) fn chevron_arms(r: Rect, open: bool) -> [[Pos2; 2]; 2] {
    const H: f32 = 3.5;
    let c = r.center();
    if open {
        [
            [c + Vec2::new(-H, -H / 2.0), c + Vec2::new(0.0, H / 2.0)],
            [c + Vec2::new(0.0, H / 2.0), c + Vec2::new(H, -H / 2.0)],
        ]
    } else {
        [
            [c + Vec2::new(-H / 2.0, -H), c + Vec2::new(H / 2.0, 0.0)],
            [c + Vec2::new(H / 2.0, 0.0), c + Vec2::new(-H / 2.0, H)],
        ]
    }
}

fn chevron(painter: &egui::Painter, r: Rect, open: bool, color: Color32) {
    for [a, b] in chevron_arms(r, open) {
        painter.line_segment([a, b], Stroke::new(1.4, color));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DirId, TreeBuilder};

    fn sample() -> (Tree, DirId, DirId, NodeId, NodeId) {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let a = b.add_dir(root, "a");
        let sub = b.add_dir(a, "sub");
        let f = b.add_file(sub, "f.bin", 100, 100);
        let g = b.add_file(root, "g.bin", 7, 7);
        (b.finish(), a, sub, f, g)
    }

    #[test]
    fn visible_rows_respects_expansion_and_depth() {
        let (t, a, sub, f, g) = sample();
        let r = t.root().as_node();

        assert_eq!(visible_rows(&t, &HashSet::new()), vec![(r, 0)]);
        assert_eq!(visible_rows(&t, &HashSet::from([r])), vec![(r, 0), (a.as_node(), 1), (g, 1)]);
        assert_eq!(
            visible_rows(&t, &HashSet::from([r, a.as_node()])),
            vec![(r, 0), (a.as_node(), 1), (sub.as_node(), 2), (g, 1)]
        );
        assert_eq!(
            visible_rows(&t, &HashSet::from([r, a.as_node(), sub.as_node()])),
            vec![(r, 0), (a.as_node(), 1), (sub.as_node(), 2), (f, 3), (g, 1)]
        );
    }

    #[test]
    fn filtered_visible_rows_shows_matches_and_ancestors() {
        let (t, a, sub, f, _) = sample();
        let r = t.root().as_node();
        assert_eq!(
            filtered_visible_rows(&t, &HashSet::new(), "F.BIN"),
            vec![(r, 0), (a.as_node(), 1), (sub.as_node(), 2), (f, 3)]
        );
        assert!(filtered_visible_rows(&t, &HashSet::new(), "nonexistent").is_empty());
    }

    #[test]
    fn ensure_visible_expands_all_ancestors() {
        let (t, a, sub, f, _) = sample();
        let mut expanded = HashSet::new();

        ensure_visible(&t, &mut expanded, f);

        assert_eq!(expanded, HashSet::from([t.root().as_node(), a.as_node(), sub.as_node()]));
    }

    #[test]
    fn deep_chain_visible_rows_does_not_overflow() {
        let mut b = TreeBuilder::new("root");
        let mut parent = b.root();
        for i in 0..1000 {
            parent = b.add_dir(parent, &format!("d{i}"));
        }
        b.add_file(parent, "leaf.txt", 1, 1);
        let t = b.finish();
        let all: HashSet<NodeId> = t.ids().collect();

        let rows = visible_rows(&t, &all);

        assert_eq!(rows.len(), 1002);
        assert_eq!(rows.last().unwrap().1, 1001);
    }

    #[test]
    fn format_count_groups_thousands() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "1,000");
        assert_eq!(format_count(2_541_851), "2,541,851");
        assert_eq!(format_count(u64::from(u32::MAX)), "4,294,967,295");
    }

    #[test]
    fn cells_give_the_flex_column_the_rest_and_never_overflow_row() {
        let row = Rect::from_min_size(Pos2::new(10.0, 0.0), Vec2::new(300.0, 20.0));
        let c = cells(row, &[0.0, 100.0, 50.0], 0);
        assert_eq!((c[0].left(), c[0].width()), (10.0, 150.0));
        assert_eq!((c[1].left(), c[1].width()), (160.0, 100.0));
        assert_eq!((c[2].left(), c[2].right()), (260.0, 310.0));
        let c = cells(row, &[20.0, 0.0, 50.0], 1);
        assert_eq!((c[1].left(), c[1].width()), (30.0, 230.0));
        let c = cells(row, &[0.0, 400.0], 0);
        assert_eq!(c[0].width(), 0.0);
        assert!(c.iter().all(|cell| cell.right() <= row.right()));
    }

    #[test]
    fn columns_drop_from_the_right_as_the_pane_narrows() {
        let widths = COLUMNS.map(|(_, w)| w);
        assert_eq!(columns_that_fit(1400.0 - 420.0 - 16.0, &widths, 0, FOLDER_MIN_W), 7);
        assert_eq!(columns_that_fit(1100.0 - 420.0 - 16.0, &widths, 0, FOLDER_MIN_W), 6);
        assert_eq!(columns_that_fit(300.0, &widths, 0, FOLDER_MIN_W), 2);
        assert_eq!(columns_that_fit(150.0, &widths, 0, FOLDER_MIN_W), 1);
    }

    #[test]
    fn chevron_points_down_when_open_and_right_when_closed() {
        let r = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(16.0, 22.0));
        let c = r.center();
        let [down_a, down_b] = chevron_arms(r, true);
        assert_eq!(down_a[1], down_b[0]);
        assert!(down_b[0].y > c.y);
        assert!(down_a[0].y < c.y && down_a[0].x < c.x && down_b[1].x > c.x);
        let [right_a, right_b] = chevron_arms(r, false);
        assert_eq!(right_a[1], right_b[0]);
        assert!(right_b[0].x > c.x);
        assert!(right_a[0].x < c.x && right_b[1].x < c.x);
    }

    #[test]
    fn chevron_stays_inside_its_hit_target() {
        let r = Rect::from_min_size(Pos2::ZERO, Vec2::new(16.0, 16.0));
        for open in [false, true] {
            for [a, b] in chevron_arms(r, open) {
                for p in [a, b] {
                    assert!(r.contains(p), "{p:?} outside {r:?}");
                }
            }
        }
    }

    #[test]
    fn format_size_units_and_boundary_promotion() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1024 * 1024 - 1), "1.0 MB");
        assert_eq!(format_size(1024u64.pow(3) - 1), "1.0 GB");
        assert_eq!(format_size(1024u64.pow(4) - 1), "1.0 TB");
        assert_eq!(format_size(1536 * 1024 * 1024), "1.5 GB");
        assert_eq!(format_size(1024u64.pow(4)), "1.0 TB");
        assert_eq!(format_size(1024u64.pow(5)), "1024.0 TB");
    }
}
