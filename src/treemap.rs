//! Squarified treemap layout (Bruls, Huizing, van Wijk 2000) over the scan tree.
//!
//! All layout coordinates are whole non-negative physical pixels (`u32`), eliminating
//! sub-pixel, negative, NaN, and infinity states at the type level.

use crate::model::{DirId, NodeId, Tree};

/// Whole-pixel rectangle in non-negative physical pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    #[inline]
    pub const fn right(self) -> u32 {
        self.x + self.w
    }

    #[inline]
    pub const fn bottom(self) -> u32 {
        self.y + self.h
    }

    #[inline]
    pub const fn area(self) -> u64 {
        self.w as u64 * self.h as u64
    }
}

/// File blocks with the rect each is drawn in.
pub type BlockRects = Vec<(NodeId, Rect)>;
/// Directories with the rect each is laid out in.
pub type DirRects = Vec<(DirId, Rect)>;

/// Narrowest folder rect that gets a header strip.
const MIN_HEADER_W: u32 = 40;
/// Rects narrower or lower than this many pixels are not laid out: their area shows as their folder's background.
/// Strictly greater than `ui_treemap::GAP` (2 px), so every drawn block has at least 1×1 painted pixels.
pub const MIN_DRAWN: u32 = 3;

/// Returns one rect per drawn file block. Directories are subdivided by size and never drawn.
pub fn layout(tree: &Tree, root: DirId, bounds: Rect) -> BlockRects {
    layout_with_headers(tree, root, bounds, 0).0
}

/// Like [`layout`], but a folder rect at least `MIN_HEADER_W` wide and three headers high keeps a `header`-high strip
/// at its top for its name and its children fill the rest ([`content_rect`]). Returns the file blocks and every
/// folder laid out (the root first, each folder before its subfolders). A `header` of 0 gives no strips.
///
/// Every emitted rect is on whole pixels, lies inside its folder's content rect, has `w >= MIN_DRAWN` and
/// `h >= MIN_DRAWN`, and the children of a folder tile that rect with shared edges, no gaps and no overlaps.
pub fn layout_with_headers(tree: &Tree, root: DirId, bounds: Rect, header: u32) -> (BlockRects, DirRects) {
    let mut out = Vec::new();
    let mut dirs = Vec::new();
    // Explicit stack instead of recursion, so deep directory chains cannot overflow the call stack.
    let mut stack = vec![(root, bounds)];
    while let Some((dir, rect)) = stack.pop() {
        if !is_drawn(rect) {
            continue;
        }
        dirs.push((dir, rect));
        let rect = content_rect(rect, header);
        if rect.w == 0 || rect.h == 0 {
            continue;
        }
        let children: Vec<NodeId> = tree
            .dir(dir)
            .children()
            .iter()
            .copied()
            .filter(|&c| tree.node(c).size > 0)
            .collect();
        let total: u64 = children.iter().map(|&c| tree.node(c).size).sum();
        if total == 0 {
            continue;
        }
        let scale = rect.area() as f64 / total as f64;
        let areas: Vec<f64> = children.iter().map(|&c| tree.node(c).size as f64 * scale).collect();
        for (child, r) in children.into_iter().zip(squarify(&areas, rect)) {
            if !is_drawn(r) {
                continue;
            }
            if let Some(sub_dir) = tree.as_dir(child) {
                stack.push((sub_dir, r));
            } else {
                out.push((child, r));
            }
        }
    }
    (out, dirs)
}

/// True when a folder laid out in `r` gets a `header`-high name strip at its top.
pub const fn has_header(r: Rect, header: u32) -> bool {
    header > 0 && r.w >= MIN_HEADER_W && (r.h as u64) >= 3 * (header as u64)
}

/// The part of a folder rect `r` its children are laid out in: below its name strip when it has one.
pub const fn content_rect(r: Rect, header: u32) -> Rect {
    let top = if has_header(r, header) { header } else { 0 };
    Rect { x: r.x, y: r.y + top, w: r.w, h: r.h - top }
}

const fn is_drawn(r: Rect) -> bool {
    r.w >= MIN_DRAWN && r.h >= MIN_DRAWN
}

/// Squarified subdivision of `rect` into one rect per entry of `areas`, which must be finite positive numbers
/// summing to `rect.area()`. Edges are computed in `f64` (exact for all `u32` pixel coordinates) and rounded to
/// whole pixels; neighbours share edges exactly so the rects tile `rect` with no gap or overlap.
fn squarify(areas: &[f64], rect: Rect) -> Vec<Rect> {
    let mut out = Vec::with_capacity(areas.len());
    let (mut x0, mut y0) = (rect.x as f64, rect.y as f64);
    let (x1, y1) = (rect.right() as f64, rect.bottom() as f64);
    let mut i = 0;
    while i < areas.len() {
        let (w, h) = (x1 - x0, y1 - y0);
        if w <= 0.0 || h <= 0.0 {
            out.resize(areas.len(), snapped(x0, y0, x0, y0));
            break;
        }
        let side = w.min(h);
        let mut sum = areas[i];
        let (mut min, mut max) = (areas[i], areas[i]);
        let mut worst = worst_ratio(sum, min, max, side);
        let mut end = i + 1;
        while end < areas.len() {
            let a = areas[end];
            let (s, mn, mx) = (sum + a, min.min(a), max.max(a));
            let next = worst_ratio(s, mn, mx, side);
            if next > worst {
                break;
            }
            (sum, min, max, worst) = (s, mn, mx, next);
            end += 1;
        }
        let row = &areas[i..end];
        let last_row = end == areas.len();
        if w >= h {
            // Lay the row as a column on the left edge.
            let cx = if last_row { x1 } else { (x0 + sum / h).min(x1) };
            let mut y = y0;
            for (k, &a) in row.iter().enumerate() {
                let ny = if k + 1 == row.len() { y1 } else { (y + h * a / sum).min(y1) };
                out.push(snapped(x0, y, cx, ny));
                y = ny;
            }
            x0 = cx;
        } else {
            // Lay the row as a strip along the top edge.
            let cy = if last_row { y1 } else { (y0 + sum / w).min(y1) };
            let mut x = x0;
            for (k, &a) in row.iter().enumerate() {
                let nx = if k + 1 == row.len() { x1 } else { (x + w * a / sum).min(x1) };
                out.push(snapped(x, y0, nx, cy));
                x = nx;
            }
            y0 = cy;
        }
        i = end;
    }
    out
}

/// The rect between the given edges (`0 <= x0 <= x1`, `0 <= y0 <= y1`), each rounded to the nearest whole pixel.
fn snapped(x0: f64, y0: f64, x1: f64, y1: f64) -> Rect {
    let (x0, y0, x1, y1) = (x0.round() as u32, y0.round() as u32, x1.round() as u32, y1.round() as u32);
    Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
}

/// Worst aspect ratio of a row with the given area sum and min/max item area, laid along a side of length `side`.
fn worst_ratio(sum: f64, min: f64, max: f64, side: f64) -> f64 {
    let s2 = side * side;
    (s2 * max / (sum * sum)).max(sum * sum / (s2 * min))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TreeBuilder;

    const BOUNDS: Rect = Rect { x: 0, y: 0, w: 100, h: 100 };

    fn file_tree(sizes: &[u64]) -> (Tree, Vec<NodeId>) {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let ids = sizes
            .iter()
            .enumerate()
            .map(|(i, &s)| b.add_file(root, &format!("f{i}.bin"), s, s))
            .collect();
        (b.finish(), ids)
    }

    fn rect_of<I: Copy + Into<NodeId>>(tree: &Tree, items: &[(I, Rect)], name: &str) -> Rect {
        let (_, r) = items
            .iter()
            .find(|&&(id, _)| tree.node(id.into()).name == name)
            .unwrap_or_else(|| panic!("no block named {name}"));
        *r
    }

    fn overlap_area(a: Rect, b: Rect) -> u64 {
        let w = a.right().min(b.right()).saturating_sub(a.x.max(b.x));
        let h = a.bottom().min(b.bottom()).saturating_sub(a.y.max(b.y));
        w as u64 * h as u64
    }

    fn contains(outer: Rect, inner: Rect) -> bool {
        inner.x >= outer.x && inner.y >= outer.y && inner.right() <= outer.right() && inner.bottom() <= outer.bottom()
    }

    #[test]
    fn areas_proportional_to_size() {
        let (tree, ids) = file_tree(&[50, 30, 20]);
        let blocks = layout(&tree, tree.root(), BOUNDS);
        assert_eq!(blocks.len(), 3);
        for (id, expected) in [(ids[0], 5000.0), (ids[1], 3000.0), (ids[2], 2000.0)] {
            let (_, r) = blocks.iter().find(|(b, _)| *b == id).expect("block present");
            assert!((r.area() as f64 - expected).abs() <= expected * 0.01, "{id:?}: {r:?}");
        }
    }

    #[test]
    fn blocks_stay_inside_bounds_and_do_not_overlap() {
        let (tree, _) = file_tree(&[400, 250, 150, 100, 50, 30]);
        let blocks = layout(&tree, tree.root(), BOUNDS);
        assert_eq!(blocks.len(), 6);
        for (i, &(_, r)) in blocks.iter().enumerate() {
            assert!(contains(BOUNDS, r), "{r:?} outside {BOUNDS:?}");
            for &(_, other) in &blocks[i + 1..] {
                assert_eq!(overlap_area(r, other), 0, "{r:?} overlaps {other:?}");
            }
        }
    }

    #[test]
    fn subpixel_blocks_are_dropped() {
        let mut sizes = vec![1_000_000u64];
        sizes.extend(std::iter::repeat_n(1, 1000));
        let (tree, _) = file_tree(&sizes);
        let blocks = layout(&tree, tree.root(), BOUNDS);
        assert!(blocks.len() < 1001);
        assert!(blocks.iter().all(|(_, r)| r.w >= MIN_DRAWN && r.h >= MIN_DRAWN));
        assert!(blocks.iter().any(|&(id, _)| tree.node(id).size == 1_000_000));
    }

    #[test]
    fn zero_total_returns_empty() {
        let (tree, _) = file_tree(&[0, 0]);
        assert!(layout(&tree, tree.root(), BOUNDS).is_empty());
    }

    #[test]
    fn nested_directories_recurse() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let dir = b.add_dir(root, "dir");
        b.add_file(dir, "a.bin", 50, 50);
        b.add_file(dir, "b.bin", 50, 50);
        b.add_file(root, "c.bin", 100, 100);
        let tree = b.finish();
        let blocks = layout(&tree, tree.root(), BOUNDS);
        assert_eq!(blocks.len(), 3);
        assert!((rect_of(&tree, &blocks, "c.bin").area() as i64 - 5000).abs() <= 50);
        assert!((rect_of(&tree, &blocks, "a.bin").area() as i64 - 2500).abs() <= 25);
        assert!((rect_of(&tree, &blocks, "b.bin").area() as i64 - 2500).abs() <= 25);
    }

    #[test]
    fn large_folders_get_a_header_strip_above_their_children() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let big = b.add_dir(root, "big");
        b.add_file(big, "a.bin", 90, 90);
        let tiny = b.add_dir(root, "tiny");
        b.add_file(tiny, "t.bin", 1, 1);
        let tree = b.finish();

        let (blocks, dirs) = layout_with_headers(&tree, tree.root(), BOUNDS, 10);

        let headed: Vec<DirId> = dirs.iter().filter(|&&(_, r)| has_header(r, 10)).map(|&(id, _)| id).collect();
        assert_eq!(headed, [tree.root(), big]);
        let big_rect = rect_of(&tree, &dirs, "big");
        assert!(big_rect.y >= 10, "the root's strip stays free: {big_rect:?}");
        let a = rect_of(&tree, &blocks, "a.bin");
        assert_eq!(a, Rect { y: big_rect.y + 10, h: big_rect.h - 10, ..big_rect }, "below the strip of {big_rect:?}");
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn size(&mut self) -> u64 {
            let bits = self.below(40);
            1 + self.below(1 << bits)
        }
    }

    #[test]
    fn squarify_tiles_its_rect_exactly() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..500 {
            let rect = Rect {
                x: rng.below(50) as u32,
                y: rng.below(50) as u32,
                w: 1 + rng.below(1500) as u32,
                h: 1 + rng.below(800) as u32,
            };
            let sizes: Vec<u64> = (0..1 + rng.below(80)).map(|_| rng.size()).collect();
            let total: u64 = sizes.iter().sum();
            let areas: Vec<f64> = sizes.iter().map(|&s| s as f64 * rect.area() as f64 / total as f64).collect();

            let rects = squarify(&areas, rect);
            assert_eq!(rects.len(), areas.len());
            for (i, &r) in rects.iter().enumerate() {
                assert!(contains(rect, r), "{r:?} outside {rect:?}");
                for &other in &rects[i + 1..] {
                    assert_eq!(overlap_area(r, other), 0, "{r:?} overlaps {other:?}");
                }
            }
            assert_eq!(rects.iter().map(|r| r.area()).sum::<u64>(), rect.area(), "{rect:?}");
        }
    }

    fn random_tree(rng: &mut Rng, depth: u32) -> Tree {
        let mut b = TreeBuilder::new("root");
        let mut open = vec![(b.root(), 0)];
        while let Some((dir, level)) = open.pop() {
            for i in 0..rng.below(12) {
                b.add_file(dir, &format!("f{i}.bin"), rng.size(), 0);
            }
            if level < depth {
                for i in 0..rng.below(5) {
                    open.push((b.add_dir(dir, &format!("d{i}")), level + 1));
                }
            }
        }
        b.finish()
    }

    #[test]
    fn nested_layout_keeps_children_inside_their_folder_and_off_its_label() {
        const HEADER: u32 = 14;
        let bounds = Rect { x: 0, y: 0, w: 1200, h: 500 };
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        for _ in 0..40 {
            let tree = random_tree(&mut rng, 4);
            let (blocks, dirs) = layout_with_headers(&tree, tree.root(), bounds, HEADER);
            assert_eq!(dirs[0], (tree.root(), bounds));
            let dir_rect: std::collections::HashMap<DirId, Rect> = dirs.iter().copied().collect();
            let items: Vec<(NodeId, Rect)> = blocks
                .iter()
                .copied()
                .chain(dirs[1..].iter().map(|&(d, r)| (d.as_node(), r)))
                .collect();

            let mut siblings: std::collections::HashMap<DirId, Vec<Rect>> = Default::default();
            for &(id, r) in &items {
                let node = tree.node(id);
                let parent = node.parent.unwrap();
                let content = content_rect(dir_rect[&parent], HEADER);
                assert!(r.w >= MIN_DRAWN && r.h >= MIN_DRAWN, "{r:?}");
                assert!(contains(content, r), "{r:?} outside its folder's content {content:?}");
                let parent_size = tree.dir(parent).size as f64;
                let expected = node.size as f64 / parent_size * content.area() as f64;
                assert!((r.area() as f64 - expected).abs() <= (r.w + r.h + 2) as f64, "{r:?}: area {} vs {expected}", r.area());
                siblings.entry(parent).or_default().push(r);
            }
            for rects in siblings.values() {
                for (i, &r) in rects.iter().enumerate() {
                    for &other in &rects[i + 1..] {
                        assert_eq!(overlap_area(r, other), 0, "siblings {r:?} and {other:?} overlap");
                    }
                }
            }
            for &(dir, d) in dirs.iter().filter(|&&(_, d)| has_header(d, HEADER)) {
                let strip = Rect { h: HEADER, ..d };
                for &(id, r) in &items {
                    let mut around = Some(dir.as_node());
                    while around.is_some_and(|a| a != id) {
                        around = tree.node(around.unwrap()).parent.map(DirId::as_node);
                    }
                    if around.is_none() {
                        assert_eq!(overlap_area(strip, r), 0, "{r:?} covers the label strip {strip:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn deep_chain_does_not_overflow_stack() {
        let mut b = TreeBuilder::new("root");
        let mut parent = b.root();
        for i in 0..1000 {
            parent = b.add_dir(parent, &format!("d{i}"));
        }
        b.add_file(parent, "leaf.bin", 10, 10);
        let tree = b.finish();
        let blocks = layout(&tree, tree.root(), BOUNDS);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].1.area(), 10_000);
    }
}
