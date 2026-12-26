//! Reads folders with `GetFileInformationByHandleEx`, which returns the allocated size
//! and file id of every entry without opening the files. Sparse, compressed and
//! cloud-only files are therefore sized by what they really use.

use crate::tree::{DIR, Entry, LINK};
use std::os::windows::ffi::OsStrExt;
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, WIN32_ERROR};
use windows::Win32::Storage::FileSystem::*;
use windows::core::PCWSTR;

const REPARSE_NAME_SURROGATE: u32 = 0x2000_0000;
const BUFFER_WORDS: usize = 128 * 1024 / 8;

/// An unpopulated cloud folder holds nothing locally; listing it would download it.
pub fn is_remote(e: &Entry) -> bool {
    e.attributes & FILE_ATTRIBUTE_RECALL_ON_OPEN.0 != 0
}

pub struct Reader {
    buffer: Vec<u64>,
    pub names: Vec<u16>,
    pub entries: Vec<Entry>,
}

impl Default for Reader {
    fn default() -> Self {
        Reader { buffer: vec![0; BUFFER_WORDS], names: Vec::new(), entries: Vec::new() }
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

impl Reader {
    /// Fill `names`/`entries`. On error, whatever was read before it is kept.
    pub fn read(&mut self, path: &[u16]) -> Result<(), String> {
        self.read_all(path).map_err(|e| e.message())
    }

    fn read_all(&mut self, path: &[u16]) -> windows::core::Result<()> {
        self.names.clear();
        self.entries.clear();
        let mut z = path.to_vec();
        z.push(0);
        let handle = Handle(unsafe {
            CreateFileW(
                PCWSTR(z.as_ptr()),
                FILE_LIST_DIRECTORY.0 | SYNCHRONIZE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
                None,
            )?
        });
        loop {
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    handle.0,
                    FileIdBothDirectoryInfo,
                    self.buffer.as_mut_ptr().cast(),
                    (self.buffer.len() * 8) as u32,
                )
            };
            if let Err(e) = ok {
                return match WIN32_ERROR::from_error(&e) {
                    Some(ERROR_NO_MORE_FILES | ERROR_FILE_NOT_FOUND) => Ok(()),
                    // Some network and third-party file systems lack this query.
                    _ if self.entries.is_empty() => self.read_portable(path).map_err(|_| e),
                    _ => Err(e),
                };
            }
            self.parse();
        }
    }

    fn parse(&mut self) {
        let base = self.buffer.as_ptr().cast::<u8>();
        let len = self.buffer.len() * 8;
        let name_at = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
        let mut at = 0;
        while at + size_of::<FILE_ID_BOTH_DIR_INFO>() <= len {
            // SAFETY: the header is in bounds (checked above) and the name is bounds-checked below.
            let info = unsafe { base.add(at).cast::<FILE_ID_BOTH_DIR_INFO>().read_unaligned() };
            let units = info.FileNameLength as usize / 2;
            if at + name_at + units * 2 > len {
                break;
            }
            let name = unsafe { std::slice::from_raw_parts(base.add(at + name_at).cast::<u16>(), units) };
            self.push(
                name,
                info.FileAttributes,
                info.EaSize, // holds the reparse tag for reparse points
                info.AllocationSize as u64,
                info.EndOfFile as u64,
                info.LastWriteTime,
                info.FileId as u64,
            );
            if info.NextEntryOffset == 0 {
                break;
            }
            at += info.NextEntryOffset as usize;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push(&mut self, name: &[u16], attributes: u32, tag: u32, allocated: u64, logical: u64, modified: i64, id: u64) {
        const DOT: u16 = b'.' as u16;
        if name == [DOT] || name == [DOT, DOT] {
            return;
        }
        let dir = attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        let link = attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 && tag & REPARSE_NAME_SURROGATE != 0;
        let start = self.names.len();
        self.names.extend_from_slice(name);
        self.entries.push(Entry {
            name: start..self.names.len(),
            flags: if dir { DIR } else { 0 } | if link { LINK } else { 0 },
            attributes,
            allocated: if dir { 0 } else { allocated },
            logical,
            modified,
            file_id: id,
        });
    }

    fn read_portable(&mut self, path: &[u16]) -> std::io::Result<()> {
        use std::os::windows::{ffi::OsStringExt, fs::MetadataExt};
        for entry in std::fs::read_dir(std::ffi::OsString::from_wide(path))? {
            let entry = entry?;
            let meta = entry.metadata()?;
            let name: Vec<u16> = entry.file_name().encode_wide().collect();
            let tag = if meta.file_type().is_symlink() { REPARSE_NAME_SURROGATE } else { 0 };
            let size = meta.file_size();
            self.push(&name, meta.file_attributes(), tag, size, size, meta.last_write_time() as i64, 0);
        }
        Ok(())
    }
}
