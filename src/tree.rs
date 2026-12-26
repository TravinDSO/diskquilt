//! Compact in-memory model of a scanned folder.
//!
//! Nodes live in one flat arena and a directory's children are always a
//! contiguous index range, so millions of files stay cheap to hold and walk.

use crate::sys::{self, CASE_BLIND, Unit};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

pub type NodeId = u32;
pub const ROOT: NodeId = 0;

pub const DIR: u16 = 1;
/// Junction, mount point or symlink: shown, never followed.
pub const LINK: u16 = 2;
/// Directory that could not be (fully) read.
pub const DENIED: u16 = 4;
/// File has more than one name inside the scanned tree.
pub const HARDLINK: u16 = 8;
/// Extra name of a hard-linked file; its space is counted at the other name.
pub const DUPLICATE: u16 = 16;
pub const DELETED: u16 = 32;

#[derive(Clone, Debug)]
pub struct Node {
    pub parent: NodeId,
    pub first_child: u32,
    pub child_count: u32,
    name_off: u32,
    name_len: u16,
    pub flags: u16,
    pub attributes: u32,
    /// Files below this node (1 for a file).
    pub files: u32,
    /// Bytes this file occupies on disk, before hard-link correction.
    pub allocated: u64,
    /// Bytes attributed to this node; directories hold the sum of their contents.
    pub size: u64,
    /// Apparent length ("Size" rather than "Size on disk").
    pub logical: u64,
    /// Last write time as a FILETIME.
    pub modified: i64,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.flags & DIR != 0
    }
    pub fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }
}

/// One directory entry as reported by the scanner.
pub struct Entry {
    pub name: std::ops::Range<usize>,
    pub flags: u16,
    pub attributes: u32,
    pub allocated: u64,
    pub logical: u64,
    pub modified: i64,
    pub file_id: u64,
}

/// Everything directly inside one folder.
#[derive(Default)]
pub struct Listing {
    pub names: Vec<Unit>,
    pub entries: Vec<Entry>,
}

/// What [`Tree::apply_listing`] changed.
#[derive(Default)]
pub struct Applied {
    /// Folders that appeared and still have to be scanned.
    pub new_dirs: Vec<NodeId>,
    /// Large files that appeared, which may be further names of known ones.
    pub new_files: Vec<NodeId>,
    /// Bytes added plus bytes removed.
    pub moved: u64,
}

/// Files worth a hard-link check when they appear between full recounts.
const LINK_CHECK: u64 = 1 << 20;

pub struct Tree {
    pub base: PathBuf,
    pub nodes: Vec<Node>,
    names: Vec<Unit>,
    file_ids: Vec<u64>,
    /// Same ranges as `nodes`, but each directory's children sorted largest first.
    order: Vec<NodeId>,
    /// Whether file ids identify files reliably, enabling hard-link detection.
    pub dedup: bool,
    /// Hard-link attribution may be off until the next [`Tree::finalize`].
    pub needs_full: bool,
}

impl Tree {
    pub fn new(base: &Path, dedup: bool) -> Self {
        let root = Node {
            parent: ROOT,
            first_child: 0,
            child_count: 0,
            name_off: 0,
            name_len: 0,
            flags: DIR,
            attributes: 0x10,
            files: 0,
            allocated: 0,
            size: 0,
            logical: 0,
            modified: 0,
        };
        Tree {
            base: base.to_path_buf(),
            nodes: vec![root],
            names: Vec::new(),
            file_ids: vec![0],
            order: Vec::new(),
            dedup,
            needs_full: false,
        }
    }

    /// Append the complete listing of `parent`; returns the id of the first child.
    pub fn add_children(&mut self, parent: NodeId, names: &[Unit], entries: &[Entry]) -> NodeId {
        let first = u32::try_from(self.nodes.len()).expect("too many files");
        let name_base = u32::try_from(self.names.len()).expect("too many file names");
        self.names.extend_from_slice(names);
        self.nodes.extend(entries.iter().map(|e| Node {
            parent,
            first_child: 0,
            child_count: 0,
            name_off: name_base + e.name.start as u32,
            name_len: e.name.len() as u16,
            flags: e.flags,
            attributes: e.attributes,
            files: 0,
            allocated: e.allocated,
            size: 0,
            logical: if e.flags & DIR != 0 { 0 } else { e.logical },
            modified: e.modified,
        }));
        self.file_ids.extend(entries.iter().map(|e| e.file_id));
        let p = &mut self.nodes[parent as usize];
        p.first_child = first;
        p.child_count = entries.len() as u32;
        first
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id as usize]
    }

    pub fn name_units(&self, id: NodeId) -> &[Unit] {
        let n = self.node(id);
        &self.names[n.name_off as usize..n.name_off as usize + n.name_len as usize]
    }

    pub fn name(&self, id: NodeId) -> String {
        if id == ROOT {
            return self.base.display().to_string();
        }
        sys::lossy(self.name_units(id))
    }

    /// Exact path, preserving names that are not valid Unicode.
    pub fn path(&self, id: NodeId) -> PathBuf {
        let mut chain = Vec::new();
        let mut at = id;
        while at != ROOT {
            chain.push(at);
            at = self.node(at).parent;
        }
        let mut path = self.base.clone();
        for &n in chain.iter().rev() {
            path.push(sys::from_units(self.name_units(n)));
        }
        path
    }

    /// Existing children, largest first (valid after [`Tree::finalize`]).
    pub fn children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let n = self.node(id);
        let start = n.first_child as usize;
        self.order[start..start + n.child_count as usize]
            .iter()
            .copied()
            .filter(|&c| !self.node(c).has(DELETED))
    }

    pub fn find_child(&self, id: NodeId, name: &str) -> Option<NodeId> {
        self.children(id).find(|&c| self.name(c).eq_ignore_ascii_case(name))
    }

    pub fn is_within(&self, mut id: NodeId, ancestor: NodeId) -> bool {
        loop {
            if id == ancestor {
                return true;
            }
            if id == ROOT {
                return false;
            }
            id = self.node(id).parent;
        }
    }

    /// False once a node, or any folder above it, was deleted or replaced.
    pub fn is_live(&self, id: NodeId) -> bool {
        !self.node(id).has(DELETED)
    }

    /// Find an item by its full path. On Windows, letter case only matters where names differ
    /// by nothing else.
    pub fn lookup(&self, path: &Path) -> Option<NodeId> {
        let mut parts = path.components();
        for b in self.base.components() {
            let (part, b) = (parts.next()?.as_os_str(), b.as_os_str());
            if part != b && !(CASE_BLIND && part.eq_ignore_ascii_case(b)) {
                return None;
            }
        }
        let mut at = ROOT;
        for part in parts {
            let Component::Normal(name) = part else { return None };
            let units = sys::units(name);
            at = match self.children(at).find(|&c| self.name_units(c) == units) {
                Some(c) => c,
                None if CASE_BLIND => self.find_child(at, &name.to_string_lossy())?,
                None => return None,
            };
        }
        Some(at)
    }

    fn depth(&self, mut id: NodeId) -> u32 {
        let mut d = 0;
        while id != ROOT {
            d += 1;
            id = self.node(id).parent;
        }
        d
    }

    fn range(&self, id: NodeId) -> std::ops::Range<NodeId> {
        let n = self.node(id);
        n.first_child..n.first_child + n.child_count
    }

    /// Flag a whole subtree as deleted.
    fn kill(&mut self, id: NodeId) {
        let mut stack = vec![id];
        while let Some(i) = stack.pop() {
            let range = self.range(i);
            let n = &mut self.nodes[i as usize];
            if n.has(DELETED) {
                continue;
            }
            self.needs_full |= n.has(HARDLINK) && !n.has(DUPLICATE);
            n.flags |= DELETED;
            stack.extend(range);
        }
    }

    fn sort_children(&mut self, id: NodeId) {
        let range = self.range(id);
        let mut order = std::mem::take(&mut self.order);
        order[range.start as usize..range.end as usize].sort_unstable_by(|&a, &b| {
            let (x, y) = (self.node(a), self.node(b));
            y.size.cmp(&x.size).then_with(|| self.name_units(a).cmp(self.name_units(b)))
        });
        self.order = order;
    }

    /// Add a change in `at`'s contents to it and every folder above.
    fn bubble(&mut self, mut at: NodeId, size: i64, logical: i64, files: i64) {
        loop {
            let n = &mut self.nodes[at as usize];
            n.size = n.size.saturating_add_signed(size);
            n.logical = n.logical.saturating_add_signed(logical);
            n.files = n.files.saturating_add_signed(files as i32);
            self.sort_children(at);
            if at == ROOT {
                return;
            }
            at = self.node(at).parent;
        }
    }

    pub fn remove(&mut self, id: NodeId) {
        if id == ROOT || !self.is_live(id) {
            return;
        }
        let n = self.node(id);
        let (parent, size, logical, files) = (n.parent, n.size as i64, n.logical as i64, n.files as i64);
        self.kill(id);
        self.bubble(parent, -size, -logical, -files);
    }

    /// Bring one folder in line with a fresh listing of it, keeping known subfolders.
    /// Node ids may change; use paths to hold on to items across this call.
    pub fn apply_listing(&mut self, dir: NodeId, listing: &Listing) -> Applied {
        let mut out = Applied::default();
        let mut incoming: HashMap<&[Unit], usize> =
            listing.entries.iter().enumerate().map(|(i, e)| (&listing.names[e.name.clone()], i)).collect();
        let (mut size, mut logical, mut files) = (0i64, 0i64, 0i64);
        let mut free = Vec::new();

        for c in self.range(dir) {
            let old = self.node(c).clone();
            if old.has(DELETED) {
                free.push(c);
                continue;
            }
            let entry = incoming
                .get(self.name_units(c))
                .map(|&i| &listing.entries[i])
                .filter(|e| (e.flags ^ old.flags) & (DIR | LINK) == 0);
            let Some(e) = entry else {
                size -= old.size as i64;
                logical -= old.logical as i64;
                files -= old.files as i64;
                out.moved += old.size;
                self.kill(c);
                free.push(c);
                continue;
            };
            incoming.remove(self.name_units(c));
            let replaced = self.file_ids[c as usize] != e.file_id;
            self.file_ids[c as usize] = e.file_id;
            let n = &mut self.nodes[c as usize];
            n.attributes = e.attributes;
            n.modified = e.modified;
            if n.is_dir() {
                continue;
            }
            if replaced && n.has(HARDLINK) {
                self.needs_full |= !n.has(DUPLICATE);
                n.flags &= !(HARDLINK | DUPLICATE);
            }
            n.allocated = e.allocated;
            n.logical = e.logical;
            n.size = if n.has(DUPLICATE) { 0 } else { e.allocated };
            size += n.size as i64 - old.size as i64;
            logical += n.logical as i64 - old.logical as i64;
            out.moved += n.size.abs_diff(old.size);
            if replaced && e.allocated >= LINK_CHECK {
                out.new_files.push(c);
            }
        }

        let mut added: Vec<usize> = incoming.into_values().collect();
        added.sort_unstable();
        if added.len() > free.len() {
            let moved = self.relocate(dir, added.len());
            // Files already noted above may have moved along.
            for f in &mut out.new_files {
                *f = moved.get(f).copied().unwrap_or(*f);
            }
            free = self.range(dir).filter(|&c| self.node(c).has(DELETED)).collect();
        }
        for (i, slot) in added.into_iter().zip(free) {
            let e = &listing.entries[i];
            let is_dir = e.flags & DIR != 0;
            let name = &listing.names[e.name.clone()];
            self.nodes[slot as usize] = Node {
                parent: dir,
                first_child: 0,
                child_count: 0,
                name_off: u32::try_from(self.names.len()).expect("too many file names"),
                name_len: name.len() as u16,
                flags: e.flags,
                attributes: e.attributes,
                files: !is_dir as u32,
                allocated: e.allocated,
                size: e.allocated,
                logical: if is_dir { 0 } else { e.logical },
                modified: e.modified,
            };
            self.names.extend_from_slice(name);
            self.file_ids[slot as usize] = e.file_id;
            if is_dir {
                if e.flags & LINK == 0 {
                    out.new_dirs.push(slot);
                }
                continue;
            }
            size += e.allocated as i64;
            logical += e.logical as i64;
            files += 1;
            out.moved += e.allocated;
            if e.allocated >= LINK_CHECK {
                out.new_files.push(slot);
            }
        }
        self.nodes[dir as usize].flags &= !DENIED;
        self.bubble(dir, size, logical, files);
        out
    }

    /// Move a folder's entries to a larger index range with room for `extra` more.
    fn relocate(&mut self, dir: NodeId, extra: usize) -> HashMap<NodeId, NodeId> {
        let live: Vec<NodeId> = self.range(dir).filter(|&c| self.is_live(c)).collect();
        let first = u32::try_from(self.nodes.len()).expect("too many files");
        let mut moved = HashMap::with_capacity(live.len());
        for old in live {
            let new = self.nodes.len() as NodeId;
            self.nodes.push(self.nodes[old as usize].clone());
            self.file_ids.push(self.file_ids[old as usize]);
            self.nodes[old as usize].flags |= DELETED;
            for k in self.range(new) {
                self.nodes[k as usize].parent = new;
            }
            moved.insert(old, new);
        }
        let spare = extra + (moved.len() / 4).max(8);
        let blank = Node { parent: dir, flags: DELETED, child_count: 0, name_len: 0, ..self.nodes[0].clone() };
        self.nodes.extend(std::iter::repeat_n(blank, spare));
        self.file_ids.resize(self.nodes.len(), 0);
        self.order.extend(first..self.nodes.len() as u32);
        let n = &mut self.nodes[dir as usize];
        n.first_child = first;
        n.child_count = (moved.len() + spare) as u32;
        moved
    }

    /// Replace the contents of directory `at` with a fresh scan of it.
    /// Returns the large files it brought in.
    pub fn graft(&mut self, at: NodeId, mut sub: Tree) -> Vec<NodeId> {
        if sub.order.len() != sub.nodes.len() {
            sub.finalize();
        }
        for c in self.range(at) {
            self.kill(c);
        }
        let base = self.nodes.len() as u32;
        let name_base = self.names.len() as u32;
        // Sub-tree node i (i >= 1) lands at base + i - 1; its root merges into `at`.
        self.nodes.extend(sub.nodes.iter().skip(1).map(|n| {
            let mut n = n.clone();
            n.parent = if n.parent == ROOT { at } else { base + n.parent - 1 };
            n.name_off += name_base;
            if n.child_count > 0 {
                n.first_child = base + n.first_child - 1;
            }
            n
        }));
        self.file_ids.extend(sub.file_ids.iter().skip(1));
        self.names.extend_from_slice(&sub.names);
        self.order.extend(sub.order.iter().skip(1).map(|&o| base + o - 1));
        let from = &sub.nodes[0];
        let to = &mut self.nodes[at as usize];
        to.child_count = from.child_count;
        to.first_child = if from.child_count > 0 { base + from.first_child - 1 } else { 0 };
        to.flags = (to.flags & !DENIED) | (from.flags & DENIED);
        let size = from.size as i64 - to.size as i64;
        let logical = from.logical as i64 - to.logical as i64;
        let files = from.files as i64 - to.files as i64;
        self.bubble(at, size, logical, files);
        (base..self.nodes.len() as u32)
            .filter(|&i| !self.node(i).is_dir() && self.node(i).allocated >= LINK_CHECK)
            .collect()
    }

    /// Stop files that just appeared from being counted again when they are only
    /// another name for a file already in the tree.
    pub fn resolve_links(&mut self, fresh: &[NodeId]) {
        let mut groups: HashMap<u64, Vec<NodeId>> = HashMap::new();
        let mut maybe = vec![false; 1 << 16]; // cheap first test, as every file is checked
        for &f in fresh.iter().filter(|&&f| self.dedup && self.is_live(f)) {
            let id = self.file_ids[f as usize];
            if id != 0 {
                groups.entry(id).or_default();
                maybe[id as u16 as usize] = true;
            }
        }
        if groups.is_empty() {
            return;
        }
        for (i, id) in self.file_ids.iter().enumerate() {
            if maybe[*id as u16 as usize]
                && let Some(g) = groups.get_mut(id)
                && self.nodes[i].flags & (DELETED | DIR) == 0
            {
                g.push(i as NodeId);
            }
        }
        for group in groups.into_values().filter(|g| g.len() > 1) {
            let keep = group
                .iter()
                .copied()
                .filter(|&i| !self.node(i).has(DUPLICATE))
                .min_by_key(|i| fresh.contains(i))
                .unwrap_or(group[0]);
            for i in group {
                let n = &mut self.nodes[i as usize];
                n.flags |= HARDLINK;
                if i != keep && !n.has(DUPLICATE) {
                    n.flags |= DUPLICATE;
                    let (parent, size) = (n.parent, std::mem::take(&mut n.size));
                    self.bubble(parent, -(size as i64), 0, 0);
                }
            }
        }
    }

    /// Recompute hard-link attribution, folder totals and sort order.
    pub fn finalize(&mut self) {
        self.needs_full = false;
        // Parents always precede their children in `live`.
        let mut live: Vec<NodeId> = Vec::with_capacity(self.nodes.len());
        live.push(ROOT);
        let mut i = 0;
        while i < live.len() {
            let n = self.node(live[i]);
            let range = n.first_child..n.first_child + n.child_count;
            live.extend(range.filter(|&c| !self.nodes[c as usize].has(DELETED)));
            i += 1;
        }

        for &id in &live {
            let n = &mut self.nodes[id as usize];
            n.flags &= !(HARDLINK | DUPLICATE);
            if n.is_dir() {
                n.size = 0;
                n.logical = 0;
                n.files = 0;
            } else {
                n.size = n.allocated;
                n.files = 1;
            }
        }
        if self.dedup {
            self.attribute_hard_links(&live);
        }

        for &id in live.iter().skip(1).rev() {
            let n = &self.nodes[id as usize];
            let (parent, size, logical, files) = (n.parent, n.size, n.logical, n.files);
            let p = &mut self.nodes[parent as usize];
            p.size += size;
            p.logical += logical;
            p.files += files;
        }

        let mut order = std::mem::take(&mut self.order);
        order.clear();
        order.extend(0..self.nodes.len() as u32);
        for &id in &live {
            let n = &self.nodes[id as usize];
            if n.child_count > 1 {
                let start = n.first_child as usize;
                order[start..start + n.child_count as usize].sort_unstable_by(|&a, &b| {
                    let (x, y) = (&self.nodes[a as usize], &self.nodes[b as usize]);
                    y.size.cmp(&x.size).then_with(|| self.name_units(a).cmp(self.name_units(b)))
                });
            }
        }
        self.order = order;
    }

    fn attribute_hard_links(&mut self, live: &[NodeId]) {
        let mut ids: Vec<(u64, NodeId)> = live
            .iter()
            .filter(|&&i| !self.node(i).is_dir() && self.node(i).allocated > 0)
            .map(|&i| (self.file_ids[i as usize], i))
            .filter(|&(fid, _)| fid != 0)
            .collect();
        ids.sort_unstable();
        let mut start = 0;
        while start < ids.len() {
            let mut end = start + 1;
            while end < ids.len() && ids[end].0 == ids[start].0 {
                end += 1;
            }
            if end - start > 1 {
                // Count the space at the shallowest name; ties go alphabetically,
                // so repeated scans always give the same picture.
                let group = &ids[start..end];
                // Building paths is slow, so only do it to break ties.
                let (mut keep, mut keep_depth) = (group[0].1, self.depth(group[0].1));
                for &(_, i) in &group[1..] {
                    let depth = self.depth(i);
                    if depth < keep_depth || (depth == keep_depth && self.path(i) < self.path(keep)) {
                        (keep, keep_depth) = (i, depth);
                    }
                }
                for &(_, i) in group {
                    let n = &mut self.nodes[i as usize];
                    n.flags |= HARDLINK;
                    if i != keep {
                        n.flags |= DUPLICATE;
                        n.size = 0;
                    }
                }
            }
            start = end;
        }
    }

    /// Bytes below `id` held by hard-linked files, which deleting one name may not free.
    pub fn hard_linked_bytes(&self, id: NodeId) -> u64 {
        let n = self.node(id);
        if n.is_dir() {
            self.children(id).map(|c| self.hard_linked_bytes(c)).sum()
        } else if n.has(HARDLINK) {
            n.size
        } else {
            0
        }
    }

    /// Unreadable folders anywhere in the live tree.
    pub fn denied_count(&self) -> usize {
        self.nodes.iter().filter(|n| n.flags & (DENIED | DELETED) == DENIED).count()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::sys::test_path;

    /// Entries are (name, is_dir, bytes, file id).
    pub fn add(t: &mut Tree, parent: NodeId, items: &[(&str, bool, u64, u64)]) -> NodeId {
        let mut names = Vec::new();
        let entries: Vec<Entry> = items
            .iter()
            .map(|&(name, dir, size, file_id)| {
                let start = names.len();
                names.extend(sys::units(name.as_ref()));
                Entry {
                    name: start..names.len(),
                    flags: if dir { DIR } else { 0 },
                    attributes: 0,
                    allocated: size,
                    logical: size,
                    modified: 0,
                    file_id,
                }
            })
            .collect();
        t.add_children(parent, &names, &entries)
    }

    fn sample() -> (Tree, NodeId) {
        let mut t = Tree::new(&test_path(r"C:\"), true);
        let first = add(&mut t, ROOT, &[("small.txt", false, 10, 1), ("sub", true, 0, 2), ("big.bin", false, 500, 3)]);
        add(&mut t, first + 1, &[("a", false, 100, 4), ("b", false, 200, 5)]);
        t.finalize();
        (t, first)
    }

    #[test]
    fn totals_and_order() {
        let (t, first) = sample();
        assert_eq!(t.node(ROOT).size, 810);
        assert_eq!(t.node(ROOT).files, 4);
        let names: Vec<_> = t.children(ROOT).map(|c| t.name(c)).collect();
        assert_eq!(names, ["big.bin", "sub", "small.txt"]);
        assert_eq!(t.path(t.find_child(first + 1, "B").unwrap()), test_path(r"C:\sub\b"));
    }

    #[test]
    fn hard_links_count_once() {
        let mut t = Tree::new(&test_path(r"C:\"), true);
        let first = add(&mut t, ROOT, &[("sub", true, 0, 1), ("x", false, 100, 9)]);
        add(&mut t, first, &[("x2", false, 100, 9), ("y", false, 5, 8)]);
        t.finalize();
        assert_eq!(t.node(ROOT).size, 105);
        assert!(!t.node(first + 1).has(DUPLICATE), "shallowest name keeps the bytes");
        assert_eq!(t.hard_linked_bytes(ROOT), 100);
        // Removing the counted name must move the bytes to the survivor, not lose them.
        t.remove(first + 1);
        assert!(t.needs_full);
        t.finalize();
        assert_eq!(t.node(ROOT).size, 105);
        assert_eq!(t.node(first).size, 105);
        assert_eq!(t.hard_linked_bytes(ROOT), 0);
    }

    #[test]
    fn delete_and_graft() {
        let (mut t, first) = sample();
        t.remove(first + 2);
        assert_eq!(t.node(ROOT).size, 310);
        assert!(!t.is_live(first + 2));

        let old_child = t.node(first + 1).first_child;
        let mut sub = Tree::new(&test_path(r"C:\sub"), true);
        let s = add(&mut sub, ROOT, &[("deep", true, 0, 20), ("c", false, 7, 21)]);
        add(&mut sub, s, &[("d", false, 30, 22)]);
        t.graft(first + 1, sub);
        assert_eq!(t.node(ROOT).size, 47);
        assert!(!t.is_live(old_child));
        let deep = t.find_child(first + 1, "deep").unwrap();
        let d = t.find_child(deep, "d").unwrap();
        assert!(t.is_live(d));
        assert_eq!(t.path(d), test_path(r"C:\sub\deep\d"));

        t.graft(first + 1, Tree::new(&test_path(r"C:\sub"), true));
        assert_eq!(t.node(ROOT).size, 10);
        assert_eq!(t.children(first + 1).count(), 0);
    }

    fn listing(items: &[(&str, bool, u64, u64)]) -> Listing {
        let mut l = Listing::default();
        for &(name, dir, size, file_id) in items {
            let start = l.names.len();
            l.names.extend(sys::units(name.as_ref()));
            l.entries.push(Entry {
                name: start..l.names.len(),
                flags: if dir { DIR } else { 0 },
                attributes: 0,
                allocated: size,
                logical: size,
                modified: 7,
                file_id,
            });
        }
        l
    }

    /// Everything reachable, as path, size and file count.
    fn dump(t: &Tree) -> Vec<(PathBuf, u64, u32)> {
        let (mut out, mut stack) = (Vec::new(), vec![ROOT]);
        while let Some(i) = stack.pop() {
            assert!(t.is_live(i));
            let sizes: Vec<u64> = t.children(i).map(|c| t.node(c).size).collect();
            assert!(sizes.is_sorted_by(|a, b| a >= b), "children stay sorted");
            out.push((t.path(i), t.node(i).size, t.node(i).files));
            stack.extend(t.children(i));
        }
        out.sort();
        out
    }

    #[test]
    fn listings_update_in_place() {
        let (mut t, _) = sample();
        // One file grows, one vanishes, many appear; `sub` keeps its contents although it moves.
        let extra: Vec<String> = (0..20).map(|i| format!("n{i}")).collect();
        let mut now = vec![("small.txt", false, 60, 1), ("sub", true, 0, 2), ("newdir", true, 0, 50)];
        now.extend(extra.iter().enumerate().map(|(i, n)| (n.as_str(), false, 5, 100 + i as u64)));
        let a = t.apply_listing(ROOT, &listing(&now));
        assert_eq!(a.moved, 50 + 500 + 100);
        assert_eq!(a.new_dirs.iter().map(|&d| t.name(d)).collect::<Vec<_>>(), ["newdir"]);
        assert_eq!((t.node(ROOT).size, t.node(ROOT).files), (60 + 300 + 100, 23));
        assert!(t.lookup(&test_path(r"C:\sub\b")).is_some_and(|b| t.node(b).size == 200));
        assert_eq!(t.lookup(&test_path(r"c:\SUB\b")).is_some(), CASE_BLIND);
        assert!(t.lookup(&test_path(r"C:\big.bin")).is_none());
        assert!(t.lookup(&test_path(r"D:\sub")).is_none());

        // A full recount must agree with the running totals, however often things change.
        for round in 0..30u64 {
            let keep = [("sub", true, 0, 2), ("x", false, round * 3, 1000 + round), ("y", false, 9, 7)];
            t.apply_listing(ROOT, &listing(&keep[..1 + (round % 3) as usize]));
            let running = dump(&t);
            t.finalize();
            assert_eq!(running, dump(&t), "round {round}");
        }
        assert!(t.nodes.len() < 60, "slots are reused, not leaked: {}", t.nodes.len());
    }

    #[test]
    fn new_names_of_known_files_add_nothing() {
        const MB: u64 = 1 << 20;
        let mut t = Tree::new(&test_path(r"C:\"), true);
        add(&mut t, ROOT, &[("a", false, 5 * MB, 9)]);
        t.finalize();
        let a = t.apply_listing(ROOT, &listing(&[("a", false, 5 * MB, 9), ("b", false, 5 * MB, 9)]));
        assert_eq!(t.node(ROOT).size, 10 * MB);
        t.resolve_links(&a.new_files);
        assert_eq!(t.node(ROOT).size, 5 * MB);
        assert!(t.node(t.find_child(ROOT, "b").unwrap()).has(DUPLICATE));
        // A rename keeps its size.
        let a = t.apply_listing(ROOT, &listing(&[("b", false, 5 * MB, 9)]));
        t.resolve_links(&a.new_files);
        assert!(t.needs_full);
        t.finalize();
        assert_eq!(t.node(ROOT).size, 5 * MB);
    }
}
