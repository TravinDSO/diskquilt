//! macOS and Linux.

use super::{Bin, BinPolicy, Drive, Space, UNIX_EPOCH_FILETIME};
use std::collections::HashSet;
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAC: bool = cfg!(target_os = "macos");

/// One element of a file name, exactly as the system stores it.
pub type Unit = u8;
pub const SEPARATOR: Unit = b'/';
/// Whether names that differ only in letter case mean the same file. Macs usually ignore
/// case, but the system reports names exactly, so nothing is lost by being strict.
pub const CASE_BLIND: bool = false;

pub const BIN: &str = "Trash";
pub const EMPTY_BIN: &str = "Empty Trash";
pub const FILE_MANAGER: &str = if MAC { "Finder" } else { "File Manager" };
/// Whether everything moved to the bin really stays there.
pub const BIN_KEEPS_ALL: bool = true;
pub const PROPERTIES: &str = if MAC { "Get Info" } else { "Properties" };
pub const DELETE_KEY: &str = if MAC { "Cmd+Backspace" } else { "Del" };
pub const COMMAND_KEY: &str = if MAC { "Cmd" } else { "Ctrl" };
/// How to see folders this user can't read, if there is a way.
pub const UNLOCK_HINT: Option<&str> = if MAC {
    Some("macOS hides these until DiskQuilt has Full Disk Access.\nClick to open that setting, then reopen DiskQuilt.")
} else {
    None
};

pub fn units(name: &OsStr) -> Vec<Unit> {
    name.as_bytes().to_vec()
}

pub fn from_units(units: &[Unit]) -> OsString {
    OsString::from_vec(units.to_vec())
}

pub fn lossy(units: &[Unit]) -> String {
    String::from_utf8_lossy(units).into_owned()
}

/// Append a name to `out` as UTF-16.
pub fn push_utf16(units: &[Unit], out: &mut Vec<u16>) {
    if units.is_ascii() {
        out.extend(units.iter().map(|&b| b as u16));
    } else {
        out.extend(String::from_utf8_lossy(units).encode_utf16());
    }
}

/// Path in the form the scanner uses.
pub fn raw(path: &Path) -> Vec<Unit> {
    path.as_os_str().as_bytes().to_vec()
}

pub fn raw_display(raw: &[Unit]) -> String {
    lossy(raw)
}

/// `path` in a form that works at any length.
pub fn long(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Open a file for reading from start to end.
pub fn open_to_read(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    // A pipe that took the file's place would otherwise wait forever.
    fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
}

/// The place to scan when asked for `path`: links are followed, as in `/tmp` on a Mac.
pub fn resolve(path: PathBuf) -> PathBuf {
    fs::canonicalize(&path).unwrap_or(path)
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Where Linux programs keep their data.
fn xdg_data() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(home()?.join(".local/share")))
}

/// Where this program keeps its own files.
pub fn data_dir() -> Option<PathBuf> {
    Some(if MAC { home()?.join("Library/Application Support/DiskQuilt") } else { xdg_data()?.join("DiskQuilt") })
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

// ---- Volumes ---------------------------------------------------------------

fn device(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path).ok().map(|m| m.dev())
}

/// A Mac's startup disk is two volumes shown as one: `/` and, hidden, this one.
/// Folders such as `/Users` really live here.
#[cfg(target_os = "macos")]
const MAC_DATA: &str = "/System/Volumes/Data";

/// Whether folder `entry` is another volume than the folder it is in.
#[cfg(target_os = "macos")]
pub fn is_mount(entry: &Path, parent_device: u64, entry_device: u64) -> bool {
    static DATA: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    // Recent versions report the same device for both volumes, so this one goes by name.
    if entry == Path::new(MAC_DATA) {
        return true;
    }
    parent_device != entry_device && *DATA.get_or_init(|| device(Path::new(MAC_DATA))) != Some(entry_device)
}

/// Whether folder `entry` is another volume than the folder it is in.
#[cfg(not(target_os = "macos"))]
pub fn is_mount(entry: &Path, parent_device: u64, entry_device: u64) -> bool {
    parent_device != entry_device
        && !fs::read_to_string("/proc/self/mountinfo").is_ok_and(|table| is_subvolume(&table, entry))
}

/// Btrfs can spread one disk over several mounts, commonly `/` and `/home`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn is_subvolume(table: &str, entry: &Path) -> bool {
    let mounts: Vec<Mount> = table.lines().filter_map(Mount::parse).collect();
    let holding = |p: &Path| mounts.iter().filter(|m| p.starts_with(&m.at)).max_by_key(|m| m.at.components().count());
    let (Some(own), Some(outer)) = (holding(entry), entry.parent().and_then(holding)) else { return false };
    own.at == entry && own.kind == "btrfs" && outer.kind == "btrfs" && own.source == outer.source
}

/// Top folder of the volume holding `path`.
pub fn volume_root(path: &Path) -> PathBuf {
    let mut at = path.to_path_buf();
    let Some(mut dev) = device(&at) else { return PathBuf::from("/") };
    while let Some(up) = at.parent() {
        match device(up) {
            Some(d) if !is_mount(&at, d, dev) => dev = d,
            _ => break,
        }
        at = up.to_path_buf();
    }
    at
}

pub fn is_volume_root(path: &Path) -> bool {
    path.is_dir() && volume_root(path) == path
}

fn c_path(path: &Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

#[cfg(target_os = "macos")]
fn stat_volume(path: &Path) -> Option<(Space, bool)> {
    let mut s = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the path is NUL-terminated and `s` is only read after success.
    let s = unsafe {
        if libc::statfs(c_path(path)?.as_ptr(), s.as_mut_ptr()) != 0 {
            return None;
        }
        s.assume_init()
    };
    let unit = s.f_bsize as u64;
    let space = Space { total: (s.f_blocks - s.f_bfree + s.f_bavail) * unit, free: s.f_bavail * unit };
    Some((space, s.f_flags & libc::MNT_LOCAL as u32 != 0))
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::unnecessary_cast)] // the field types differ between architectures
fn stat_volume(path: &Path) -> Option<(Space, bool)> {
    let mut s = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is NUL-terminated and `s` is only read after success.
    let s = unsafe {
        if libc::statvfs(c_path(path)?.as_ptr(), s.as_mut_ptr()) != 0 {
            return None;
        }
        s.assume_init()
    };
    let unit = s.f_frsize as u64;
    // Space reserved for root counts as neither used nor free, as in `df`.
    let total = (s.f_blocks as u64 - s.f_bfree as u64 + s.f_bavail as u64) * unit;
    Some((Space { total, free: s.f_bavail as u64 * unit }, true))
}

pub fn space(path: &Path) -> Option<Space> {
    stat_volume(path).map(|s| s.0).filter(|s| s.total > 0)
}

/// Inode numbers always identify files within a volume.
pub fn has_stable_file_ids(_path: &Path) -> bool {
    true
}

#[cfg(target_os = "macos")]
fn volumes() -> Vec<(PathBuf, String, &'static str)> {
    let mut startup = "Startup disk".to_owned();
    let mut found = Vec::new();
    for e in fs::read_dir("/Volumes").into_iter().flatten().flatten() {
        let (path, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
        if fs::read_link(&path).is_ok_and(|t| t == Path::new("/")) {
            startup = name;
        } else if path.is_dir() && device(&path) != device(Path::new("/Volumes")) {
            let local = stat_volume(&path).is_some_and(|s| s.1);
            found.push((path, name, if local { "Local disk" } else { "Network drive" }));
        }
    }
    found.sort();
    found.insert(0, ("/".into(), startup, "Local disk"));
    found
}

#[cfg(not(target_os = "macos"))]
fn volumes() -> Vec<(PathBuf, String, &'static str)> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut found = parse_mounts(&table);
    if !found.iter().any(|f| f.0 == Path::new("/")) {
        found.insert(0, ("/".into(), "System".into(), "Local disk"));
    }
    found
}

/// One line of Linux's mount table.
#[cfg_attr(target_os = "macos", allow(dead_code))]
struct Mount<'a> {
    device: &'a str,
    at: PathBuf,
    kind: &'a str,
    source: &'a str,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl<'a> Mount<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let (left, right) = line.split_once(" - ")?;
        let mut left = left.split(' ').skip(2);
        let mut right = right.split(' ');
        let device = left.next()?;
        let at = PathBuf::from(from_units(&unescape(left.nth(1)?)));
        Some(Mount { device, at, kind: right.next()?, source: right.next()? })
    }
}

/// Real disks in Linux's mount table, leaving out virtual file systems and packages.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_mounts(table: &str) -> Vec<(PathBuf, String, &'static str)> {
    const NETWORK: &[&str] = &["nfs", "nfs4", "cifs", "smb3", "fuse.sshfs", "fuse.rclone", "ceph", "9p", "afs"];
    const SYSTEM: &[&str] = &["/boot", "/efi", "/snap", "/var/snap", "/var/lib/snapd", "/var/lib/docker"];
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for m in table.lines().filter_map(Mount::parse) {
        let disk = m.source.starts_with("/dev/") && !m.source.starts_with("/dev/loop") && m.kind != "squashfs";
        let network = NETWORK.contains(&m.kind);
        let system = SYSTEM.iter().any(|s| m.at.starts_with(s));
        if !(disk || network || m.kind == "zfs" || m.at == Path::new("/")) || system || !seen.insert(m.device) {
            continue;
        }
        let label = match m.at.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None => "System".into(),
        };
        found.push((m.at, label, if network { "Network drive" } else { "Local disk" }));
    }
    found.sort();
    found
}

/// The mount table writes spaces and such as `\040`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn unescape(s: &str) -> Vec<u8> {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let code = b.get(i + 1..i + 4).and_then(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 8).ok());
        match code {
            Some(c) if b[i] == b'\\' => {
                out.push(c);
                i += 4;
            }
            _ => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    out
}

/// Places to scan: the home folder, then drives that are ready. May block for a
/// while on unreachable network drives.
pub fn drives() -> Vec<Drive> {
    let own = home().map(|h| (resolve(h), "Home folder".to_owned(), "Your own files"));
    own.into_iter()
        .chain(volumes())
        .filter_map(|(root, label, kind)| Some(Drive { space: space(&root)?, root, label, kind }))
        .collect()
}

/// Local drives only, which always answer at once.
pub fn local_drives() -> Vec<(PathBuf, Space)> {
    volumes().into_iter().filter(|v| v.2 == "Local disk").filter_map(|v| Some((v.0.clone(), space(&v.0)?))).collect()
}

// ---- Trash -----------------------------------------------------------------

/// Folders holding what this user deleted from the volume at `root`.
pub fn bin_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let own = if MAC { home().map(|h| h.join(".Trash")) } else { xdg_data().map(|d| d.join("Trash")) };
    if let Some(own) = own.map(resolve)
        && own.is_dir()
        && volume_root(&own) == root
    {
        dirs.push(own);
    }
    if MAC {
        dirs.push(root.join(format!(".Trashes/{}", uid())));
    } else {
        dirs.push(root.join(format!(".Trash/{}", uid())));
        dirs.push(root.join(format!(".Trash-{}", uid())));
    }
    // A link, or a folder someone else made, is not to be trusted with emptying.
    dirs.retain(|d| fs::symlink_metadata(d).is_ok_and(|m| m.is_dir() && m.uid() == uid()));
    dirs
}

/// The deleted items themselves.
fn binned(dir: &Path) -> Vec<PathBuf> {
    let files = if MAC { dir.to_path_buf() } else { dir.join("files") };
    if !fs::symlink_metadata(&files).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let entries = fs::read_dir(files).into_iter().flatten().flatten();
    entries.filter(|e| e.file_name() != ".DS_Store").map(|e| e.path()).collect()
}

/// What the Trash holds. Has to look through it, so call off the UI thread.
pub fn bin(root: &Path) -> Bin {
    let mut bin = Bin::default();
    for item in bin_dirs(root).iter().flat_map(|d| binned(d)) {
        let Ok(m) = fs::symlink_metadata(&item) else { continue };
        bin.items += 1;
        bin.bytes += if m.is_dir() {
            let tree = crate::scan::scan_with(&item, &Default::default(), 2);
            tree.ok().flatten().map_or(0, |t| t.node(crate::tree::ROOT).size)
        } else {
            m.blocks() * 512
        };
    }
    bin
}

pub fn bin_policy(_root: &Path) -> BinPolicy {
    // Moving to the Trash fails, rather than deleting for good, where there is none.
    BinPolicy::Limit(None)
}

/// Move items to the Trash. Nothing is ever deleted for good. Call off the UI thread.
pub fn recycle(paths: &[PathBuf], _owner: isize) -> Result<(), String> {
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut trash = trash::TrashContext::default();
    #[cfg(target_os = "macos")]
    {
        // The other way asks for permission to control Finder.
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        trash.set_delete_method(DeleteMethod::NsFileManager);
    }
    let failed: Vec<String> = paths
        .iter()
        .filter_map(|p| Some(format!("{}\n{}", p.display(), trash.delete(p).err()?)))
        .collect();
    if failed.is_empty() { Ok(()) } else { Err(failed.join("\n\n")) }
}

/// Permanently empty one volume's Trash. The caller must have confirmed this.
pub fn empty_bin(root: &Path, _owner: isize) -> Result<(), String> {
    let mut failed = Vec::new();
    let mut remove = |p: &Path| {
        // Links are removed, not followed.
        let gone = match fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(p),
            _ => fs::remove_file(p),
        };
        match gone {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                failed.push(format!("{}: {e}", p.display()));
                false
            }
            _ => true,
        }
    };
    for dir in bin_dirs(root) {
        for item in binned(&dir) {
            if remove(&item) && !MAC {
                // Linux keeps a note of where each item came from.
                let mut note = item.file_name().unwrap_or_default().to_owned();
                note.push(".trashinfo");
                remove(&dir.join("info").join(note));
            }
        }
        if !MAC {
            remove(&dir.join("directorysizes"));
        }
    }
    if failed.is_empty() { Ok(()) } else { Err(failed.join("\n")) }
}

// ---- Other programs --------------------------------------------------------

/// Run a helper. One that is still busy after a moment is taken to have worked.
fn run(command: &mut Command) -> Result<(), String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Could not start {name}: {e}"))?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(600) {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(()),
            Ok(Some(_)) => return Err("No program could open this.".into()),
            _ => std::thread::sleep(Duration::from_millis(15)),
        }
    }
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Open something with its default application.
pub fn open(path: &Path) -> Result<(), String> {
    run(Command::new(if MAC { "open" } else { "xdg-open" }).arg(path))
}

/// `file://` address, with everything unusual escaped, commas included as D-Bus lists use them.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn uri(path: &Path) -> String {
    let mut out = "file://".to_owned();
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Ask whichever Linux file manager is installed.
#[cfg(not(target_os = "macos"))]
fn file_manager(method: &str, path: &Path) -> Result<(), String> {
    let status = Command::new("dbus-send")
        .args(["--session", "--print-reply", "--reply-timeout=3000", "--dest=org.freedesktop.FileManager1"])
        .args(["--type=method_call", "/org/freedesktop/FileManager1"])
        .arg(format!("org.freedesktop.FileManager1.{method}"))
        .arg(format!("array:string:{}", uri(path)))
        .arg("string:")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if status.is_ok_and(|s| s.success()) { Ok(()) } else { Err("The file manager did not answer.".into()) }
}

/// Open the containing folder with the item selected.
#[cfg(not(target_os = "macos"))]
pub fn reveal(path: &Path) -> Result<(), String> {
    file_manager("ShowItems", path).or_else(|_| open(path.parent().unwrap_or(path)))
}

#[cfg(not(target_os = "macos"))]
pub fn properties(path: &Path) -> Result<(), String> {
    file_manager("ShowItemProperties", path)
}

/// Open the containing folder with the item selected.
#[cfg(target_os = "macos")]
pub fn reveal(path: &Path) -> Result<(), String> {
    run(Command::new("open").arg("-R").arg(path))
}

#[cfg(target_os = "macos")]
pub fn properties(path: &Path) -> Result<(), String> {
    let script = [
        "on run argv",
        "tell application \"Finder\"",
        "open information window of ((POSIX file (item 1 of argv)) as alias)",
        "activate",
        "end tell",
        "end run",
    ];
    run(Command::new("osascript").args(script.iter().flat_map(|l| ["-e", l])).arg(path))
}

pub fn pick_folder(_owner: isize) -> Option<PathBuf> {
    // Macs only allow the asynchronous kind outside the main thread.
    let picked = wait_for(rfd::AsyncFileDialog::new().pick_folder());
    picked.map(|f| f.path().to_path_buf())
}

fn wait_for<T>(future: impl Future<Output = T>) -> T {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::sync::Arc::new(Unpark(std::thread::current())).into();
    let mut context = std::task::Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(v) => return v,
            std::task::Poll::Pending => std::thread::park(),
        }
    }
}

// ---- Permissions -----------------------------------------------------------

pub fn is_admin() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// Take the user to where they can grant access. `Ok(true)` would mean a new window took over.
pub fn unlock(_path: &Path) -> Result<bool, String> {
    if MAC {
        run(Command::new("open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"))?;
    }
    Ok(false)
}

/// Before anything else: reading must never make macOS download files from the cloud.
#[cfg(target_os = "macos")]
pub fn prepare() {
    unsafe extern "C" {
        fn setiopolicy_np(kind: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
    }
    const MATERIALIZE_DATALESS_FILES: libc::c_int = 3;
    const PROCESS: libc::c_int = 0;
    const OFF: libc::c_int = 1;
    // SAFETY: plain numbers from <sys/resource.h>.
    unsafe {
        setiopolicy_np(MATERIALIZE_DATALESS_FILES, PROCESS, OFF);
    }
}

#[cfg(not(target_os = "macos"))]
pub fn prepare() {}

// ---- Misc ------------------------------------------------------------------

/// The system's own "reduce motion" setting.
pub fn animations_enabled() -> bool {
    let ask = |program: &str, args: &[&str]| {
        let out = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    if MAC {
        ask("defaults", &["read", "com.apple.universalaccess", "reduceMotion"]).as_deref() != Some("1")
    } else {
        ask("gsettings", &["get", "org.gnome.desktop.interface", "enable-animations"]).as_deref() != Some("false")
    }
}

/// Local date and time of a FILETIME, as `YYYY-MM-DD` and `HH:MM`.
pub fn local_time(filetime: i64) -> Option<(String, String)> {
    if filetime <= 0 {
        return None;
    }
    let seconds = (filetime - UNIX_EPOCH_FILETIME).div_euclid(10_000_000) as libc::time_t;
    let mut t = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers are valid, and `t` is only read after success.
    let t = unsafe {
        if libc::localtime_r(&seconds, t.as_mut_ptr()).is_null() {
            return None;
        }
        t.assume_init()
    };
    Some((
        format!("{:04}-{:02}-{:02}", t.tm_year + 1900, t.tm_mon + 1, t.tm_mday),
        format!("{:02}:{:02}", t.tm_hour, t.tm_min),
    ))
}

/// Folders kept in sync by a cloud service: deletions there reach other devices.
pub fn cloud_roots() -> Vec<(&'static str, PathBuf)> {
    let mut roots = Vec::new();
    let Some(home) = home() else { return roots };
    if let Ok(text) = fs::read_to_string(home.join(".dropbox/info.json"))
        && let Ok(serde_json::Value::Object(accounts)) = serde_json::from_str(&text)
    {
        let paths = accounts.values().filter_map(|a| a.get("path")?.as_str());
        roots.extend(paths.map(|p| ("Dropbox", PathBuf::from(p))));
    }
    if MAC {
        let icloud = home.join("Library/Mobile Documents");
        // iCloud can also hold the desktop and documents folders.
        for name in ["Desktop", "Documents"] {
            if icloud.join("com~apple~CloudDocs").join(name).exists() {
                roots.push(("iCloud", home.join(name)));
            }
        }
        roots.push(("iCloud", icloud));
        for e in fs::read_dir(home.join("Library/CloudStorage")).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let service = ["Dropbox", "OneDrive", "GoogleDrive", "Box"].into_iter().find(|s| name.starts_with(s));
            roots.push((if service == Some("GoogleDrive") { "Google Drive" } else { service.unwrap_or("a cloud service") }, e.path()));
        }
    } else if home.join(".config/onedrive").is_dir() {
        roots.push(("OneDrive", home.join("OneDrive")));
    }
    let real: Vec<_> = roots.iter().map(|(n, p)| (*n, resolve(p.clone()))).collect();
    roots.extend(real);
    roots.sort();
    roots.dedup();
    roots
}

/// Turn user input (`~`, relative paths) into an absolute path without `.` and `..`.
pub fn normalize(input: &OsStr) -> PathBuf {
    let mut p = PathBuf::from(input);
    if let (Ok(rest), Some(home)) = (p.strip_prefix("~"), home()) {
        p = if rest.as_os_str().is_empty() { home } else { home.join(rest) };
    }
    let mut out = PathBuf::new();
    for part in std::path::absolute(&p).unwrap_or(p).components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_input() {
        assert_eq!(normalize(OsStr::new("/a/./b/../c/")), Path::new("/a/c"));
        assert_eq!(normalize(OsStr::new("~/x")), home().unwrap().join("x"));
        assert!(normalize(OsStr::new("x")).is_absolute());
        assert!(is_volume_root(Path::new("/")));
        assert!(!is_volume_root(Path::new("/usr")));
        let home = resolve(home().unwrap());
        assert!(home.starts_with(volume_root(&home)));
    }

    #[test]
    fn reads_the_mount_table() {
        let table = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
23 22 0:21 / /proc rw - proc proc rw
24 22 8:1 / /boot/efi rw - vfat /dev/sda1 rw
25 22 7:3 / /snap/core/1 ro - squashfs /dev/loop3 ro
26 22 8:17 / /media/me/My\\040Disk rw - exfat /dev/sdb1 rw
27 22 8:17 /sub /srv/again rw - exfat /dev/sdb1 rw
28 22 0:50 / /mnt/nas rw - nfs4 nas:/files rw";
        let found = parse_mounts(table);
        let want = [("/", "System", "Local disk"), ("/media/me/My Disk", "My Disk", "Local disk"), ("/mnt/nas", "nas", "Network drive")];
        assert_eq!(found, want.map(|(p, l, k)| (p.into(), l.to_owned(), k)));
    }

    #[test]
    fn joins_subvolumes_of_one_disk() {
        let table = "\
22 1 0:30 /root / rw - btrfs /dev/sda2 rw
23 22 0:30 /home /home rw - btrfs /dev/sda2 rw
24 22 0:31 / /data rw - btrfs /dev/sdb1 rw
25 22 0:21 / /proc rw - proc proc rw";
        let is = |p: &str| is_subvolume(table, Path::new(p));
        assert!(is("/home"));
        assert!(!is("/data") && !is("/proc") && !is("/home/me/nested"));
        assert_eq!(parse_mounts(table).len(), 2, "one disk is offered once");
    }

    #[test]
    fn escapes_addresses() {
        assert_eq!(uri(Path::new("/a b/c,d/é.txt")), "file:///a%20b/c%2Cd/%C3%A9.txt");
    }

    #[test]
    fn times_and_space() {
        let (date, time) = local_time(crate::history::now()).unwrap();
        assert!(date.starts_with("20") && date.len() == 10 && time.len() == 5);
        assert!(space(Path::new("/")).is_some_and(|s| s.free <= s.total));
        assert!(drives().iter().any(|d| d.root == Path::new("/")));
        assert!(!local_drives().is_empty());
    }

    /// Puts things in the real Trash, so it only runs when asked: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn trash_keeps_items_and_never_follows_links() {
        let id = std::process::id();
        let dir = resolve(home().unwrap()).join(format!("diskquilt-trash-{id}"));
        fs::create_dir_all(dir.join("folder")).unwrap();
        let kept = dir.join("kept.txt");
        fs::write(&kept, "precious").unwrap();
        fs::write(dir.join("folder/inside.txt"), vec![1; 50_000]).unwrap();
        let (link, folder) = (dir.join(format!("link-{id}")), dir.join("folder"));
        std::os::unix::fs::symlink(&kept, &link).unwrap();
        let named = dir.join(format!("folder-{id}"));
        fs::rename(&folder, &named).unwrap();

        recycle(&[link.clone(), named.clone()], 0).unwrap();
        assert!(fs::symlink_metadata(&link).is_err() && !named.exists());
        assert_eq!(fs::read_to_string(&kept).unwrap(), "precious");
        assert!(recycle(&[dir.join("missing")], 0).is_err());

        let root = volume_root(&dir);
        let find = |name: String| {
            bin_dirs(&root).iter().flat_map(|d| binned(d)).find(|p| p.file_name() == Some(OsStr::new(&name)))
        };
        // Macs hide the Trash from programs without Full Disk Access.
        if let Some(inside) = find(format!("folder-{id}")) {
            assert_eq!(fs::read(inside.join("inside.txt")).unwrap().len(), 50_000, "recoverable");
            assert!(find(format!("link-{id}")).is_some());
            assert!(bin(&root).items >= 2 && bin(&root).bytes >= 50_000);
        } else if MAC {
            println!("not checked: this Mac keeps its Trash private");
        } else {
            panic!("the Trash can't be read");
        }
        assert_eq!(fs::read_to_string(&kept).unwrap(), "precious");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Empties the real Trash, so it only runs on throwaway test machines.
    #[test]
    #[ignore]
    fn emptying_removes_links_not_their_targets() {
        if std::env::var_os("DISKQUILT_MAY_EMPTY_TRASH").is_none() {
            return;
        }
        let dir = resolve(home().unwrap()).join(format!("diskquilt-empty-{}", std::process::id()));
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("target/kept.txt"), "precious").unwrap();
        let link = dir.join("link-to-target");
        std::os::unix::fs::symlink(dir.join("target"), &link).unwrap();
        recycle(std::slice::from_ref(&link), 0).unwrap();
        let root = volume_root(&dir);
        if bin(&root).items > 0 {
            empty_bin(&root, 0).unwrap();
            assert_eq!(bin(&root), Bin::default());
        } else if MAC {
            println!("not checked: this Mac keeps its Trash private");
        } else {
            panic!("the Trash can't be read");
        }
        assert_eq!(fs::read_to_string(dir.join("target/kept.txt")).unwrap(), "precious");
        fs::remove_dir_all(&dir).unwrap();
    }
}
