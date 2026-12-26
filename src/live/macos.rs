//! Collects changed folders with FSEvents, which covers a whole tree.

use super::{Shared, Signal};
use crate::sys;
use notify::{EventKind, RecursiveMode, Watcher};
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

/// The startup disk's own files may be reported under this second name.
const DATA: &str = "/System/Volumes/Data";

pub fn collect(base: &Path, shared: &Shared, send: &dyn Fn(Signal)) -> Result<(), String> {
    let (tx, rx) = channel();
    let mut watcher = notify::recommended_watcher(tx).map_err(|e| e.to_string())?;
    watcher.watch(base, RecursiveMode::Recursive).map_err(|e| e.to_string())?;
    while !shared.stop.load(Relaxed) {
        let event = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Ok(e)) => e,
            Ok(Err(e)) => return Err(e.to_string()),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Err("The system stopped reporting changes.".into()),
        };
        if event.need_rescan() {
            send(Signal::Missed);
        }
        if matches!(event.kind, EventKind::Access(_)) {
            continue;
        }
        let mut pending = shared.pending.lock().unwrap();
        for path in &event.paths {
            let path = match path.strip_prefix(DATA) {
                Ok(rest) if !base.starts_with(DATA) => &Path::new("/").join(rest),
                _ => path,
            };
            if let Some(dir) = path.parent().and_then(|p| p.strip_prefix(base).ok()) {
                pending.insert(sys::units(dir.as_os_str()));
            }
        }
    }
    Ok(())
}
