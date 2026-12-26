//! A socket file in a folder only this user can enter.

use super::Refused;
use crate::sys;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub type Stream = UnixStream;

fn is_ours(m: &fs::Metadata) -> bool {
    m.uid() == unsafe { libc::getuid() }
}

pub fn default_address() -> String {
    // Found without environment variables, which an assistant may not pass on.
    let runtime = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
    let dir = match fs::symlink_metadata(&runtime) {
        Ok(m) if m.is_dir() && is_ours(&m) => runtime,
        _ => sys::data_dir().unwrap_or_default(),
    };
    dir.join("diskquilt.sock").to_string_lossy().into_owned()
}

#[cfg(test)]
pub fn test_address() -> String {
    let dir = std::env::temp_dir().join(format!("diskquilt-socket-{}", std::process::id()));
    dir.join("s").to_string_lossy().into_owned()
}

/// The lock file lives as long as the listener and shows who came first.
fn bind(path: &Path) -> io::Result<(UnixListener, File)> {
    let dir = path.parent().filter(|d| d.is_absolute()).ok_or(ErrorKind::NotFound)?;
    if !dir.is_dir() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    if !is_ours(&fs::metadata(dir)?) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let lock = File::create(path.with_extension("lock"))?;
    lock.try_lock().map_err(io::Error::from)?;
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok((listener, lock))
}

/// Whether the program at the other end belongs to this user.
fn is_own(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let own = unsafe { libc::getuid() };
    #[cfg(target_os = "macos")]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: a valid socket and two valid pointers.
        unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) == 0 && uid == own }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut peer = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the buffer is a `ucred` and `len` is its size.
        let ok = unsafe {
            let out = (&raw mut peer).cast();
            libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, out, &mut len) == 0
        };
        ok && peer.uid == own
    }
}

/// Hand over each client. Returns at once if another window already listens.
pub fn listen(address: &str, mut accept: impl FnMut(Stream)) {
    let Ok((listener, _lock)) = bind(Path::new(address)) else { return };
    for stream in listener.incoming() {
        match stream {
            Ok(s) if is_own(&s) => accept(s),
            Ok(_) => {}
            // Such as too many open files: wait for it to pass.
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
}

pub fn connect(address: &str) -> Result<Stream, Refused> {
    match UnixStream::connect(address) {
        Ok(s) if is_own(&s) => Ok(s),
        Ok(_) => Err(Refused::Never("DiskQuilt is running as another user, so it can't be reached from here.".into())),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Err(Refused::Busy),
        Err(_) => Err(Refused::Absent),
    }
}

/// Keep the window open when the assistant's terminal closes or is interrupted.
pub fn detach(command: &mut Command) {
    command.process_group(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_listens_and_leftovers_are_replaced() {
        let dir = std::env::temp_dir().join(format!("diskquilt-bind-{}", std::process::id()));
        let path = dir.join("s");
        let first = bind(&path).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert!(bind(&path).is_err(), "a second window must not take over");
        assert!(connect(path.to_str().unwrap()).is_ok());
        // Dropping leaves the socket file behind, as a crash would.
        drop(first);
        assert!(path.exists() && matches!(connect(path.to_str().unwrap()), Err(Refused::Absent)));
        assert!(bind(&path).is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }
}
