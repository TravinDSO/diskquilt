//! Collects changed folders with `ReadDirectoryChangesW`, which covers a whole tree.

use super::{Shared, Signal};
use crate::sys;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::core::PCWSTR;

const BUFFER_WORDS: usize = 256 * 1024 / 4;

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn collect(base: &Path, shared: &Shared, send: &dyn Fn(Signal)) -> Result<(), String> {
    watch(base, shared, send).map_err(|e| e.message())
}

fn watch(base: &Path, shared: &Shared, send: &dyn Fn(Signal)) -> windows::core::Result<()> {
    let mut path = sys::raw(base);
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
}
