//! Parallel directory scanner.

use crate::tree::{DENIED, DIR, LINK, Listing, NodeId, ROOT, Tree};
use crate::sys::{self, Unit};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};

#[cfg(windows)]
#[path = "scan/windows.rs"]
mod platform;
#[cfg(unix)]
#[path = "scan/unix.rs"]
mod platform;

use platform::Reader;

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub bytes: AtomicU64,
    pub cancel: AtomicBool,
    pub current: Mutex<String>,
}

struct Queue {
    /// Directories waiting to be read, with their path.
    pending: Vec<(NodeId, Vec<Unit>)>,
    active: usize,
}

/// Scan `root`. Returns `Ok(None)` if cancelled.
pub fn scan(root: &Path, progress: &Progress) -> Result<Option<Tree>, String> {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 16);
    scan_with(root, progress, workers)
}

pub fn scan_with(root: &Path, progress: &Progress, workers: usize) -> Result<Option<Tree>, String> {
    let tree = Mutex::new(Tree::new(root, sys::has_stable_file_ids(root)));
    let queue = Mutex::new(Queue { pending: vec![(ROOT, sys::raw(root))], active: 0 });
    let wake = Condvar::new();
    let root_error = Mutex::new(None);

    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let mut reader = Reader::default();
                loop {
                    let mut q = queue.lock().unwrap();
                    let (id, path) = loop {
                        if progress.cancel.load(Relaxed) {
                            wake.notify_all();
                            return;
                        }
                        if let Some(job) = q.pending.pop() {
                            q.active += 1;
                            break job;
                        }
                        if q.active == 0 {
                            wake.notify_all();
                            return;
                        }
                        q = wake.wait(q).unwrap();
                    };
                    drop(q);

                    let result = reader.read(&path);
                    let n_dirs = reader.entries.iter().filter(|e| e.flags & DIR != 0).count() as u64;
                    let bytes: u64 = reader.entries.iter().map(|e| e.allocated).sum();
                    progress.dirs.fetch_add(1, Relaxed);
                    progress.files.fetch_add(reader.entries.len() as u64 - n_dirs, Relaxed);
                    progress.bytes.fetch_add(bytes, Relaxed);
                    if let Ok(mut cur) = progress.current.try_lock() {
                        *cur = sys::raw_display(&path);
                    }

                    let first = {
                        let mut t = tree.lock().unwrap();
                        if let Err(e) = result {
                            t.nodes[id as usize].flags |= DENIED;
                            if id == ROOT {
                                *root_error.lock().unwrap() = Some(e);
                            }
                        }
                        if reader.entries.is_empty() {
                            0
                        } else {
                            t.add_children(id, &reader.names, &reader.entries)
                        }
                    };

                    let jobs: Vec<_> = reader
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| e.flags & DIR != 0 && e.flags & LINK == 0)
                        .filter(|(_, e)| !platform::is_remote(e))
                        .map(|(i, e)| {
                            let name = &reader.names[e.name.clone()];
                            let mut child = Vec::with_capacity(path.len() + name.len() + 1);
                            child.extend_from_slice(&path);
                            if child.last() != Some(&sys::SEPARATOR) {
                                child.push(sys::SEPARATOR);
                            }
                            child.extend_from_slice(name);
                            (first + i as u32, child)
                        })
                        .collect();
                    let mut q = queue.lock().unwrap();
                    q.active -= 1;
                    q.pending.extend(jobs);
                    drop(q);
                    wake.notify_all();
                }
            });
        }
    });

    if progress.cancel.load(Relaxed) {
        return Ok(None);
    }
    let mut tree = tree.into_inner().unwrap();
    if let Some(e) = root_error.into_inner().unwrap()
        && tree.nodes.len() == 1
    {
        return Err(format!("Could not read {}: {e}", root.display()));
    }
    tree.finalize();
    Ok(Some(tree))
}

/// List a single folder. Fails unless the listing is complete.
pub fn list(dir: &Path) -> Result<Listing, String> {
    let mut reader = Reader::default();
    reader.read(&sys::raw(dir))?;
    Ok(Listing { names: reader.names, entries: reader.entries })
}
