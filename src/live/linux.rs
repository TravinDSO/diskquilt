//! Collects changed folders with inotify, which needs a watch on every single folder.

use super::{Shared, Signal};
use crate::sys;
use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{SystemTime, UNIX_EPOCH};

const EVENTS: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_MODIFY
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW;
const HEADER: usize = size_of::<libc::inotify_event>();
/// Each watch costs about a kilobyte of memory.
const MOST: usize = 200_000;

struct Watches {
    fd: File,
    /// Watched folders, relative to the base.
    folders: HashMap<i32, Vec<u8>>,
    limit: usize,
    started: i64,
}

pub fn collect(base: &Path, shared: &Shared, send: &dyn Fn(Signal)) -> Result<(), String> {
    watch(base, shared, send).map_err(|e| e.to_string())
}

/// Watches are shared by all of a user's programs, so leave half of them to others.
fn limit() -> usize {
    let most = fs::read_to_string("/proc/sys/fs/inotify/max_user_watches");
    most.ok().and_then(|s| s.trim().parse::<usize>().ok()).map_or(4096, |n| n / 2).min(MOST)
}

fn watch(base: &Path, shared: &Shared, send: &dyn Fn(Signal)) -> io::Result<()> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut w = Watches {
        // SAFETY: the descriptor was just created and is owned by nothing else.
        fd: unsafe { File::from_raw_fd(fd) },
        folders: HashMap::new(),
        limit: limit(),
        started: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64),
    };
    w.add(base, Vec::new(), shared, false)?;
    let mut buffer = vec![0u8; 256 * 1024];
    while !shared.stop.load(Relaxed) {
        let mut poll = libc::pollfd { fd: w.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut poll, 1, 250) } <= 0 {
            continue;
        }
        let n = match w.fd.read(&mut buffer) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
            Err(e) => return Err(e),
        };
        for (id, mask, name) in events(&buffer[..n]) {
            if mask & libc::IN_Q_OVERFLOW != 0 {
                send(Signal::Missed);
            }
            if mask & libc::IN_IGNORED != 0 {
                w.folders.remove(&id);
                continue;
            }
            let Some(folder) = w.folders.get(&id).cloned() else { continue };
            if mask & libc::IN_ISDIR != 0 && mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                w.add(base, join(&folder, name), shared, true)?;
            }
            shared.pending.lock().unwrap().insert(folder);
        }
    }
    Ok(())
}

fn join(folder: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = folder.to_vec();
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

fn full(base: &Path, relative: &[u8]) -> PathBuf {
    if relative.is_empty() { base.to_path_buf() } else { base.join(OsStr::from_bytes(relative)) }
}

impl Watches {
    /// Watch a folder and all below it, staying on its volume.
    fn add(&mut self, base: &Path, relative: Vec<u8>, shared: &Shared, new: bool) -> io::Result<()> {
        let mut stack = vec![relative];
        while let Some(relative) = stack.pop() {
            if shared.stop.load(Relaxed) {
                return Ok(());
            }
            let path = full(base, &relative);
            let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else { continue };
            // SAFETY: the path is NUL-terminated.
            let id = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c_path.as_ptr(), EVENTS) };
            if id < 0 {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    // Out of watches: half a picture kept current would mislead.
                    Some(libc::ENOSPC | libc::ENOMEM) => return Err(e),
                    // Gone again, or not ours to read.
                    _ if relative.is_empty() => return Err(e),
                    _ => continue,
                }
            }
            self.folders.insert(id, relative.clone());
            if self.folders.len() > self.limit {
                return Err(io::Error::other("Too many folders to follow."));
            }
            // Read only after the watch is in place, so nothing slips through in between.
            let Ok(m) = fs::symlink_metadata(&path) else { continue };
            // The scan may have passed here before this watch existed.
            if new || m.mtime() >= self.started - 1 {
                shared.pending.lock().unwrap().insert(relative.clone());
            }
            for e in fs::read_dir(&path).into_iter().flatten().flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir())
                    && e.metadata().is_ok_and(|c| !sys::is_mount(&e.path(), m.dev(), c.dev()))
                {
                    stack.push(join(&relative, e.file_name().as_bytes()));
                }
            }
        }
        Ok(())
    }
}

/// Watch id, what happened, and the entry's name.
fn events(mut data: &[u8]) -> Vec<(i32, u32, &[u8])> {
    let mut out = Vec::new();
    while let Some((head, rest)) = data.split_at_checked(HEADER) {
        let word = |i: usize| <[u8; 4]>::try_from(&head[i * 4..i * 4 + 4]).unwrap();
        let Some((name, rest)) = rest.split_at_checked(u32::from_ne_bytes(word(3)) as usize) else { break };
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        out.push((i32::from_ne_bytes(word(0)), u32::from_ne_bytes(word(1)), &name[..end]));
        data = rest;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events() {
        let mut data = Vec::new();
        for (id, mask, name) in [(3i32, libc::IN_CREATE, &b"new.txt\0\0\0\0\0\0\0\0\0"[..]), (-1, libc::IN_Q_OVERFLOW, b"")] {
            data.extend(id.to_ne_bytes());
            data.extend(mask.to_ne_bytes());
            data.extend(0u32.to_ne_bytes());
            data.extend((name.len() as u32).to_ne_bytes());
            data.extend(name);
        }
        assert_eq!(events(&data), [(3, libc::IN_CREATE, &b"new.txt"[..]), (-1, libc::IN_Q_OVERFLOW, &b""[..])]);
        assert_eq!(events(&data[..20]), []);
    }
}
