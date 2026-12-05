//! Treemap pane (bottom): cushion-shaded squarified treemap with extension isolation and in-block labels.

use crate::app::{has_menu, AppState};
use crate::model::{DirId, NodeId, Tree};
use crate::theme::{mix, palette, swatch};
use crate::treemap;
use crate::ui_tree::{ensure_visible, format_size, placeholder};
use eframe::egui::epaint::Vertex;
use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{self, Color32, FontId, Mesh, Pos2, Sense, Shape, Vec2};
use std::sync::Arc;

/// Above this many selected blocks the outline is one bounding box, so a huge selection costs no more than a small one.
const HIGHLIGHT_LIMIT: usize = 2000;
const OUTLINE_W: f32 = 2.0;
/// Pixels between neighbouring blocks, left unpainted so the canvas shows through.
/// Strictly smaller than `treemap::MIN_DRAWN` (3), so every laid-out rect has at least 1×1 painted pixels.
const GAP: u32 = 2;
/// Space left and right of a folder label, and the narrowest label worth drawing, in points.
const LABEL_PAD: f32 = 4.0;
const LABEL_MIN_W: f32 = 16.0;
/// Minimum file block size (in points) to render an inline file name / size label.
const BLOCK_LABEL_MIN_W: f32 = 58.0;
const BLOCK_LABEL_MIN_H: f32 = 24.0;
const BLOCK_SIZE_MIN_H: f32 = 38.0;
/// Height of the name strip at the top of a large folder, in points.
const HEADER_H: f32 = 15.0;

const _: () = assert!(treemap::MIN_DRAWN > GAP, "MIN_DRAWN must exceed GAP so drawn blocks are never invisible");

/// Pre-shaped label cached in [`TreemapCache`] so per-frame painting performs zero text shaping.
pub struct CachedLabel {
    pos: Pos2,
    clip: egui::Rect,
    galley: Arc<egui::Galley>,
    color: Color32,
    shadow: Option<Color32>,
}

/// Layout of the pane at one physical pixel size. Both `bounds` and the cache key use the exact same `(u32, u32)`
/// dimensions so `needs_relayout` can never disagree with `TreemapCache::new`.
pub struct TreemapCache {
    /// Pane size in whole physical pixels.
    pub size: (u32, u32),
    pub blocks: Vec<(NodeId, treemap::Rect)>,
    /// Every folder laid out, each before its subfolders; large ones have a name strip at the top.
    pub dirs: Vec<(DirId, treemap::Rect)>,
    pub mesh: Arc<Mesh>,
    pub origin: Pos2,
    pub highlight_rev: u64,
    pub highlight: Arc<Mesh>,
    /// The look the mesh was coloured for; a change of app mode lays the pane out again.
    pub dark: bool,
    /// Extension rank isolated in `mesh`, if any.
    pub highlighted_ext: Option<u16>,
    /// Cached folder & file labels, rebuilt only when layout, theme, or `highlighted_ext` changes.
    labels: Option<Vec<CachedLabel>>,
}

impl TreemapCache {
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self {
            size: (1, 1),
            blocks: Vec::new(),
            dirs: Vec::new(),
            mesh: Arc::new(Mesh::default()),
            origin: Pos2::ZERO,
            highlight_rev: u64::MAX,
            highlight: Arc::new(Mesh::default()),
            dark: false,
            highlighted_ext: None,
            labels: None,
        }
    }

    /// Lays out the folder `root` and below it; `size` in whole physical pixels, `ppp` pixels per point.
    fn new(
        tree: &Tree,
        root: DirId,
        size: (u32, u32),
        ppp: f32,
        dark: bool,
        highlighted_ext: Option<u16>,
    ) -> Self {
        let bounds = treemap::Rect { x: 0, y: 0, w: size.0, h: size.1 };
        let (blocks, dirs) = treemap::layout_with_headers(tree, root, bounds, header_px(ppp));
        let mesh = build_mesh(tree, &bounds, &dirs, &blocks, Pos2::ZERO, ppp, dark, highlighted_ext);
        Self {
            size,
            blocks,
            dirs,
            mesh: Arc::new(mesh),
            origin: Pos2::ZERO,
            highlight_rev: u64::MAX,
            highlight: Arc::new(Mesh::default()),
            dark,
            highlighted_ext,
            labels: None,
        }
    }

    /// Rebuilds only the vertex colours when `highlighted_ext` changes (no layout recomputation).
    fn recolor(&mut self, tree: &Tree, ppp: f32, highlighted_ext: Option<u16>) {
        let bounds = treemap::Rect { x: 0, y: 0, w: self.size.0, h: self.size.1 };
        let mesh = build_mesh(tree, &bounds, &self.dirs, &self.blocks, self.origin, ppp, self.dark, highlighted_ext);
        self.mesh = Arc::new(mesh);
        self.highlighted_ext = highlighted_ext;
        self.labels = None;
    }

    /// Moves meshes and cached labels to `origin`. Costs a pass only when the pane has moved.
    fn place(&mut self, origin: Pos2) {
        if origin != self.origin {
            let delta = origin - self.origin;
            Arc::make_mut(&mut self.mesh).translate(delta);
            Arc::make_mut(&mut self.highlight).translate(delta);
            if let Some(labels) = &mut self.labels {
                for l in labels {
                    l.pos += delta;
                    l.clip = l.clip.translate(delta);
                }
            }
            self.origin = origin;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_mesh(
    tree: &Tree,
    bounds: &treemap::Rect,
    dirs: &[(DirId, treemap::Rect)],
    blocks: &[(NodeId, treemap::Rect)],
    origin: Pos2,
    ppp: f32,
    dark: bool,
    highlighted_ext: Option<u16>,
) -> Mesh {
    let p = palette(dark);
    let mut mesh = Mesh::default();
    mesh.add_colored_rect(to_egui(bounds, origin, ppp), p.tm_bg);
    for (_, d) in dirs {
        let r = to_egui(&inner(d), origin, ppp);
        mesh.add_colored_rect(r, p.tm_folder);
    }
    for &(id, b) in blocks {
        let rank = tree.node(id).ext().map(|e| e.rank());
        let base = rank.map_or(p.neutral, |r| swatch(dark, r));
        let color = match highlighted_ext {
            Some(target) if rank != Some(target) => mix(base, p.tm_bg, 0.72),
            _ => base,
        };
        add_cushion_rect(&mut mesh, to_egui(&inner(&b), origin, ppp), color);
    }
    mesh
}

/// Appends a single quad with a subtle cushion gradient (top-left highlight, bottom-right depth).
fn add_cushion_rect(mesh: &mut Mesh, rect: egui::Rect, base: Color32) {
    let tl = mix(base, Color32::WHITE, 0.16);
    let tr = base;
    let bl = base;
    let br = mix(base, Color32::BLACK, 0.22);
    let idx = mesh.vertices.len() as u32;
    let uv = egui::epaint::WHITE_UV;
    mesh.vertices.extend_from_slice(&[
        Vertex { pos: rect.left_top(), uv, color: tl },
        Vertex { pos: rect.right_top(), uv, color: tr },
        Vertex { pos: rect.right_bottom(), uv, color: br },
        Vertex { pos: rect.left_bottom(), uv, color: bl },
    ]);
    mesh.indices.extend_from_slice(&[idx, idx + 1, idx + 2, idx, idx + 2, idx + 3]);
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState) {
    let Some(loaded) = state.loaded.as_mut() else {
        placeholder(ui, state);
        return;
    };
    let root = loaded.treemap_root;
    let dark = ui.visuals().dark_mode;
    let pal = palette(dark);
    let avail = ui.available_size();
    let (response, painter) = ui.allocate_painter(avail, Sense::click());
    let origin = response.rect.min;
    let ppp = ui.ctx().pixels_per_point();

    let size = pixel_size(avail, ppp);
    if needs_relayout(loaded.treemap_cache.as_ref().map(|c| c.size), size)
        || loaded.treemap_cache.as_ref().is_some_and(|c| c.dark != dark)
    {
        loaded.treemap_cache = None;
    }
    let tree = &loaded.tree;
    let highlighted_ext = loaded.highlighted_ext;
    let selection_rev = loaded.selection_rev;
    let cache = loaded
        .treemap_cache
        .get_or_insert_with(|| TreemapCache::new(tree, root, size, ppp, dark, highlighted_ext));
    cache.place(origin);
    if cache.highlighted_ext != highlighted_ext {
        cache.recolor(tree, ppp, highlighted_ext);
    }
    if cache.highlight_rev != selection_rev {
        let mut rects = Vec::new();
        let selected_ids: Vec<NodeId> = if !loaded.selection.is_empty() {
            loaded.selection.iter().copied().collect()
        } else {
            loaded.selected.into_iter().collect()
        };
        for id in selected_ids {
            match cache.dirs.iter().find(|&&(d, _)| d.as_node() == id) {
                Some(&(_, r)) => rects.push(r),
                None => rects.extend(blocks_under(tree, &cache.blocks, id)),
            }
        }
        cache.highlight = Arc::new(outline_mesh(&highlight_outline_rects(&rects), origin, ppp, pal.text));
        cache.highlight_rev = selection_rev;
    }

    painter.add(Shape::Mesh(Arc::clone(&cache.mesh)));

    // Subtle 1px borders on headed folders.
    let header = header_px(ppp);
    for &(_, d) in cache.dirs.iter().filter(|&&(_, d)| treemap::has_header(d, header)) {
        let folder_rect = to_egui(&inner(&d), origin, ppp);
        painter.rect_stroke(folder_rect, 0.0, egui::Stroke::new(1.0, pal.tm_folder_border), egui::StrokeKind::Inside);
    }

    // Build shaped labels once per layout/theme/isolation state, then paint from cache with zero text shaping.
    let labels = cache.labels.get_or_insert_with(|| {
        let mut out = Vec::new();
        for &(id, d) in cache.dirs.iter().filter(|&&(_, d)| treemap::has_header(d, header)) {
            let node = tree.dir(id);
            let strip = to_egui(&treemap::Rect { h: header, ..inner(&d) }, origin, ppp);
            let text_w = strip.width() - LABEL_PAD * 2.0;
            if text_w < LABEL_MIN_W {
                continue;
            }
            let text = format!("{} ({})", node.name, format_size(node.size));
            let mut job = LayoutJob::simple_singleline(text, FontId::proportional(10.5), pal.muted);
            job.wrap = TextWrapping::truncate_at_width(text_w);
            let galley = painter.layout_job(job);
            let pos = Pos2::new(strip.left() + LABEL_PAD, strip.center().y - galley.size().y / 2.0);
            out.push(CachedLabel { pos, clip: strip, galley, color: pal.muted, shadow: None });
        }
        let shadow = Color32::from_black_alpha(120);
        let label_fg = Color32::from_white_alpha(238);
        let sub_fg = Color32::from_white_alpha(190);
        for &(id, b) in &cache.blocks {
            let rect = to_egui(&inner(&b), origin, ppp);
            if rect.width() < BLOCK_LABEL_MIN_W || rect.height() < BLOCK_LABEL_MIN_H {
                continue;
            }
            let node = tree.node(id);
            let rank = node.ext().map(|e| e.rank());
            if highlighted_ext.is_some() && rank != highlighted_ext {
                continue;
            }
            let text_w = rect.width() - LABEL_PAD * 2.0;
            let mut name_job = LayoutJob::simple_singleline(node.name.clone(), FontId::proportional(10.5), label_fg);
            name_job.wrap = TextWrapping::truncate_at_width(text_w);
            let name_galley = painter.layout_job(name_job);
            out.push(CachedLabel {
                pos: Pos2::new(rect.left() + LABEL_PAD, rect.top() + 3.0),
                clip: rect,
                galley: name_galley,
                color: label_fg,
                shadow: Some(shadow),
            });
            if rect.height() >= BLOCK_SIZE_MIN_H {
                let mut size_job = LayoutJob::simple_singleline(format_size(node.size), FontId::monospace(9.5), sub_fg);
                size_job.wrap = TextWrapping::truncate_at_width(text_w);
                let size_galley = painter.layout_job(size_job);
                out.push(CachedLabel {
                    pos: Pos2::new(rect.left() + LABEL_PAD, rect.top() + 17.0),
                    clip: rect,
                    galley: size_galley,
                    color: sub_fg,
                    shadow: Some(shadow),
                });
            }
        }
        out
    });
    for label in labels.iter() {
        let clip = label.clip.intersect(response.rect);
        if let Some(sh) = label.shadow {
            painter.with_clip_rect(clip).galley(label.pos + Vec2::new(0.0, 1.0), Arc::clone(&label.galley), sh);
        }
        painter.with_clip_rect(clip).galley(label.pos, Arc::clone(&label.galley), label.color);
    }

    painter.add(Shape::Mesh(Arc::clone(&cache.highlight)));

    let hit = |pos: Pos2| {
        let (x, y) = to_pixels(pos, origin, ppp);
        hit_test(&cache.blocks, x, y).or_else(|| hit_test(cache.dirs.iter().rev(), x, y).map(DirId::as_node))
    };
    let mods = ui.input(|i| i.modifiers);
    let mut zoom_dir: Option<DirId> = None;
    let mut clicked_id: Option<(NodeId, bool)> = None;
    let mut open_props: Option<String> = None;
    if response.double_clicked() {
        if let Some(id) = response.interact_pointer_pos().and_then(hit) {
            if mods.alt && !tree.is_unaccounted(id) {
                open_props = Some(crate::actions::shell_path(tree.path(id)));
            } else {
                zoom_dir = Some(tree.folder_of(id));
            }
        }
    } else if response.clicked() || response.secondary_clicked() {
        if let Some(id) = response.interact_pointer_pos().and_then(hit) {
            clicked_id = Some((id, response.secondary_clicked()));
        }
    }
    if let Some(id) = response.hover_pos().and_then(hit) {
        let node = tree.node(id);
        response.on_hover_ui_at_pointer(|ui| {
            ui.label(egui::RichText::new(tree.path(id)).font(FontId::monospace(11.0)).color(pal.text));
            ui.horizontal(|ui| {
                ui.strong(format_size(node.size));
                ui.colored_label(pal.muted, format!("allocated · {} logical", format_size(node.logical)));
            });
        });
    }
    if let Some((id, is_secondary)) = clicked_id {
        ensure_visible(&loaded.tree, &mut loaded.expanded, id);
        loaded.rows_dirty = true;
        if is_secondary {
            if !loaded.selection.contains(&id) {
                loaded.select_only(id);
            } else {
                loaded.selected = Some(id);
            }
            if has_menu(&loaded.tree, id) {
                loaded.pending_menu = Some((id, mods.shift));
            }
        } else {
            loaded.click_select(id, mods.command, mods.shift);
        }
        loaded.scroll_to_selected = true;
        ui.ctx().request_repaint();
    }
    if let Some(dir) = zoom_dir {
        loaded.zoom_to(dir);
    }
    if let Some(path) = open_props {
        let hwnd = windows::Win32::Foundation::HWND(state.hwnd as *mut _);
        if let Err(e) = crate::actions::show_properties(hwnd, std::path::Path::new(&path)) {
            state.error = Some(e);
        }
    }
}

/// Converts logical available size and scale factor into whole physical pixel bounds.
pub fn pixel_size(size: Vec2, ppp: f32) -> (u32, u32) {
    ((size.x * ppp).floor().max(0.0) as u32, (size.y * ppp).floor().max(0.0) as u32)
}

/// True when the pane must be laid out again. Exact match against the cached integer pixel bounds.
pub fn needs_relayout(old: Option<(u32, u32)>, new: (u32, u32)) -> bool {
    old != Some(new)
}

/// The outline rects to draw: the rects themselves up to `HIGHLIGHT_LIMIT`, past it one box around all of them.
pub fn highlight_outline_rects(rects: &[treemap::Rect]) -> Vec<treemap::Rect> {
    if rects.len() <= HIGHLIGHT_LIMIT {
        return rects.to_vec();
    }
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for r in rects {
        x0 = x0.min(r.x);
        y0 = y0.min(r.y);
        x1 = x1.max(r.right());
        y1 = y1.max(r.bottom());
    }
    vec![treemap::Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }]
}

fn header_px(ppp: f32) -> u32 {
    (HEADER_H * ppp).round().max(0.0) as u32
}

fn inner(r: &treemap::Rect) -> treemap::Rect {
    treemap::Rect { w: r.w - GAP, h: r.h - GAP, ..*r }
}

fn to_egui(r: &treemap::Rect, origin: Pos2, ppp: f32) -> egui::Rect {
    egui::Rect::from_min_size(
        origin + Vec2::new(r.x as f32, r.y as f32) / ppp,
        Vec2::new(r.w as f32, r.h as f32) / ppp,
    )
}

fn to_pixels(pos: Pos2, origin: Pos2, ppp: f32) -> (f32, f32) {
    ((pos.x - origin.x) * ppp + 0.5, (pos.y - origin.y) * ppp + 0.5)
}

fn outline_mesh(rects: &[treemap::Rect], origin: Pos2, ppp: f32, color: Color32) -> Mesh {
    let mut mesh = Mesh::default();
    for r in rects {
        let egui::Rect { min, max } = to_egui(r, origin, ppp);
        let tx = OUTLINE_W.min(max.x - min.x);
        let ty = OUTLINE_W.min(max.y - min.y);
        for edge in [
            egui::Rect::from_min_max(min, Pos2::new(max.x, min.y + ty)),
            egui::Rect::from_min_max(Pos2::new(min.x, max.y - ty), max),
            egui::Rect::from_min_max(min, Pos2::new(min.x + tx, max.y)),
            egui::Rect::from_min_max(Pos2::new(max.x - tx, min.y), max),
        ] {
            mesh.add_colored_rect(edge, color);
        }
    }
    mesh
}

pub fn hit_test<'a, I: Copy + 'a>(
    blocks: impl IntoIterator<Item = &'a (I, treemap::Rect)>,
    x: f32,
    y: f32,
) -> Option<I> {
    blocks
        .into_iter()
        .find(|(_, r)| x >= r.x as f32 && x < r.right() as f32 && y >= r.y as f32 && y < r.bottom() as f32)
        .map(|(id, _)| *id)
}

pub fn blocks_under(tree: &Tree, blocks: &[(NodeId, treemap::Rect)], id: NodeId) -> Vec<treemap::Rect> {
    blocks
        .iter()
        .filter(|(block, _)| is_within(tree, *block, id))
        .map(|(_, r)| *r)
        .collect()
}

pub(crate) fn is_within(tree: &Tree, mut node: NodeId, ancestor: NodeId) -> bool {
    loop {
        if node == ancestor {
            return true;
        }
        match tree.node(node).parent {
            Some(parent) => node = parent.as_node(),
            None => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TreeBuilder;

    fn block(x: u32, y: u32, w: u32, h: u32) -> treemap::Rect {
        treemap::Rect { x, y, w, h }
    }

    #[test]
    fn hit_test_finds_block_and_misses_gap() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let f1 = b.add_file(root, "f1", 1, 1);
        let f2 = b.add_file(root, "f2", 1, 1);
        let blocks = [(f1, block(0, 0, 50, 100)), (f2, block(50, 0, 50, 50))];
        assert_eq!(hit_test(&blocks, 10.0, 10.0), Some(f1));
        assert_eq!(hit_test(&blocks, 50.0, 10.0), Some(f2));
        assert_eq!(hit_test(&blocks, 60.0, 80.0), None);
        assert_eq!(hit_test(&blocks, 120.0, 10.0), None);
    }

    #[test]
    fn a_click_inside_a_drawn_block_hits_that_block_at_any_scale() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let f1 = b.add_file(root, "f1", 1, 1);
        let f2 = b.add_file(root, "f2", 1, 1);
        let blocks = [(f1, block(0, 0, 5, 4)), (f2, block(5, 0, 3, 4))];
        let origin = Pos2::new(10.3, 20.7);
        for ppp in [1.0, 1.25, 1.5, 2.0] {
            for &(id, r) in &blocks {
                let drawn = to_egui(&inner(&r), origin, ppp);
                for pos in [drawn.min, drawn.center(), drawn.max - Vec2::splat(0.01)] {
                    let (x, y) = to_pixels(pos, origin, ppp);
                    assert_eq!(hit_test(&blocks, x, y), Some(id), "ppp {ppp}, {pos:?}");
                }
            }
        }
    }

    #[test]
    fn blocks_under_directory_returns_descendant_blocks() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let dir = b.add_dir(root, "dir");
        let f1 = b.add_file(dir, "f1.bin", 10, 10);
        let f2 = b.add_file(dir, "f2.bin", 10, 10);
        let g = b.add_file(root, "g.bin", 10, 10);
        let tree = b.finish();
        let (r1, r2, r3) = (block(0, 0, 3, 3), block(3, 0, 3, 3), block(6, 0, 3, 3));
        let blocks = [(f1, r1), (f2, r2), (g, r3)];
        assert_eq!(blocks_under(&tree, &blocks, dir.as_node()), vec![r1, r2]);
        assert_eq!(blocks_under(&tree, &blocks, tree.root().as_node()), vec![r1, r2, r3]);
    }

    #[test]
    fn blocks_under_file_returns_its_block() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let g = b.add_file(root, "g.bin", 10, 10);
        let other = b.add_file(root, "o.bin", 10, 10);
        let tree = b.finish();
        let blocks = [(g, block(0, 0, 3, 3)), (other, block(3, 0, 3, 3))];
        assert_eq!(blocks_under(&tree, &blocks, g), vec![block(0, 0, 3, 3)]);
    }

    #[test]
    fn pixel_size_and_needs_relayout_agree_exactly() {
        assert_eq!(pixel_size(Vec2::new(100.4, 50.9), 1.0), (100, 50));
        assert_eq!(pixel_size(Vec2::new(100.6, 50.1), 1.0), (100, 50));
        assert!(!needs_relayout(Some((100, 50)), (100, 50)));
        assert!(needs_relayout(None, (100, 50)));
        assert!(needs_relayout(Some((100, 50)), (99, 50)));
        assert!(needs_relayout(Some((100, 50)), (100, 51)));
    }

    #[test]
    fn outline_mesh_stays_inside_small_rects_at_high_dpi() {
        let r = block(10, 20, 3, 3);
        let origin = Pos2::new(5.0, 7.0);
        let ppp = 2.0;
        let target = to_egui(&r, origin, ppp);
        let mesh = outline_mesh(&[r], origin, ppp, Color32::WHITE);
        for v in &mesh.vertices {
            assert!(
                v.pos.x >= target.min.x - 1e-5
                    && v.pos.x <= target.max.x + 1e-5
                    && v.pos.y >= target.min.y - 1e-5
                    && v.pos.y <= target.max.y + 1e-5,
                "outline vertex {:?} escaped {:?}",
                v.pos,
                target
            );
        }
    }

    #[test]
    fn cushion_rect_emits_shaded_quad() {
        let mut mesh = Mesh::default();
        add_cushion_rect(&mut mesh, egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(20.0, 20.0)), Color32::from_rgb(91, 140, 255));
        assert_eq!(mesh.vertices.len(), 4);
        assert_eq!(mesh.indices.len(), 6);
        // Top-left is brighter than bottom-right.
        assert!(mesh.vertices[0].color.r() > mesh.vertices[2].color.r());
    }

    #[test]
    fn few_highlights_stay_individual() {
        let rects = [block(0, 0, 3, 3), block(5, 5, 4, 4)];
        assert_eq!(highlight_outline_rects(&rects), rects.to_vec());
    }

    #[test]
    fn many_highlights_collapse_to_bounding_box() {
        let rects: Vec<treemap::Rect> = (0..2001).map(|i| block(i, 0, 1, 1)).collect();
        assert_eq!(highlight_outline_rects(&rects), vec![block(0, 0, 2001, 1)]);
    }
}
