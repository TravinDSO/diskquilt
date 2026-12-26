//! Follows changes under a folder, so the picture stays current without rescanning.
//!
//! One thread collects which folders changed; another re-lists them every couple
//! of seconds, which folds bursts of activity into one small update.

use crate::scan;
use crate::tree::Listing;
use crate::sys::{self, Unit};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(windows)]
#[path = "live/windows.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "live/macos.rs"]
mod platform;
#[cfg(all(unix, not(target_os = "macos")))]
#[path = "live/linux.rs"]
mod platform;

pub enum Signal {
    /// Fresh listings of folders whose contents changed.
    Updates(Vec<(PathBuf, Listing)>),
    /// Too much happened at once and some changes were lost.
    Missed,
    /// This location can't report changes.
    Unavailable,
}

const TICK: Duration = Duration::from_secs(2);
const PER_TICK: usize = 3000;

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    ready: AtomicBool,
    /// Changed folders, relative to the watched one.
    pending: Mutex<HashSet<Vec<Unit>>>,
}

/// Stops watching when dropped.
pub struct Watcher(Arc<Shared>, PathBuf);

impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.stop.store(true, Relaxed);
    }
}

impl Watcher {
    /// Collecting starts at once; signals are held back until [`Watcher::ready`].
    pub fn start(base: &Path, send: impl Fn(Signal) + Send + Sync + 'static) -> Self {
        let shared = Arc::new(Shared::default());
        let send = Arc::new(send);
        let (s, b, tx) = (shared.clone(), base.to_path_buf(), send.clone());
        std::thread::spawn(move || {
            if platform::collect(&b, &s, &*tx).is_err() && !s.stop.load(Relaxed) {
                tx(Signal::Unavailable);
            }
        });
        let (s, b) = (shared.clone(), base.to_path_buf());
        std::thread::spawn(move || relist(&b, &s, &*send));
        Watcher(shared, base.to_path_buf())
    }

    pub fn ready(&self) {
        self.0.ready.store(true, Relaxed);
    }

    /// Look at a folder again on the next round.
    pub fn retry(&self, dir: &Path) {
        if let Ok(rel) = dir.strip_prefix(&self.1) {
            self.0.pending.lock().unwrap().insert(sys::units(rel.as_os_str()));
        }
    }
}

fn relist(base: &Path, shared: &Shared, send: &dyn Fn(Signal)) {
    loop {
        for _ in 0..TICK.as_millis() / 100 {
            std::thread::sleep(Duration::from_millis(100));
            if shared.stop.load(Relaxed) {
                return;
            }
        }
        if !shared.ready.load(Relaxed) {
            continue;
        }
        let batch: Vec<Vec<Unit>> = {
            let mut pending = shared.pending.lock().unwrap();
            let some: Vec<_> = pending.iter().take(PER_TICK).cloned().collect();
            some.iter().for_each(|p| {
                pending.remove(p);
            });
            some
        };
        // A folder that is gone or closed to us is covered by its parent's listing.
        let updates: Vec<_> = batch
            .into_iter()
            .map(|rel| if rel.is_empty() { base.to_path_buf() } else { base.join(sys::from_units(&rel)) })
            .filter_map(|dir| scan::list(&dir).ok().map(|l| (dir, l)))
            .collect();
        if !updates.is_empty() {
            send(Signal::Updates(updates));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_real_changes() {
        let base = sys::resolve(std::env::temp_dir()).join(format!("diskquilt-live-{}", std::process::id()));
        std::fs::create_dir_all(base.join("sub")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let w = Watcher::start(&base, move |s| drop(tx.lock().unwrap().send(s)));
        w.ready();
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(base.join("sub/file.bin"), vec![1; 5000]).unwrap();
        let mut seen = false;
        while let Ok(Signal::Updates(u)) = rx.recv_timeout(Duration::from_secs(8)) {
            seen = u.iter().any(|(d, l)| d.ends_with("sub") && l.entries.len() == 1 && l.entries[0].logical == 5000);
            if seen {
                break;
            }
        }
        drop(w);
        let _ = std::fs::remove_dir_all(&base);
        assert!(seen, "the new file was never reported");
    }
}
