//! In-memory tree of files and directories produced by a scan.
//!
//! Structural invariants enforced by the type system and module boundary:
//! - [`DirId`] can only refer to a directory node; [`Node::parent`] is `Option<DirId>`, so files never have children.
//! - [`TreeBuilder`] only creates nodes with `parent < child`, making cycles impossible by construction.
//! - [`NodeKind`] separates directory fields (`children`, `files`, `folders`) from file fields (`ext: ExtId`),
//!   eliminating `NO_EXT` sentinels and impossible combinations.
//! - [`ExtKey`] distinguishes real extensions (even `"(other)"`) from the overflow bucket and unaccounted space.
//! - Every directory's `children` and `Tree::exts` remain sorted descending by `size` across `finish`, `remove`,
//!   and `add_unaccounted`.

use rayon::prelude::*;
use std::collections::HashMap;

/// Opaque handle to any node in a [`Tree`]. Cannot be forged outside this module.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(u32);

/// Opaque handle guaranteed to refer to a directory node in a [`Tree`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DirId(u32);

impl DirId {
    #[inline]
    pub const fn as_node(self) -> NodeId {
        NodeId(self.0)
    }
}

impl From<DirId> for NodeId {
    #[inline]
    fn from(id: DirId) -> Self {
        id.as_node()
    }
}

/// Opaque rank into `Tree::exts()`. Guaranteed `< exts.len() < u16::MAX`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExtId(u16);

impl ExtId {
    #[inline]
    pub const fn rank(self) -> u16 {
        self.0
    }
}

/// Classification of an entry in `Tree::exts()`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExtKey {
    /// A real file extension (lowercased, without leading dot; e.g. `"rs"`).
    Extension(String),
    /// A file with no extension.
    None,
    /// Overflow bucket when distinct extensions exceed `MAX_INDIVIDUAL_EXTS`.
    Other,
    /// Synthetic entry for volume used space no scanned file accounts for.
    Unaccounted,
}

#[derive(Clone, Debug)]
pub enum NodeKind {
    Dir {
        children: Vec<NodeId>,
        /// Files below this directory (itself not counted).
        files: u32,
        /// Subdirectories below this directory (itself not counted).
        folders: u32,
    },
    File {
        ext: ExtId,
    },
}

#[derive(Clone, Debug)]
pub struct Node {
    pub name: String,
    pub parent: Option<DirId>,
    /// Size on disk; for directories, the total of all descendants.
    pub size: u64,
    pub logical: u64,
    pub kind: NodeKind,
}

impl Node {
    #[inline]
    pub const fn is_dir(&self) -> bool {
        matches!(self.kind, NodeKind::Dir { .. })
    }

    #[inline]
    pub fn children(&self) -> &[NodeId] {
        match &self.kind {
            NodeKind::Dir { children, .. } => children,
            NodeKind::File { .. } => &[],
        }
    }

    #[inline]
    pub const fn files(&self) -> u32 {
        match self.kind {
            NodeKind::Dir { files, .. } => files,
            NodeKind::File { .. } => 0,
        }
    }

    #[inline]
    pub const fn folders(&self) -> u32 {
        match self.kind {
            NodeKind::Dir { folders, .. } => folders,
            NodeKind::File { .. } => 0,
        }
    }

    #[inline]
    pub const fn ext(&self) -> Option<ExtId> {
        match self.kind {
            NodeKind::File { ext } => Some(ext),
            NodeKind::Dir { .. } => None,
        }
    }

    /// (files, folders) this node adds to each ancestor: everything below it plus itself.
    fn counts_with_self(&self) -> (u32, u32) {
        match self.kind {
            NodeKind::Dir { files, folders, .. } => (files, folders.saturating_add(1)),
            NodeKind::File { .. } => (1, 0),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExtStat {
    pub key: ExtKey,
    /// Size on disk.
    pub size: u64,
    pub logical: u64,
    pub count: u64,
}

#[derive(Debug)]
pub struct Tree {
    nodes: Vec<Node>,
    root: DirId,
    exts: Vec<ExtStat>,
    unaccounted: Option<NodeId>,
}

#[derive(Debug)]
pub struct TreeBuilder {
    nodes: Vec<Node>,
    /// Lowercased real extension string -> `ExtId`, enabling zero-alloc `&str` lookups.
    ext_ids: HashMap<String, ExtId>,
    none_id: Option<ExtId>,
    other_id: Option<ExtId>,
    exts: Vec<ExtStat>,
}

/// Display name of the synthetic item that holds a volume's used space no scanned file accounts for:
/// NTFS metadata such as `$MFT` and the journal, folder indexes, and whatever the scan could not read.
pub const UNACCOUNTED: &str = "<metadata and unaccounted>";

/// Maximum number of distinct individual extension entries (`0..MAX_INDIVIDUAL_EXTS`).
/// Index `MAX_INDIVIDUAL_EXTS` (`65534`) is reserved for the overflow [`ExtKey::Other`] bucket,
/// keeping every valid `ExtId` strictly below `u16::MAX`.
const MAX_INDIVIDUAL_EXTS: usize = (u16::MAX - 1) as usize;

impl TreeBuilder {
    pub fn new(root_name: &str) -> Self {
        Self::with_capacity(root_name, 0)
    }

    pub fn with_capacity(root_name: &str, capacity: usize) -> Self {
        let mut nodes = Vec::with_capacity(capacity.max(1));
        nodes.push(Node {
            name: root_name.to_string(),
            parent: None,
            size: 0,
            logical: 0,
            kind: NodeKind::Dir { children: Vec::new(), files: 0, folders: 0 },
        });
        TreeBuilder { nodes, ext_ids: HashMap::with_capacity(128), none_id: None, other_id: None, exts: Vec::with_capacity(128) }
    }

    #[inline]
    pub const fn root(&self) -> DirId {
        DirId(0)
    }

    /// Adds a directory under `parent`.
    ///
    /// # Panics
    /// Panics if `parent` does not belong to this builder (or if the node arena exceeds `u32::MAX`).
    pub fn add_dir(&mut self, parent: DirId, name: &str) -> DirId {
        self.add_dir_owned(parent, name.to_string())
    }

    /// Adds a directory under `parent`, taking ownership of `name` without cloning.
    pub fn add_dir_owned(&mut self, parent: DirId, name: String) -> DirId {
        let parent_idx = self.validate_parent(parent);
        let id = u32::try_from(self.nodes.len()).expect("tree node count exceeds u32::MAX");
        self.nodes.push(Node {
            name,
            parent: Some(parent),
            size: 0,
            logical: 0,
            kind: NodeKind::Dir { children: Vec::new(), files: 0, folders: 0 },
        });
        if let NodeKind::Dir { children, .. } = &mut self.nodes[parent_idx].kind {
            children.push(NodeId(id));
        }
        DirId(id)
    }

    /// Adds a file under `parent`.
    ///
    /// # Panics
    /// Panics if `parent` does not belong to this builder (or if the node arena exceeds `u32::MAX`).
    pub fn add_file(&mut self, parent: DirId, name: &str, size: u64, logical: u64) -> NodeId {
        self.add_file_owned(parent, name.to_string(), size, logical)
    }

    /// Adds a file under `parent`, taking ownership of `name` without cloning.
    pub fn add_file_owned(&mut self, parent: DirId, name: String, size: u64, logical: u64) -> NodeId {
        let parent_idx = self.validate_parent(parent);
        let id = u32::try_from(self.nodes.len()).expect("tree node count exceeds u32::MAX");
        let ext = self.intern_ext(&name);
        let stat = &mut self.exts[ext.0 as usize];
        stat.size = stat.size.saturating_add(size);
        stat.logical = stat.logical.saturating_add(logical);
        stat.count += 1;
        self.nodes.push(Node {
            name,
            parent: Some(parent),
            size,
            logical,
            kind: NodeKind::File { ext },
        });
        if let NodeKind::Dir { children, .. } = &mut self.nodes[parent_idx].kind {
            children.push(NodeId(id));
        }
        NodeId(id)
    }

    /// Validates that `parent` already exists in this builder (so `parent.0 < new_id`) and is a directory.
    /// Prevents both self-cycles and cross-builder `DirId` misuse.
    fn validate_parent(&self, parent: DirId) -> usize {
        let idx = parent.0 as usize;
        assert!(
            idx < self.nodes.len() && self.nodes[idx].is_dir(),
            "parent {parent:?} is not a valid directory in this TreeBuilder (len={})",
            self.nodes.len()
        );
        idx
    }

    fn intern_ext(&mut self, name: &str) -> ExtId {
        let Some((_, raw_ext)) = name.rsplit_once('.') else {
            return self.intern_none();
        };
        if raw_ext.is_empty() {
            return self.intern_none();
        }
        // Fast path: stack-lowercase ASCII extensions <= 32 bytes for zero-allocation HashMap lookup.
        if raw_ext.is_ascii() && raw_ext.len() <= 32 {
            let mut buf = [0u8; 32];
            for (dst, &src) in buf.iter_mut().zip(raw_ext.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            let lowered = std::str::from_utf8(&buf[..raw_ext.len()]).unwrap();
            if let Some(&id) = self.ext_ids.get(lowered) {
                return id;
            }
            return self.insert_new_ext(lowered.to_string());
        }
        let lowered = raw_ext.to_lowercase();
        if let Some(&id) = self.ext_ids.get(lowered.as_str()) {
            return id;
        }
        self.insert_new_ext(lowered)
    }

    fn intern_none(&mut self) -> ExtId {
        if let Some(id) = self.none_id {
            return id;
        }
        if self.exts.len() < MAX_INDIVIDUAL_EXTS {
            let id = ExtId(self.exts.len() as u16);
            self.exts.push(ExtStat { key: ExtKey::None, size: 0, logical: 0, count: 0 });
            self.none_id = Some(id);
            return id;
        }
        self.intern_other()
    }

    fn insert_new_ext(&mut self, ext: String) -> ExtId {
        if self.exts.len() < MAX_INDIVIDUAL_EXTS {
            let id = ExtId(self.exts.len() as u16);
            self.exts.push(ExtStat { key: ExtKey::Extension(ext.clone()), size: 0, logical: 0, count: 0 });
            self.ext_ids.insert(ext, id);
            return id;
        }
        self.intern_other()
    }

    fn intern_other(&mut self) -> ExtId {
        match self.other_id {
            Some(id) => id,
            None => {
                let id = ExtId(self.exts.len() as u16);
                self.exts.push(ExtStat { key: ExtKey::Other, size: 0, logical: 0, count: 0 });
                self.other_id = Some(id);
                id
            }
        }
    }

    pub fn finish(mut self) -> Tree {
        // Every node was added with `parent.0 < id.0`, so a reverse pass visits every child before its parent.
        for i in (1..self.nodes.len()).rev() {
            if let Some(p) = self.nodes[i].parent {
                let (size, logical) = (self.nodes[i].size, self.nodes[i].logical);
                let (files, folders) = self.nodes[i].counts_with_self();
                let parent = &mut self.nodes[p.0 as usize];
                parent.size = parent.size.saturating_add(size);
                parent.logical = parent.logical.saturating_add(logical);
                if let NodeKind::Dir { files: pf, folders: pd, .. } = &mut parent.kind {
                    *pf = pf.saturating_add(files);
                    *pd = pd.saturating_add(folders);
                }
            }
        }

        let sizes: Vec<u64> = self.nodes.iter().map(|n| n.size).collect();
        if self.nodes.len() > 8192 {
            self.nodes.par_iter_mut().for_each(|node| {
                if let NodeKind::Dir { children, .. } = &mut node.kind {
                    if children.len() > 1 {
                        children.sort_unstable_by_key(|c| std::cmp::Reverse(sizes[c.0 as usize]));
                    }
                }
            });
        } else {
            for node in &mut self.nodes {
                if let NodeKind::Dir { children, .. } = &mut node.kind {
                    if children.len() > 1 {
                        children.sort_unstable_by_key(|c| std::cmp::Reverse(sizes[c.0 as usize]));
                    }
                }
            }
        }

        let mut tree = Tree { nodes: self.nodes, root: DirId(0), exts: self.exts, unaccounted: None };
        tree.resort_exts();
        tree
    }
}

impl Tree {
    #[inline]
    pub const fn root(&self) -> DirId {
        self.root
    }

    #[inline]
    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id.0 as usize]
    }

    #[inline]
    pub fn dir(&self, id: DirId) -> &Node {
        &self.nodes[id.0 as usize]
    }

    #[inline]
    pub fn as_dir(&self, id: NodeId) -> Option<DirId> {
        self.nodes.get(id.0 as usize).filter(|n| n.is_dir()).map(|_| DirId(id.0))
    }

    /// The directory `id` belongs to: itself if it is a directory, else its parent (or the root if detached).
    pub fn folder_of(&self, id: NodeId) -> DirId {
        if let Some(d) = self.as_dir(id) {
            d
        } else {
            self.node(id).parent.unwrap_or(self.root)
        }
    }

    #[inline]
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    #[inline]
    pub fn exts(&self) -> &[ExtStat] {
        &self.exts
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn ids(&self) -> impl Iterator<Item = NodeId> {
        (0..self.nodes.len() as u32).map(NodeId)
    }

    pub fn path(&self, id: NodeId) -> String {
        let mut names = Vec::new();
        let mut cur = Some(id);
        while let Some(c) = cur {
            let node = &self.nodes[c.0 as usize];
            names.push(node.name.as_str());
            cur = node.parent.map(DirId::as_node);
        }
        names.reverse();
        names.join("\\")
    }

    /// Renames an attached non-root, non-unaccounted node in place, updating `exts` and preserving
    /// extension conservation and descending `size` order if a file's extension changed.
    pub fn rename(&mut self, id: NodeId, new_name: String) {
        if !self.is_attached(id) || id == self.root.as_node() || self.is_unaccounted(id) {
            return;
        }
        let old_ext = self.nodes[id.0 as usize].ext();
        let (size, logical) = (self.nodes[id.0 as usize].size, self.nodes[id.0 as usize].logical);
        self.nodes[id.0 as usize].name = new_name;

        let Some(old_ext) = old_ext else { return };
        let new_key = match self.nodes[id.0 as usize].name.rsplit_once('.') {
            Some((_, e)) if !e.is_empty() => ExtKey::Extension(e.to_lowercase()),
            _ => ExtKey::None,
        };
        if self.exts[old_ext.0 as usize].key == new_key {
            return;
        }

        // Move this file's accounting from `old_ext` to `new_key`, then restore descending sort order.
        let old_stat = &mut self.exts[old_ext.0 as usize];
        old_stat.size -= size;
        old_stat.logical -= logical;
        old_stat.count -= 1;

        let new_ext = if let Some(pos) = self.exts.iter().position(|e| e.key == new_key) {
            ExtId(pos as u16)
        } else if self.exts.len() < MAX_INDIVIDUAL_EXTS {
            let id = ExtId(self.exts.len() as u16);
            self.exts.push(ExtStat { key: new_key, size: 0, logical: 0, count: 0 });
            id
        } else if let Some(pos) = self.exts.iter().position(|e| e.key == ExtKey::Other) {
            ExtId(pos as u16)
        } else {
            let id = ExtId(self.exts.len() as u16);
            self.exts.push(ExtStat { key: ExtKey::Other, size: 0, logical: 0, count: 0 });
            id
        };
        let new_stat = &mut self.exts[new_ext.0 as usize];
        new_stat.size = new_stat.size.saturating_add(size);
        new_stat.logical = new_stat.logical.saturating_add(logical);
        new_stat.count += 1;
        self.nodes[id.0 as usize].kind = NodeKind::File { ext: new_ext };
        self.resort_exts();
    }

    /// Detaches `id` from its parent, subtracts its sizes/counts from every ancestor and from `exts`,
    /// and restores descending `size` order on every affected `children` list and on `exts`.
    /// The arena slot is kept so other `NodeId`s stay valid. A no-op for the root and for any node
    /// no longer attached to it (already removed, or inside a removed directory).
    pub fn remove(&mut self, id: NodeId) {
        if !self.is_attached(id) {
            return;
        }
        let node = &self.nodes[id.0 as usize];
        let Some(parent) = node.parent else { return };
        let (size, logical) = (node.size, node.logical);
        let (files, folders) = node.counts_with_self();

        if let NodeKind::Dir { children, .. } = &mut self.nodes[parent.0 as usize].kind {
            children.retain(|&c| c != id);
        }
        self.nodes[id.0 as usize].parent = None;
        if self.unaccounted == Some(id) {
            self.unaccounted = None;
        }

        let mut cur = Some(parent);
        while let Some(c) = cur {
            let ancestor = &mut self.nodes[c.0 as usize];
            ancestor.size -= size;
            ancestor.logical -= logical;
            if let NodeKind::Dir { files: af, folders: ad, .. } = &mut ancestor.kind {
                *af -= files;
                *ad -= folders;
            }
            let next = ancestor.parent;
            // `c`'s size decreased, so restore descending order in its parent's `children`.
            if let Some(gp) = next {
                self.reposition_shrunk_child(gp, c.as_node());
            }
            cur = next;
        }

        let mut stack = vec![id];
        while let Some(c) = stack.pop() {
            match &self.nodes[c.0 as usize].kind {
                NodeKind::Dir { children, .. } => {
                    stack.extend(children.iter().copied());
                }
                NodeKind::File { ext } => {
                    let node = &self.nodes[c.0 as usize];
                    let stat = &mut self.exts[ext.0 as usize];
                    stat.size -= node.size;
                    stat.logical -= node.logical;
                    stat.count -= 1;
                }
            }
        }
        self.resort_exts();
    }

    /// Moves `child` rightward in `parent`'s `children` list after `child.size` decreased,
    /// preserving descending `size` order in O(siblings).
    fn reposition_shrunk_child(&mut self, parent: DirId, child: NodeId) {
        let child_size = self.nodes[child.0 as usize].size;
        let mut children = match &mut self.nodes[parent.0 as usize].kind {
            NodeKind::Dir { children, .. } => std::mem::take(children),
            NodeKind::File { .. } => return,
        };
        if let Some(mut pos) = children.iter().position(|&c| c == child) {
            while pos + 1 < children.len() && self.nodes[children[pos + 1].0 as usize].size > child_size {
                children.swap(pos, pos + 1);
                pos += 1;
            }
        }
        if let NodeKind::Dir { children: slot, .. } = &mut self.nodes[parent.0 as usize].kind {
            *slot = children;
        }
    }

    /// Sorts `self.exts` descending by `size` and remaps every file node's [`ExtId`] to match.
    fn resort_exts(&mut self) {
        let old_exts = std::mem::take(&mut self.exts);
        let mut order: Vec<usize> = (0..old_exts.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(old_exts[i].size));
        let mut new_id = vec![ExtId(0); old_exts.len()];
        for (new, &old) in order.iter().enumerate() {
            new_id[old] = ExtId(new as u16);
        }
        for node in &mut self.nodes {
            if let NodeKind::File { ext } = &mut node.kind {
                *ext = new_id[ext.0 as usize];
            }
        }
        self.exts = order.into_iter().map(|i| old_exts[i].clone()).collect();
    }

    /// Adds an [`UNACCOUNTED`] item at the root for the part of `used` (the volume's used bytes) no file accounts
    /// for, so the root equals the volume's used space. Idempotent: no-op if already present or if files cover `used`.
    pub fn add_unaccounted(&mut self, used: u64) {
        if self.unaccounted.is_some() {
            return;
        }
        let root_idx = self.root.0 as usize;
        let extra = used.saturating_sub(self.nodes[root_idx].size);
        // Past 65534 extensions there is no free ext id; the gap then stays unshown.
        if extra == 0 || self.exts.len() >= MAX_INDIVIDUAL_EXTS {
            return;
        }
        // `exts` and `root.children` are always sorted descending by `size`.
        let rank = self.exts.partition_point(|e| e.size >= extra) as u16;
        self.exts.insert(rank as usize, ExtStat { key: ExtKey::Unaccounted, size: extra, logical: 0, count: 1 });
        for node in &mut self.nodes {
            if let NodeKind::File { ext } = &mut node.kind {
                if ext.0 >= rank {
                    ext.0 += 1;
                }
            }
        }
        let id = NodeId(u32::try_from(self.nodes.len()).expect("tree node count exceeds u32::MAX"));
        let at = self.nodes[root_idx].children().partition_point(|c| self.nodes[c.0 as usize].size >= extra);
        self.nodes.push(Node {
            name: UNACCOUNTED.to_string(),
            parent: Some(self.root),
            size: extra,
            logical: 0,
            kind: NodeKind::File { ext: ExtId(rank) },
        });
        self.nodes[root_idx].size += extra;
        if let NodeKind::Dir { children, files, .. } = &mut self.nodes[root_idx].kind {
            *files += 1;
            children.insert(at, id);
        }
        self.unaccounted = Some(id);
    }

    /// True for the synthetic item `add_unaccounted` created: it is not a real file, so it cannot be opened, copied, or deleted.
    #[inline]
    pub fn is_unaccounted(&self, id: NodeId) -> bool {
        self.unaccounted == Some(id)
    }

    /// True when following parents from `id` reaches the root, i.e. `id` has not been removed.
    pub fn is_attached(&self, mut id: NodeId) -> bool {
        if (id.0 as usize) >= self.nodes.len() {
            return false;
        }
        while let Some(parent) = self.nodes[id.0 as usize].parent {
            id = parent.as_node();
        }
        id == self.root.as_node()
    }

    /// Percent in `[0.0, 100.0]` of the parent's size; the root counts as `100.0` percent of itself.
    ///
    /// Divides before multiplying by `100.0` so that for all `0 <= size <= total`,
    /// `fl(size as f32 / total as f32) <= 1.0` and the result never exceeds `100.0`.
    pub fn percent_of_parent(&self, id: NodeId) -> f32 {
        let node = &self.nodes[id.0 as usize];
        let Some(parent) = node.parent else { return 100.0 };
        let total = self.nodes[parent.0 as usize].size;
        if total == 0 {
            0.0
        } else {
            (node.size as f32 / total as f32) * 100.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_tree_invariants(t: &Tree) {
        // Every directory's children are sorted descending by size, and totals match children.
        for id in t.ids() {
            let n = t.node(id);
            if !t.is_attached(id) {
                continue;
            }
            if let NodeKind::Dir { children, files, folders } = &n.kind {
                for w in children.windows(2) {
                    assert!(
                        t.node(w[0]).size >= t.node(w[1]).size,
                        "children of {} not sorted: {} < {}",
                        n.name,
                        t.node(w[0]).size,
                        t.node(w[1]).size
                    );
                }
                let sum_size: u64 = children.iter().map(|&c| t.node(c).size).sum();
                let sum_logical: u64 = children.iter().map(|&c| t.node(c).logical).sum();
                let (sum_files, sum_folders) = children.iter().fold((0u32, 0u32), |(f, d), &c| {
                    let (cf, cd) = t.node(c).counts_with_self();
                    (f + cf, d + cd)
                });
                assert_eq!(n.size, sum_size, "size mismatch at {}", n.name);
                assert_eq!(n.logical, sum_logical, "logical mismatch at {}", n.name);
                assert_eq!(*files, sum_files, "files mismatch at {}", n.name);
                assert_eq!(*folders, sum_folders, "folders mismatch at {}", n.name);
            }
        }
        // `exts` is sorted descending by size and matches attached files.
        for w in t.exts().windows(2) {
            assert!(w[0].size >= w[1].size, "exts not sorted: {:?} < {:?}", w[0], w[1]);
        }
        let mut ext_sizes = vec![0u64; t.exts().len()];
        let mut ext_counts = vec![0u64; t.exts().len()];
        for id in t.ids() {
            if !t.is_attached(id) {
                continue;
            }
            let n = t.node(id);
            if let Some(ext) = n.ext() {
                ext_sizes[ext.rank() as usize] += n.size;
                ext_counts[ext.rank() as usize] += 1;
            }
        }
        for (i, stat) in t.exts().iter().enumerate() {
            assert_eq!(stat.size, ext_sizes[i], "ext {i} size mismatch");
            assert_eq!(stat.count, ext_counts[i], "ext {i} count mismatch");
        }
    }

    #[test]
    fn finish_sums_directories_and_sorts_children() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let a = b.add_dir(root, "a");
        b.add_file(a, "x", 10, 8);
        b.add_file(a, "y", 30, 20);
        let z = b.add_file(root, "z", 5, 5);
        let t = b.finish();

        assert_tree_invariants(&t);
        assert_eq!(t.dir(a).size, 40);
        assert_eq!(t.dir(a).logical, 28);
        assert_eq!(t.dir(root).size, 45);
        assert_eq!(t.dir(root).children(), &[a.as_node(), z]);
        let a_children: Vec<&str> = t.dir(a).children().iter().map(|&c| t.node(c).name.as_str()).collect();
        assert_eq!(a_children, vec!["y", "x"]);
    }

    #[test]
    fn finish_counts_files_and_folders_below_each_node() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let a = b.add_dir(root, "a");
        let sub = b.add_dir(a, "sub");
        b.add_file(sub, "x", 1, 1);
        b.add_file(a, "y", 1, 1);
        let z = b.add_file(root, "z", 1, 1);
        let mut t = b.finish();

        let counts = |t: &Tree, id: NodeId| (t.node(id).files(), t.node(id).folders());
        assert_eq!(counts(&t, root.as_node()), (3, 2));
        assert_eq!(counts(&t, a.as_node()), (2, 1));
        assert_eq!(counts(&t, sub.as_node()), (1, 0));
        assert_eq!(counts(&t, z), (0, 0));

        t.remove(sub.as_node());
        assert_tree_invariants(&t);
        assert_eq!(counts(&t, root.as_node()), (2, 1));
        assert_eq!(counts(&t, a.as_node()), (1, 0));
        t.add_unaccounted(100);
        assert_tree_invariants(&t);
        assert_eq!(counts(&t, root.as_node()), (3, 1));
    }

    #[test]
    fn unaccounted_space_fills_the_root_up_to_used_and_is_idempotent() {
        let mut b = TreeBuilder::new("C:");
        let root = b.root();
        let a = b.add_dir(root, "a");
        b.add_file(a, "big.bin", 100, 100);
        b.add_file(root, "small.txt", 10, 10);
        let mut t = b.finish();

        t.add_unaccounted(160);
        t.add_unaccounted(260); // idempotent: must not add a second unaccounted node

        assert_tree_invariants(&t);
        assert_eq!(t.dir(root).size, 160);
        assert_eq!(t.dir(root).logical, 110);
        let id = t.dir(root).children()[1];
        assert!(t.is_unaccounted(id));
        assert_eq!((t.node(id).size, t.node(id).name.as_str()), (50, UNACCOUNTED));
        let sizes: Vec<u64> = t.dir(root).children().iter().map(|&c| t.node(c).size).collect();
        assert_eq!(sizes, [100, 50, 10]);
        let keys: Vec<&ExtKey> = t.exts().iter().map(|e| &e.key).collect();
        assert_eq!(
            keys,
            [&ExtKey::Extension("bin".into()), &ExtKey::Unaccounted, &ExtKey::Extension("txt".into())]
        );
        assert!(!t.is_unaccounted(a.as_node()));
    }

    #[test]
    fn nothing_unaccounted_when_files_cover_used_space() {
        let mut b = TreeBuilder::new("C:");
        let root = b.root();
        b.add_file(root, "f.bin", 100, 100);
        let mut t = b.finish();
        t.add_unaccounted(100);
        t.add_unaccounted(40);
        assert_eq!(t.len(), 2);
        assert_eq!(t.dir(t.root()).size, 100);
    }

    #[test]
    fn ext_stats_sorted_by_size() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        b.add_file(root, "a.TXT", 10, 10);
        b.add_file(root, "b.txt", 5, 5);
        let rs = b.add_file(root, "c.rs", 100, 100);
        let none = b.add_file(root, "d", 1, 1);
        let t = b.finish();

        assert_tree_invariants(&t);
        let names: Vec<(&ExtKey, u64, u64)> = t.exts().iter().map(|e| (&e.key, e.size, e.count)).collect();
        assert_eq!(
            names,
            vec![
                (&ExtKey::Extension("rs".into()), 100, 1),
                (&ExtKey::Extension("txt".into()), 15, 2),
                (&ExtKey::None, 1, 1),
            ]
        );
        assert_eq!(t.exts()[1].logical, 15);
        assert_eq!(t.exts()[t.node(rs).ext().unwrap().rank() as usize].key, ExtKey::Extension("rs".into()));
        assert_eq!(t.exts()[t.node(none).ext().unwrap().rank() as usize].key, ExtKey::None);
    }

    #[test]
    fn literal_other_extension_does_not_collide_with_overflow_bucket() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let f = b.add_file(root, "data.(other)", 42, 42);
        let t = b.finish();
        assert_eq!(
            t.exts()[t.node(f).ext().unwrap().rank() as usize].key,
            ExtKey::Extension("(other)".into())
        );
    }

    #[test]
    fn remove_subtracts_from_all_ancestors_and_preserves_sort_order() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let a = b.add_dir(root, "a");
        let sub = b.add_dir(a, "sub");
        let f = b.add_file(sub, "f.bin", 100, 50);
        let g = b.add_file(root, "g.txt", 7, 7);
        let mut t = b.finish();

        t.remove(f);
        assert_tree_invariants(&t);

        assert!(!t.dir(sub).children().contains(&f));
        assert_eq!(t.dir(sub).size, 0);
        assert_eq!(t.dir(a).size, 0);
        assert_eq!(t.dir(root).size, 7);
        // `g` (size 7) now sorts before `a` (size 0).
        assert_eq!(t.dir(root).children(), &[g, a.as_node()]);
        // `exts` is also re-sorted: txt (7) before bin (0).
        assert_eq!(t.exts()[0].key, ExtKey::Extension("txt".into()));
        assert_eq!(t.exts()[1].key, ExtKey::Extension("bin".into()));
        assert_eq!((t.exts()[1].size, t.exts()[1].count), (0, 0));

        // `add_unaccounted` after `remove` still preserves all invariants.
        t.add_unaccounted(20);
        assert_tree_invariants(&t);
    }

    #[test]
    fn remove_directory_subtracts_its_files_from_exts_once() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let a = b.add_dir(root, "a");
        b.add_file(a, "x.bin", 10, 10);
        let sub = b.add_dir(a, "sub");
        b.add_file(sub, "y.bin", 20, 20);
        b.add_file(sub, "z.txt", 5, 5);
        b.add_file(root, "g.bin", 7, 7);
        let mut t = b.finish();

        t.remove(a.as_node());
        assert_tree_invariants(&t);

        assert_eq!(t.dir(root).size, 7);
        assert_eq!(t.dir(root).children().len(), 1);
        let bin = t.exts().iter().find(|e| e.key == ExtKey::Extension("bin".into())).unwrap();
        assert_eq!((bin.size, bin.count), (7, 1));
        let txt = t.exts().iter().find(|e| e.key == ExtKey::Extension("txt".into())).unwrap();
        assert_eq!((txt.size, txt.count), (0, 0));
    }

    #[test]
    fn remove_of_detached_node_is_noop() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let f = b.add_file(root, "f.bin", 10, 10);
        b.add_file(root, "g.bin", 7, 7);
        let mut t = b.finish();

        t.remove(f);
        t.remove(f);
        t.remove(root.as_node());
        assert_tree_invariants(&t);

        assert_eq!(t.dir(root).size, 7);
        let bin = t.exts().iter().find(|e| e.key == ExtKey::Extension("bin".into())).unwrap();
        assert_eq!((bin.size, bin.count), (7, 1));
    }

    #[test]
    fn remove_descendant_of_removed_dir_is_noop() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let a = b.add_dir(root, "a");
        let f = b.add_file(a, "f.bin", 10, 10);
        b.add_file(root, "g.bin", 7, 7);
        let mut t = b.finish();

        t.remove(a.as_node());
        t.remove(f);
        assert_tree_invariants(&t);

        assert_eq!(t.dir(a).size, 10);
        assert_eq!(t.dir(root).size, 7);
        let bin = t.exts().iter().find(|e| e.key == ExtKey::Extension("bin".into())).unwrap();
        assert_eq!((bin.size, bin.count), (7, 1));
    }

    #[test]
    #[should_panic(expected = "not a valid directory")]
    fn cross_builder_dir_id_is_rejected() {
        let mut b1 = TreeBuilder::new("r1");
        let d1 = b1.add_dir(b1.root(), "d");
        let mut b2 = TreeBuilder::new("r2");
        // d1 has index 1, which does not exist in b2 (len 1).
        b2.add_dir(d1, "bad");
    }

    #[test]
    fn percent_of_parent_never_exceeds_100() {
        // Adversarial counterexample from `size * 100.0 / total`: 10_737_419 previously yielded 100.000008.
        for size in [0u64, 1, 10_737_419, (1 << 24) - 1, u64::MAX / 2, u64::MAX] {
            let mut b = TreeBuilder::new("root");
            let root = b.root();
            let f = b.add_file(root, "f.bin", size, size);
            let t = b.finish();
            let pct = t.percent_of_parent(f);
            assert!(!pct.is_nan() && (0.0..=100.0).contains(&pct), "size={size}: pct={pct}");
        }
    }

    #[test]
    fn path_joins_names_from_root() {
        let mut b = TreeBuilder::new("C:");
        let root = b.root();
        let a = b.add_dir(root, "a");
        let f = b.add_file(a, "b.txt", 1, 1);
        let t = b.finish();

        assert_eq!(t.path(f), "C:\\a\\b.txt");
        assert_eq!(t.path(t.root().as_node()), "C:");
    }

    #[test]
    fn property_randomized_removals_and_unaccounted_preserve_all_invariants() {
        let mut seed = 0x517C_C1B7_2722_0A95u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let exts = ["bin", "txt", "rs", "(other)", ""];
        for _ in 0..30 {
            let mut b = TreeBuilder::new("C:");
            let mut dirs = vec![b.root()];
            let mut all = Vec::new();
            for i in 0..80 {
                let parent = dirs[(next() as usize) % dirs.len()];
                if next() % 4 == 0 {
                    let d = b.add_dir(parent, &format!("d{i}"));
                    dirs.push(d);
                    all.push(d.as_node());
                } else {
                    let ext = exts[(next() as usize) % exts.len()];
                    let name = if ext.is_empty() { format!("f{i}") } else { format!("f{i}.{ext}") };
                    let size = next() % 50_000_000;
                    let f = b.add_file(parent, &name, size, size / 2);
                    all.push(f);
                }
            }
            let mut t = b.finish();
            assert_tree_invariants(&t);
            for &id in &all {
                let p = t.percent_of_parent(id);
                assert!(!p.is_nan() && (0.0..=100.0).contains(&p));
            }
            for _ in 0..25 {
                let pick = all[(next() as usize) % all.len()];
                t.remove(pick);
                assert_tree_invariants(&t);
            }
            let root_size = t.dir(t.root()).size;
            t.add_unaccounted(root_size + 12_345);
            t.add_unaccounted(root_size + 99_999);
            assert_tree_invariants(&t);
        }
    }

    #[test]
    fn rename_updates_name_and_preserves_ext_conservation_and_sort_order() {
        let mut b = TreeBuilder::new("C:");
        let root = b.root();
        let f = b.add_file(root, "big.bin", 100, 90);
        b.add_file(root, "small.txt", 10, 10);
        let mut t = b.finish();

        t.rename(f, "big.rs".into());
        assert_tree_invariants(&t);
        assert_eq!(t.node(f).name, "big.rs");
        assert_eq!(t.exts()[0].key, ExtKey::Extension("rs".into()));
        assert_eq!((t.exts()[0].size, t.exts()[0].count), (100, 1));
        let bin = t.exts().iter().find(|e| e.key == ExtKey::Extension("bin".into())).unwrap();
        assert_eq!((bin.size, bin.count), (0, 0));
    }

    #[test]
    fn ext_table_overflow_maps_to_shared_other_bucket() {
        let mut b = TreeBuilder::new("root");
        let root = b.root();
        let total = 70_000u64;
        for i in 0..total {
            b.add_file(root, &format!("f.e{i}"), 1, 1);
        }
        let t = b.finish();

        assert_tree_invariants(&t);
        let other = t.exts().iter().find(|e| e.key == ExtKey::Other).unwrap();
        assert_eq!((other.size, other.count), (total - 65_534, total - 65_534));
        assert_eq!(t.exts().len(), 65_535);
        assert_eq!(t.exts().iter().map(|e| e.count).sum::<u64>(), total);
        assert_eq!(t.exts()[0].key, ExtKey::Other);
    }
}
