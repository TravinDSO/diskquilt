//! A named pipe, whose default permissions let only the same user write to it.

use super::Refused;
use std::fs::{File, OpenOptions};
use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
use std::process::Command;
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::*;
use windows::core::HSTRING;

pub type Stream = File;

pub fn default_address() -> String {
    format!(r"\\.\pipe\DiskQuilt-{}", std::env::var("USERNAME").unwrap_or_default())
}

#[cfg(test)]
pub fn test_address() -> String {
    format!(r"\\.\pipe\DiskQuilt-test-{}", std::process::id())
}

/// Hand over each client. Returns at once if another window already listens.
pub fn listen(address: &str, mut accept: impl FnMut(Stream)) {
    let name = HSTRING::from(address);
    // Claiming the first instance keeps another program from posing as this one.
    let mut mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE;
    loop {
        let handle = unsafe {
            CreateNamedPipeW(
                &name,
                mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                None,
            )
        };
        if handle.is_invalid() {
            return;
        }
        mode = PIPE_ACCESS_DUPLEX;
        // SAFETY: the handle was just created and is owned by nothing else.
        let owned = unsafe { OwnedHandle::from_raw_handle(handle.0 as RawHandle) };
        if let Err(e) = unsafe { ConnectNamedPipe(handle, None) }
            && e.code() != ERROR_PIPE_CONNECTED.to_hresult()
        {
            continue;
        }
        accept(File::from(owned));
    }
}

pub fn connect(address: &str) -> Result<Stream, Refused> {
    let code = |e: &std::io::Error| e.raw_os_error().unwrap_or(0) as u32;
    OpenOptions::new().read(true).write(true).open(address).map_err(|e| match code(&e) {
        c if c == ERROR_ACCESS_DENIED.0 => Refused::Never(
            "DiskQuilt is running as administrator, so it can't be reached from here. \
             Ask the user to restart it normally."
                .into(),
        ),
        c if c == ERROR_PIPE_BUSY.0 => Refused::Busy,
        _ => Refused::Absent,
    })
}

/// Windows already lets programs outlive the one that started them.
pub fn detach(_: &mut Command) {}
