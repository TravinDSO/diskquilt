//! Everything that depends on the operating system, behind one set of names.

use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

#[derive(Clone, Debug)]
pub struct Drive {
    pub root: PathBuf,
    pub label: String,
    pub kind: &'static str,
    pub space: Space,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bin {
    pub bytes: u64,
    pub items: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BinPolicy {
    /// The drive has no Recycle Bin, or it is switched off: deleting is permanent.
    Unavailable,
    /// Largest total the bin holds, when known.
    Limit(Option<u64>),
}

/// The FILETIME (100 ns ticks since 1601) of the Unix epoch. All times are kept as FILETIMEs.
pub const UNIX_EPOCH_FILETIME: i64 = 116_444_736_000_000_000;

#[cfg(windows)]
#[path = "sys/windows.rs"]
mod platform;
#[cfg(unix)]
#[path = "sys/unix.rs"]
mod platform;

pub use platform::*;

/// A Windows-style test path (`C:\sub\b`) as this system would write it.
#[cfg(test)]
pub fn test_path(p: &str) -> PathBuf {
    if cfg!(windows) {
        return p.into();
    }
    p.replace("C:\\", "/").replace("c:\\", "/").replace("D:\\", "/D/").replace('\\', "/").into()
}
