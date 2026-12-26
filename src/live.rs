//! Follows changes under a folder, so the picture stays current without rescanning.
//!
//! One thread collects which folders changed; another re-lists them every couple
//! of seconds, which folds bursts of activity into one small update.

use crate::scan;
use crate::tree::Listing;
use crate::win;
use std::collections::HashSet;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::core::PCWSTR;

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
const BUFFER_WORDS: usize = 256 * 1024 / 4;

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    ready: AtomicBool,
    /// Changed folders, relative to the watched one.
    pending: Mutex<HashSet<Vec<u16>>>,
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
            if collect(&b, &s, &*tx).is_err() && !s.stop.load(Relaxed) {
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
        use std::os::windows::ffi::OsStrExt;
        if let Ok(rel) = dir.strip_prefix(&self.1) {
            self.0.pending.lock().unwrap().insert(rel.as_os_str().encode_wide().collect());
        }
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn collect(base: &Path, shared: &Shared, send: &dyn Fn(Signal)) -> windows::core::Result<()> {
    let mut path = win::extended(base);
    path.push(0);
    let dir = Handle(unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )?
    });
    let event = Handle(unsafe { CreateEventW(None, true, false, None)? });
    let mut buffer = vec![0u32; BUFFER_WORDS];
    loop {
        let mut io = OVERLAPPED { hEvent: event.0, ..Default::default() };
        let mut len = 0u32;
        unsafe {
            ResetEvent(event.0)?;
            ReadDirectoryChangesW(
                dir.0,
                buffer.as_mut_ptr().cast(),
                (BUFFER_WORDS * 4) as u32,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE,
                None,
                Some(&mut io),
                None,
            )?;
            while WaitForSingleObject(event.0, 250) != WAIT_OBJECT_0 {
                if shared.stop.load(Relaxed) {
                    // The kernel owns `buffer` and `io` until the cancelled request has finished.
                    let _ = CancelIoEx(dir.0, Some(&io));
                    let _ = GetOverlappedResult(dir.0, &io, &mut len, true);
                    return Ok(());
                }
            }
            GetOverlappedResult(dir.0, &io, &mut len, false)?;
        }
        if shared.stop.load(Relaxed) {
            return Ok(());
        }
        if len == 0 {
            send(Signal::Missed);
            continue;
        }
        let words = &buffer[..(len as usize).div_ceil(4)];
        let changed = parents(words);
        shared.pending.lock().unwrap().extend(changed);
    }
}

/// Folders containing the entries of a FILE_NOTIFY_INFORMATION list.
fn parents(words: &[u32]) -> HashSet<Vec<u16>> {
    let mut out = HashSet::new();
    let mut at = 0;
    while let Some(&[next, _action, bytes]) = words.get(at..at + 3) {
        let units = bytes as usize / 2;
        let Some(raw) = words.get(at + 3..at + 3 + units.div_ceil(2)) else { break };
        let mut name: Vec<u16> = raw.iter().flat_map(|w| [*w as u16, (*w >> 16) as u16]).take(units).collect();
        name.truncate(name.iter().rposition(|&c| c == b'\\' as u16).unwrap_or(0));
        out.insert(name);
        if next == 0 {
            break;
        }
        at += next as usize / 4;
    }
    out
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
        let batch: Vec<Vec<u16>> = {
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
            .map(|rel| if rel.is_empty() { base.to_path_buf() } else { base.join(OsString::from_wide(&rel)) })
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
    fn parses_notifications() {
        let mut words = Vec::new();
        let names = [r"a\b\new.txt", "top.txt", r"a\b\old"];
        for (i, n) in names.iter().enumerate() {
            let u: Vec<u16> = n.encode_utf16().collect();
            let body: Vec<u32> = u.chunks(2).map(|c| c[0] as u32 | (*c.get(1).unwrap_or(&0) as u32) << 16).collect();
            let next = if i + 1 == names.len() { 0 } else { (3 + body.len() as u32) * 4 };
            words.extend([next, 1, u.len() as u32 * 2]);
            words.extend(body);
        }
        let want: HashSet<Vec<u16>> = [r"a\b".encode_utf16().collect(), Vec::new()].into();
        assert_eq!(parents(&words), want);
        assert!(parents(&[]).is_empty());
    }

    #[test]
    fn reports_real_changes() {
        let base = std::env::temp_dir().join(format!("diskquilt-live-{}", std::process::id()));
        std::fs::create_dir_all(base.join("sub")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let w = Watcher::start(&base, move |s| drop(tx.lock().unwrap().send(s)));
        w.ready();
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(base.join(r"sub\file.bin"), vec![1; 5000]).unwrap();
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
