//! Finds files with identical contents. Only ever reads; deleting is up to the user.

use crate::protect::{Rules, Verdict};
use crate::tree::{DUPLICATE, LINK, NodeId, Tree};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_SEQUENTIAL_SCAN,
};

pub const MIN_SIZE: u64 = 1 << 20;
const SAMPLE: u64 = 64 * 1024;
const WORKERS: usize = 4;

#[derive(Clone, Debug, PartialEq)]
pub struct Copy {
    pub path: PathBuf,
    pub modified: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    /// Size of one copy.
    pub size: u64,
    pub files: Vec<Copy>,
}

impl Group {
    /// Space freed by keeping a single copy.
    pub fn spare(&self) -> u64 {
        self.size * (self.files.len() as u64).saturating_sub(1)
    }
}

#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

/// Files below `under` that share their size with another, largest first.
pub fn candidates(tree: &Tree, under: NodeId) -> Vec<Group> {
    // Reading an online-only file would download it.
    let remote = FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN;
    let mut files: Vec<(u64, NodeId)> = Vec::new();
    let mut stack = vec![under];
    while let Some(id) = stack.pop() {
        let n = tree.node(id);
        if n.is_dir() {
            stack.extend(tree.children(id));
        } else if n.logical >= MIN_SIZE
            && n.allocated > 0
            // Another name for the same file is not a second copy.
            && !n.has(DUPLICATE | LINK)
            && n.attributes & remote.0 == 0
        {
            files.push((n.logical, id));
        }
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    files
        .chunk_by(|a, b| a.0 == b.0)
        .filter(|g| g.len() > 1)
        .map(|g| Group {
            size: g[0].0,
            files: g.iter().map(|&(_, i)| Copy { path: tree.path(i), modified: tree.node(i).modified }).collect(),
        })
        .collect()
}

/// Compare contents, reporting each set of true duplicates as it is found.
pub fn find(mut sets: Vec<Group>, rules: &Rules, progress: &Progress, report: impl Fn(Group) + Sync) {
    // Files that may not be deleted anyway only add noise, and Windows is full of them.
    for s in &mut sets {
        s.files.retain(|f| !matches!(rules.check(&f.path, false), Verdict::Block(_)));
    }
    sets.retain(|s| s.files.len() > 1);
    progress.total.store(sets.iter().map(|s| s.size * s.files.len() as u64).sum(), Relaxed);
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..WORKERS {
            s.spawn(|| {
                while let Some(set) = sets.get(next.fetch_add(1, Relaxed)) {
                    for files in split(&set.files, set.size, progress, sample) {
                        for files in split(&files, 0, progress, |f| whole(f, progress)) {
                            report(Group { size: set.size, files });
                        }
                    }
                    if progress.cancel.load(Relaxed) {
                        return;
                    }
                }
            });
        }
    });
}

/// Partition by hash, dropping files that end up alone or can't be read.
/// `skipped` is added to the progress for each dropped file.
fn split(
    files: &[Copy],
    skipped: u64,
    progress: &Progress,
    hash: impl Fn(&Copy) -> io::Result<blake3::Hash>,
) -> Vec<Vec<Copy>> {
    let mut by_hash: HashMap<[u8; 32], Vec<Copy>> = HashMap::new();
    for f in files {
        if progress.cancel.load(Relaxed) {
            return Vec::new();
        }
        if let Ok(h) = hash(f) {
            by_hash.entry(*h.as_bytes()).or_default().push(f.clone());
        }
    }
    let same: Vec<_> = by_hash.into_values().filter(|g| g.len() > 1).collect();
    let kept: usize = same.iter().map(Vec::len).sum();
    progress.done.fetch_add(skipped * (files.len() - kept) as u64, Relaxed);
    same
}

fn open(f: &Copy) -> io::Result<File> {
    use std::os::windows::ffi::OsStringExt;
    let path = std::ffi::OsString::from_wide(&crate::win::extended(&f.path));
    OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_NO_RECALL.0 | FILE_FLAG_SEQUENTIAL_SCAN.0).open(path)
}

/// First and last 64 KB, enough to tell most files apart.
fn sample(f: &Copy) -> io::Result<blake3::Hash> {
    let mut file = open(f)?;
    let mut h = blake3::Hasher::new();
    let mut buf = Vec::with_capacity(SAMPLE as usize);
    file.by_ref().take(SAMPLE).read_to_end(&mut buf)?;
    h.update(&buf);
    file.seek(SeekFrom::End(-(SAMPLE as i64)))?;
    buf.clear();
    file.take(SAMPLE).read_to_end(&mut buf)?;
    h.update(&buf);
    Ok(h.finalize())
}

fn whole(f: &Copy, progress: &Progress) -> io::Result<blake3::Hash> {
    let mut file = open(f)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0; 1 << 20];
    loop {
        if progress.cancel.load(Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match file.read(&mut buf)? {
            0 => return Ok(h.finalize()),
            n => {
                h.update(&buf[..n]);
                progress.done.fetch_add(n as u64, Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    #[test]
    fn finds_only_true_copies() {
        let dir = std::env::temp_dir().join(format!("diskquilt-dupes-{}", std::process::id()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        let mut data = vec![7u8; 3 << 20];
        fs::write(dir.join("a.bin"), &data).unwrap();
        fs::write(dir.join(r"sub\copy.bin"), &data).unwrap();
        fs::hard_link(dir.join("a.bin"), dir.join("same-file.bin")).unwrap();
        fs::write(dir.join("small1"), b"x").unwrap();
        fs::write(dir.join("small2"), b"x").unwrap();
        // Same size, head and tail; differs only in the middle.
        data[1 << 20] = 8;
        fs::write(dir.join("almost.bin"), &data).unwrap();

        let tree = crate::scan::scan(&dir, &Default::default()).unwrap().unwrap();
        let sets = candidates(&tree, crate::tree::ROOT);
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0].files.len(), 3, "hard link counted as one file");
        let (progress, found) = (Progress::default(), Mutex::new(Vec::new()));
        let rules = Rules::new(|_| None, vec![]);
        find(sets.clone(), &rules, &progress, |g| found.lock().unwrap().push(g));
        let found = found.into_inner().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].spare(), 3 << 20);
        assert!(!found[0].files.iter().any(|f| f.path.ends_with("almost.bin")));
        assert_eq!(progress.done.load(Relaxed), progress.total.load(Relaxed));

        // Protected files are never offered.
        let sub = dir.join("sub");
        let guarded = Rules::new(|v| (v == "SystemRoot").then(|| sub.clone()), vec![]);
        find(sets, &guarded, &Progress::default(), |g| {
            assert!(!g.files.iter().any(|f| f.path.starts_with(&sub)));
        });
        fs::remove_dir_all(&dir).unwrap();
    }
}
