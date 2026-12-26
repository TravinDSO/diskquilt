//! Everything that talks to the Windows shell and volume APIs.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf, Prefix};
use windows::Win32::Foundation::{ERROR_CANCELLED, ERROR_SUCCESS, FILETIME, HANDLE, HWND, LUID, SYSTEMTIME};
use windows::Win32::Security::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetErrorMode};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETCLIENTAREAANIMATION, SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::{HRESULT, HSTRING, PCWSTR, w};

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_CDROM: u32 = 5;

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

fn h(p: &Path) -> HSTRING {
    HSTRING::from(p.as_os_str())
}

fn from_buf(buf: &[u16]) -> String {
    String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())])
}

/// `\\?\` form of an absolute path, without a terminating NUL. Lifts the 260-character limit.
pub fn extended(path: &Path) -> Vec<u16> {
    let mut s: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|c| if c == b'/' as u16 { b'\\' as u16 } else { c })
        .collect();
    let starts = |s: &[u16], p: &str| s.iter().copied().take(p.len()).eq(p.encode_utf16());
    if starts(&s, r"\\?\") {
        return s;
    }
    let prefix = if starts(&s, r"\\") {
        s.drain(..2);
        r"\\?\UNC\"
    } else {
        r"\\?\"
    };
    prefix.encode_utf16().chain(s).collect()
}

/// Root of the volume holding `path`, e.g. `C:\`.
pub fn volume_root(path: &Path) -> PathBuf {
    let mut buf = [0u16; 1024];
    match unsafe { GetVolumePathNameW(&h(path), &mut buf) } {
        Ok(()) => PathBuf::from(from_buf(&buf)),
        Err(_) => path.ancestors().last().unwrap_or(path).to_path_buf(),
    }
}

pub fn is_volume_root(path: &Path) -> bool {
    volume_root(path).components().eq(path.components())
}

pub fn space(path: &Path) -> Option<Space> {
    let mut s = Space::default();
    unsafe { GetDiskFreeSpaceExW(&h(path), None, Some(&mut s.total), Some(&mut s.free)).ok()? };
    (s.total > 0).then_some(s)
}

fn volume_info(root: &Path) -> Option<(String, String)> {
    let (mut label, mut fs) = ([0u16; 261], [0u16; 64]);
    unsafe { GetVolumeInformationW(&h(root), Some(&mut label), None, None, None, Some(&mut fs)).ok()? };
    Some((from_buf(&label), from_buf(&fs)))
}

/// File ids identify a file uniquely on NTFS; elsewhere they may be synthetic.
pub fn has_stable_file_ids(path: &Path) -> bool {
    volume_info(&volume_root(path)).is_some_and(|(_, fs)| fs == "NTFS")
}

/// Drives that are ready. May block for a while on unreachable network drives.
pub fn drives() -> Vec<Drive> {
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS) }; // no "insert a disk" pop-ups
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .filter_map(|i| {
            let root = PathBuf::from(format!("{}:\\", (b'A' + i) as char));
            let kind = match unsafe { GetDriveTypeW(&h(&root)) } {
                DRIVE_FIXED => "Local disk",
                DRIVE_REMOVABLE => "Removable disk",
                DRIVE_REMOTE => "Network drive",
                DRIVE_CDROM => "Optical disc",
                _ => "Disk",
            };
            let space = space(&root)?;
            let label = volume_info(&root).map(|v| v.0).filter(|l| !l.is_empty());
            Some(Drive { root, label: label.unwrap_or_else(|| kind.into()), kind, space })
        })
        .collect()
}

/// Fixed drives only, which always answer at once.
pub fn local_drives() -> Vec<(PathBuf, Space)> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| PathBuf::from(format!("{}:\\", (b'A' + i) as char)))
        .filter(|r| unsafe { GetDriveTypeW(&h(r)) } == DRIVE_FIXED)
        .filter_map(|r| Some((r.clone(), space(&r)?)))
        .collect()
}

// ---- Recycle Bin -----------------------------------------------------------

pub fn bin(root: &Path) -> Bin {
    let mut info = SHQUERYRBINFO { cbSize: size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    match unsafe { SHQueryRecycleBinW(&h(root), &mut info) } {
        Ok(()) => Bin { bytes: info.i64Size.max(0) as u64, items: info.i64NumItems.max(0) as u64 },
        Err(_) => Bin::default(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BinPolicy {
    /// The drive has no Recycle Bin, or it is switched off: deleting is permanent.
    Unavailable,
    /// Largest total the bin holds, when known.
    Limit(Option<u64>),
}

pub fn bin_policy(root: &Path) -> BinPolicy {
    if unsafe { GetDriveTypeW(&h(root)) } != DRIVE_FIXED {
        return BinPolicy::Unavailable;
    }
    let mut buf = [0u16; 64];
    if unsafe { GetVolumeNameForVolumeMountPointW(&h(root), &mut buf) }.is_err() {
        return BinPolicy::Limit(None);
    }
    let volume = from_buf(&buf); // \\?\Volume{guid}\
    let guid = volume.trim_start_matches(r"\\?\Volume").trim_end_matches('\\');
    let key = HSTRING::from(format!(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{guid}"
    ));
    let read = |name: PCWSTR| {
        let (mut value, mut len) = (0u32, 4u32);
        let r = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &key,
                name,
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast()),
                Some(&mut len),
            )
        };
        (r == ERROR_SUCCESS).then_some(value)
    };
    if read(w!("NukeOnDelete")) == Some(1) {
        return BinPolicy::Unavailable;
    }
    BinPolicy::Limit(read(w!("MaxCapacity")).map(|mb| mb as u64 * 1024 * 1024))
}

/// COM for the current thread, released on drop.
struct Com;
impl Com {
    fn new() -> Self {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        }
        Com
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

/// Send items to the Recycle Bin. Windows shows its own progress window, and asks
/// before destroying anything that cannot be recycled. Call off the UI thread.
pub fn recycle(paths: &[PathBuf], owner: isize) -> Result<(), String> {
    let _com = Com::new();
    let run = || -> windows::core::Result<bool> {
        unsafe {
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
            op.SetOperationFlags(
                FOF_ALLOWUNDO | FOFX_ADDUNDORECORD | FOFX_RECYCLEONDELETE | FOF_WANTNUKEWARNING | FOF_NOCONFIRMATION,
            )?;
            if owner != 0 {
                op.SetOwnerWindow(HWND(owner as _))?;
            }
            for p in paths {
                let item: IShellItem = SHCreateItemFromParsingName(&h(p), None)?;
                op.DeleteItem(&item, None)?;
            }
            op.PerformOperations()?;
            Ok(op.GetAnyOperationsAborted()?.as_bool())
        }
    };
    match run() {
        Ok(false) => Ok(()),
        Ok(true) => Err("Some items were skipped or cancelled.".into()),
        Err(e) => Err(e.message()),
    }
}

/// Permanently empty one drive's Recycle Bin. The caller must have confirmed this.
pub fn empty_bin(root: &Path, owner: isize) -> Result<(), String> {
    let _com = Com::new();
    let owner = (owner != 0).then_some(HWND(owner as _));
    unsafe { SHEmptyRecycleBinW(owner, &h(root), SHERB_NOCONFIRMATION | SHERB_NOSOUND) }.map_err(|e| e.message())
}

// ---- Shell verbs -----------------------------------------------------------

fn shell(verb: PCWSTR, file: &OsStr, args: &OsStr, mask: u32) -> Result<(), String> {
    let (file, args) = (HSTRING::from(file), HSTRING::from(args));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: mask,
        lpVerb: verb,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| e.message())
}

/// Run a program or open a document with its default application.
pub fn open(path: &Path) -> Result<(), String> {
    shell(PCWSTR::null(), path.as_os_str(), OsStr::new(""), 0)
}

pub fn properties(path: &Path) -> Result<(), String> {
    shell(w!("properties"), path.as_os_str(), OsStr::new(""), SEE_MASK_INVOKEIDLIST)
}

/// Open the containing folder with the item selected.
pub fn reveal(path: &Path) -> Result<(), String> {
    let _com = Com::new();
    unsafe {
        let mut pidl = std::ptr::null_mut();
        SHParseDisplayName(&h(path), None, &mut pidl, 0, None).map_err(|e| e.message())?;
        let r = SHOpenFolderAndSelectItems(pidl, None, 0);
        CoTaskMemFree(Some(pidl as _));
        r.map_err(|e| e.message())
    }
}

pub fn pick_folder(owner: isize) -> Option<PathBuf> {
    let _com = Com::new();
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;
        dialog.SetOptions(dialog.GetOptions().ok()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        dialog.Show((owner != 0).then_some(HWND(owner as _))).ok()?;
        let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0 as _));
        Some(path)
    }
}

// ---- Elevation -------------------------------------------------------------

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin().as_bool() }
}

/// Start an elevated copy looking at `path`. `Ok(false)` if the user declined the UAC prompt.
pub fn relaunch_as_admin(path: &Path) -> Result<bool, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // A trailing backslash would escape the closing quote ("C:\"), so double it.
    let mut arg = OsString::from("\"");
    arg.push(path);
    if path.as_os_str().encode_wide().last() == Some(b'\\' as u16) {
        arg.push("\\");
    }
    arg.push("\"");
    let (file, args) = (HSTRING::from(exe.as_os_str()), HSTRING::from(arg.as_os_str()));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) => Ok(true),
        Err(e) if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => Ok(false),
        Err(e) => Err(e.message()),
    }
}

/// When elevated, allow *reading* folders whose permissions exclude administrators.
pub fn enable_backup_privilege() {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).is_err() {
            return;
        }
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(None, w!("SeBackupPrivilege"), &mut luid).is_ok() {
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
            };
            let _ = AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None);
        }
        let _ = windows::Win32::Foundation::CloseHandle(token);
    }
}

// ---- Misc ------------------------------------------------------------------

/// The "Animation effects" switch in Windows accessibility settings.
pub fn animations_enabled() -> bool {
    let mut on = windows::core::BOOL(1);
    let flags = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
    let r = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&raw mut on).cast()), flags) };
    r.is_err() || on.as_bool()
}

/// Local date and time of a FILETIME, as `YYYY-MM-DD` and `HH:MM`.
pub fn local_time(filetime: i64) -> Option<(String, String)> {
    if filetime <= 0 {
        return None;
    }
    let ft = FILETIME { dwLowDateTime: filetime as u32, dwHighDateTime: (filetime >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    Some((
        format!("{:04}-{:02}-{:02}", local.wYear, local.wMonth, local.wDay),
        format!("{:02}:{:02}", local.wHour, local.wMinute),
    ))
}

/// Folders kept in sync by Dropbox or OneDrive: deletions there reach other devices.
pub fn cloud_roots() -> Vec<(&'static str, PathBuf)> {
    let mut roots = Vec::new();
    for var in ["LOCALAPPDATA", "APPDATA"] {
        let Some(dir) = std::env::var_os(var) else { continue };
        let Ok(text) = std::fs::read_to_string(Path::new(&dir).join(r"Dropbox\info.json")) else { continue };
        let Ok(serde_json::Value::Object(accounts)) = serde_json::from_str(&text) else { continue };
        for account in accounts.values() {
            if let Some(p) = account.get("path").and_then(|p| p.as_str()) {
                roots.push(("Dropbox", PathBuf::from(p)));
            }
        }
    }
    for var in ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
        if let Some(p) = std::env::var_os(var).filter(|p| !p.is_empty()) {
            roots.push(("OneDrive", PathBuf::from(p)));
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

/// Turn user input (`d:`, relative paths, quotes) into an absolute path.
pub fn normalize(input: &OsStr) -> PathBuf {
    let text = input.to_string_lossy();
    let mut p = PathBuf::from(text.trim().trim_matches('"'));
    if let [Component::Prefix(x)] = p.components().collect::<Vec<_>>()[..]
        && matches!(x.kind(), Prefix::Disk(_))
    {
        p.push("\\"); // "D:" means the drive, not its current directory
    }
    std::path::absolute(&p).unwrap_or(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_paths() {
        let e = |s: &str| String::from_utf16(&extended(Path::new(s))).unwrap();
        assert_eq!(e(r"C:\a"), r"\\?\C:\a");
        assert_eq!(e("C:/a/b"), r"\\?\C:\a\b");
        assert_eq!(e(r"\\srv\share\x"), r"\\?\UNC\srv\share\x");
        assert_eq!(e(r"\\?\C:\a"), r"\\?\C:\a");
    }

    #[test]
    fn normalizes_drives() {
        assert_eq!(normalize(OsStr::new("c:")), Path::new(r"c:\"));
        assert_eq!(normalize(OsStr::new("\"C:\\Windows\"")), Path::new(r"C:\Windows"));
        assert!(is_volume_root(Path::new(r"C:\")));
        assert!(!is_volume_root(Path::new(r"C:\Windows")));
    }
}
