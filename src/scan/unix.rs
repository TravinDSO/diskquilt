//! Reads folders with `readdir` and `lstat`. Sizes are the blocks a file really uses,
//! so sparse and cloud-only files count for what they take up here.

use crate::sys::{self, UNIX_EPOCH_FILETIME};
use crate::tree::{DIR, Entry, LINK};
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

// Attributes use the same bits as on Windows.
const HIDDEN: u32 = 0x2;
#[cfg(target_os = "macos")]
const SYSTEM: u32 = 0x4;
#[cfg(target_os = "macos")]
const COMPRESSED: u32 = 0x800;
const OFFLINE: u32 = 0x1000;

/// An unpopulated cloud folder holds nothing locally; listing it would download it.
pub fn is_remote(e: &Entry) -> bool {
    e.attributes & OFFLINE != 0
}

#[cfg(target_os = "macos")]
fn attributes(m: &Metadata) -> u32 {
    use std::os::macos::fs::MetadataExt;
    const UF_COMPRESSED: u32 = 0x20;
    const UF_HIDDEN: u32 = 0x8000;
    const SF_RESTRICTED: u32 = 0x8_0000;
    const SF_DATALESS: u32 = 0x4000_0000;
    [(UF_COMPRESSED, COMPRESSED), (UF_HIDDEN, HIDDEN), (SF_RESTRICTED, SYSTEM), (SF_DATALESS, OFFLINE)]
        .iter()
        .filter(|f| m.st_flags() & f.0 != 0)
        .fold(0, |a, f| a | f.1)
}

#[cfg(not(target_os = "macos"))]
fn attributes(_: &Metadata) -> u32 {
    0
}

/// Inode numbers repeat between volumes, and one scan can cover two that belong together.
fn file_id(m: &Metadata) -> u64 {
    if m.ino() == 0 { 0 } else { m.ino() ^ m.dev().wrapping_mul(0x9E37_79B9_7F4A_7C15) }
}

#[derive(Default)]
pub struct Reader {
    pub names: Vec<u8>,
    pub entries: Vec<Entry>,
}

impl Reader {
    /// Fill `names`/`entries`. On error, whatever was read before it is kept.
    pub fn read(&mut self, path: &[u8]) -> Result<(), String> {
        self.read_all(Path::new(OsStr::from_bytes(path))).map_err(|e| e.to_string())
    }

    fn read_all(&mut self, dir: &Path) -> io::Result<()> {
        self.names.clear();
        self.entries.clear();
        let device = fs::metadata(dir)?.dev();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let m = match entry.metadata() {
                Ok(m) => m,
                // Deleted since the folder was opened.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let name = entry.file_name();
            let name = name.as_bytes();
            let is_dir = m.is_dir();
            let link = m.is_symlink() || is_dir && sys::is_mount(&dir.join(entry.file_name()), device, m.dev());
            let start = self.names.len();
            self.names.extend_from_slice(name);
            self.entries.push(Entry {
                name: start..self.names.len(),
                flags: if is_dir { DIR } else { 0 } | if link { LINK } else { 0 },
                attributes: attributes(&m) | if name.starts_with(b".") { HIDDEN } else { 0 },
                allocated: if is_dir { 0 } else { m.blocks() * 512 },
                logical: m.len(),
                modified: m.mtime() * 10_000_000 + m.mtime_nsec() / 100 + UNIX_EPOCH_FILETIME,
                file_id: file_id(&m),
            });
        }
        Ok(())
    }
}
