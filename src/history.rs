//! Remembers folder sizes from earlier scans, to show what grew.
//!
//! Sizes are stored for items of at least 1 MB. Smaller ones leave only a short
//! fingerprint, enough to tell "grew" from "new", so a full drive takes megabytes. Snapshots never leave this computer.

use crate::sys::{self, CASE_BLIND, UNIX_EPOCH_FILETIME, Unit};
use crate::tree::{NodeId, ROOT, Tree};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::{fs, io};

pub const MIN_SIZE: u64 = 1 << 20;
const MAGIC: &[u8; 4] = b"DQS2";
const KEEP: usize = 12;

fn fnv(units: impl IntoIterator<Item = u16>) -> u64 {
    units.into_iter().fold(0xcbf2_9ce4_8422_2325, |h, c| (h ^ c as u64).wrapping_mul(0x0100_0000_01b3))
}

/// Names are stored in 16-bit units on every system.
fn wide(name: &[Unit]) -> impl Iterator<Item = u16> + '_ {
    name.iter().map(|&c| u32::from(c) as u16)
}

pub fn default_dir() -> Option<PathBuf> {
    sys::data_dir().map(|d| d.join("history"))
}

/// One stored scan.
#[derive(Clone, Debug, PartialEq)]
pub struct Stamp {
    file: PathBuf,
    /// FILETIME of the scan.
    pub time: i64,
    /// Administrators see more folders, so only like should be compared with like.
    pub admin: bool,
}

fn prefix(base: &Path) -> String {
    let name = base.to_string_lossy();
    let name = if CASE_BLIND { name.to_lowercase() } else { name.into_owned() };
    format!("{:016x}", fnv(name.encode_utf16()))
}

/// Stored scans of `base`, newest first.
pub fn list(dir: &Path, base: &Path) -> Vec<Stamp> {
    let prefix = prefix(base);
    let mut found: Vec<Stamp> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let mut parts = name.strip_suffix(".dqs")?.split('-');
            if parts.next()? != prefix {
                return None;
            }
            Some(Stamp { time: parts.next()?.parse().ok()?, admin: parts.next()? == "a", file: e.path() })
        })
        .collect();
    found.sort_by_key(|s| std::cmp::Reverse(s.time));
    found
}

/// Store the current sizes and drop snapshots that are no longer useful.
pub fn save(dir: &Path, tree: &Tree, time: i64, admin: bool) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut out = MAGIC.to_vec();
    let mut queue: Vec<(NodeId, u32)> = vec![(ROOT, 0)];
    let mut at = 0;
    while at < queue.len() {
        let (id, parent) = queue[at];
        let name = if id == ROOT { &[][..] } else { tree.name_units(id) };
        out.extend(parent.to_le_bytes());
        out.extend(tree.node(id).size.to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(wide(name).flat_map(u16::to_le_bytes));
        let me = at as u32;
        let mut small = Vec::new();
        for c in tree.children(id) {
            if tree.node(c).size >= MIN_SIZE {
                queue.push((c, me));
            } else {
                small.push(fnv(wide(tree.name_units(c))) as u32);
            }
        }
        small.sort_unstable();
        out.extend((small.len() as u32).to_le_bytes());
        out.extend(small.iter().flat_map(|h| h.to_le_bytes()));
        at += 1;
    }
    let file = dir.join(format!("{}-{time}-{}.dqs", prefix(&tree.base), if admin { "a" } else { "u" }));
    let partial = file.with_extension("tmp");
    fs::write(&partial, out)?;
    fs::rename(&partial, &file)?;

    for old in superseded(&list(dir, &tree.base)) {
        let _ = fs::remove_file(&old.file);
    }
    Ok(())
}

/// Today's scans all stay; earlier days keep their last one; `KEEP` in total.
fn superseded(newest_first: &[Stamp]) -> Vec<Stamp> {
    const DAY: i64 = 86_400 * 10_000_000;
    let Some(first) = newest_first.first() else { return Vec::new() };
    let mut seen = HashSet::new();
    let mut kept = 0;
    newest_first
        .iter()
        .filter(|s| {
            let day = s.time / DAY;
            let keep = kept < KEEP && (day == first.time / DAY || seen.insert((day, s.admin)));
            kept += keep as usize;
            !keep
        })
        .cloned()
        .collect()
}

pub struct Snapshot {
    sizes: Vec<u64>,
    /// (parent entry, name hash) to entry.
    index: HashMap<(u32, u64), u32>,
    /// Sorted fingerprints of each entry's small items, as ranges of `small`.
    small_of: Vec<std::ops::Range<usize>>,
    small: Vec<u32>,
}

impl Stamp {
    pub fn load(&self) -> io::Result<Snapshot> {
        parse(&fs::read(&self.file)?).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "damaged snapshot"))
    }
}

fn parse(data: &[u8]) -> Option<Snapshot> {
    let mut rest = data.strip_prefix(MAGIC)?;
    let mut s = Snapshot { sizes: Vec::new(), index: HashMap::new(), small_of: Vec::new(), small: Vec::new() };
    while !rest.is_empty() {
        let (head, tail) = rest.split_at_checked(14)?;
        let parent = u32::from_le_bytes(head[..4].try_into().ok()?);
        let size = u64::from_le_bytes(head[4..12].try_into().ok()?);
        let bytes = u16::from_le_bytes(head[12..].try_into().ok()?) as usize * 2;
        let (name, tail) = tail.split_at_checked(bytes)?;
        let me = s.sizes.len() as u32;
        if me > 0 {
            let hash = fnv(name.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)));
            s.index.insert((parent, hash), me);
        }
        s.sizes.push(size);
        let (n, tail) = tail.split_at_checked(4)?;
        let n = u32::from_le_bytes(n.try_into().ok()?) as usize;
        let (small, tail) = tail.split_at_checked(n.checked_mul(4)?)?;
        s.small_of.push(s.small.len()..s.small.len() + n);
        s.small.extend(small.as_chunks::<4>().0.iter().map(|h| u32::from_le_bytes(*h)));
        rest = tail;
    }
    (!s.sizes.is_empty()).then_some(s)
}

/// Size changes of at least 1 MB between a snapshot and the current tree.
#[derive(Default)]
pub struct Growth {
    delta: HashMap<NodeId, i64>,
    fresh: HashSet<NodeId>,
}

impl Growth {
    pub fn compare(tree: &Tree, old: &Snapshot) -> Self {
        let mut g = Growth::default();
        // Without an entry, the folder existed but was too small to have been stored.
        let mut stack = vec![(ROOT, Some(0u32))];
        while let Some((id, entry)) = stack.pop() {
            let before = entry.map_or(0, |e| old.sizes[e as usize]);
            let delta = tree.node(id).size as i64 - before as i64;
            if delta.unsigned_abs() >= MIN_SIZE {
                g.delta.insert(id, delta);
            }
            if !tree.node(id).is_dir() {
                continue;
            }
            for c in tree.children(id) {
                let hash = fnv(wide(tree.name_units(c)));
                let known = entry.and_then(|e| old.index.get(&(e, hash)));
                if known.is_some() {
                    stack.push((c, known.copied()));
                } else if tree.node(c).size >= MIN_SIZE {
                    let was_small = entry
                        .is_none_or(|e| old.small[old.small_of[e as usize].clone()].binary_search(&(hash as u32)).is_ok());
                    if was_small {
                        stack.push((c, None));
                    } else {
                        g.delta.insert(c, tree.node(c).size as i64);
                        g.fresh.insert(c);
                    }
                }
            }
        }
        g
    }

    /// Bytes gained or lost; everything inside a new folder is new.
    pub fn delta(&self, tree: &Tree, id: NodeId) -> i64 {
        match self.delta.get(&id) {
            Some(&d) => d,
            None if self.is_new(tree, id) => tree.node(id).size as i64,
            None => 0,
        }
    }

    pub fn is_new(&self, tree: &Tree, mut id: NodeId) -> bool {
        while id != ROOT {
            if self.fresh.contains(&id) {
                return true;
            }
            id = tree.node(id).parent;
        }
        false
    }

    /// The places responsible for the biggest changes: follow a change down the
    /// tree for as long as a few items inside explain most of it.
    pub fn biggest(&self, tree: &Tree, limit: usize) -> Vec<(NodeId, i64)> {
        let mut out = Vec::new();
        let mut stack = vec![ROOT];
        while let Some(id) = stack.pop() {
            let own = self.delta.get(&id).copied().unwrap_or(0);
            let mut inside: Vec<NodeId> = if self.fresh.contains(&id) || !tree.node(id).is_dir() {
                Vec::new()
            } else {
                tree.children(id).filter(|c| self.delta.contains_key(c)).collect()
            };
            inside.sort_by_key(|c| std::cmp::Reverse(self.delta[c].unsigned_abs()));
            let explained: i64 = inside.iter().map(|c| self.delta[c]).sum();
            // What changed here directly, such as many small files or something deleted.
            let rest = own - explained;
            let shown = if inside.is_empty() { own } else { rest };
            if shown.unsigned_abs() >= MIN_SIZE.max(own.unsigned_abs() / 4) {
                out.push((id, shown));
            }
            stack.extend(inside);
        }
        out.sort_by_key(|&(id, d)| (std::cmp::Reverse(d.unsigned_abs()), id));
        out.truncate(limit);
        out
    }
}

/// Current time as a FILETIME.
pub fn now() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (since.as_nanos() / 100) as i64 + UNIX_EPOCH_FILETIME
}

/// On Windows, `C:\` and `c:\` are the same place.
pub fn same_base(a: &Path, b: &Path) -> bool {
    a == b || CASE_BLIND && a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::test_path;
    use crate::tree::tests::add;

    const MB: u64 = 1 << 20;

    fn tree(video: u64, extra: bool) -> Tree {
        let mut t = Tree::new(&test_path(r"C:\"), false);
        let mut top = vec![("media", true, 0, 0), ("same", false, 50 * MB, 0), ("tiny", false, 9, 0)];
        if extra {
            top.push(("new", true, 0, 0));
        }
        let d = add(&mut t, ROOT, &top);
        add(&mut t, d, &[("video", false, video, 0), ("logs", true, 0, 0)]);
        if extra {
            add(&mut t, d + 3, &[("a", false, 20 * MB, 0)]);
        }
        t.finalize();
        t
    }

    #[test]
    fn round_trip_and_growth() {
        let dir = std::env::temp_dir().join(format!("diskquilt-history-{}", std::process::id()));
        save(&dir, &tree(10 * MB, false), 1000, false).unwrap();
        let stamps = list(&dir, &test_path(r"c:\"));
        assert_eq!(stamps.len(), 1);
        assert!(list(&dir, &test_path(r"D:\")).is_empty());
        let old = stamps[0].load().unwrap();
        fs::remove_dir_all(&dir).unwrap();

        let now = tree(40 * MB, true);
        let g = Growth::compare(&now, &old);
        let media = now.find_child(ROOT, "media").unwrap();
        let video = now.find_child(media, "video").unwrap();
        let new = now.find_child(ROOT, "new").unwrap();
        let a = now.find_child(new, "a").unwrap();
        assert_eq!(g.delta(&now, ROOT), 50 * MB as i64);
        assert_eq!(g.delta(&now, video), 30 * MB as i64);
        assert_eq!(g.delta(&now, now.find_child(ROOT, "same").unwrap()), 0);
        assert!(g.is_new(&now, a) && !g.is_new(&now, video));
        assert_eq!(g.delta(&now, a), 20 * MB as i64);
        assert_eq!(g.biggest(&now, 9), [(video, 30 * MB as i64), (new, 20 * MB as i64)]);

        // Going back: the vanished folder shows up as a loss where it used to be.
        let dir = dir.with_extension("back");
        save(&dir, &now, 2000, false).unwrap();
        let then = list(&dir, &test_path(r"C:\"))[0].load().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        let back = tree(40 * MB, false);
        assert_eq!(Growth::compare(&back, &then).biggest(&back, 9), [(ROOT, -20 * MB as i64)]);
    }

    #[test]
    fn small_items_that_grow_are_not_new() {
        let build = |log: u64| {
            let mut t = Tree::new(&test_path(r"C:\"), false);
            let d = add(&mut t, ROOT, &[("app", true, 0, 0), ("big", false, 9 * MB, 0)]);
            add(&mut t, d, &[("log", false, log, 0)]);
            t.finalize();
            t
        };
        let dir = std::env::temp_dir().join(format!("diskquilt-small-{}", std::process::id()));
        save(&dir, &build(10), 1, false).unwrap();
        let old = list(&dir, &test_path(r"C:\"))[0].load().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        let now = build(8 * MB);
        let log = now.lookup(&test_path(r"C:\app\log")).unwrap();
        let g = Growth::compare(&now, &old);
        assert_eq!(g.biggest(&now, 9), [(log, 8 * MB as i64)]);
        assert!(!g.is_new(&now, log));
    }

    #[test]
    fn damaged_files_are_rejected() {
        assert!(parse(b"nope").is_none());
        assert!(parse(b"DQS2").is_none());
        assert!(parse(b"DQS2\0\0\0").is_none());
    }

    #[test]
    fn thins_old_snapshots() {
        const DAY: i64 = 86_400 * 10_000_000;
        let at = |t| Stamp { file: PathBuf::new(), time: t, admin: false };
        let all = [at(9 * DAY + 5), at(9 * DAY + 1), at(8 * DAY + 7), at(8 * DAY + 2), at(3 * DAY)];
        assert_eq!(superseded(&all), [at(8 * DAY + 2)]);
        let many: Vec<_> = (0..20).rev().map(|d| at(d * DAY)).collect();
        assert_eq!(superseded(&many).len(), 8);
    }
}
