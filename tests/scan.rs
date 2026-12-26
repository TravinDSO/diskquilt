//! Scans real folders built in the temp directory.
use diskquilt::scan::{Progress, scan};
use diskquilt::tree::{DUPLICATE, LINK, NodeId, ROOT, Tree};
use std::{fs, path::PathBuf, sync::atomic::Ordering::Relaxed};

struct Temp(PathBuf);
impl Temp {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("diskquilt-test-{}-{name}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        Temp(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A folder with one file under two names, a loop back to the top and a sparse file.
fn check_tricky(tree: &Tree) -> NodeId {
    let root = tree.node(ROOT);
    assert!((150_000..200_000).contains(&root.size), "size on disk {}", root.size);
    let data = tree.find_child(ROOT, "data").unwrap();
    assert!(tree.node(tree.find_child(data, "same.bin").unwrap()).has(DUPLICATE));
    let link = tree.find_child(data, "loop").unwrap();
    assert!(tree.node(link).has(LINK));
    assert_eq!(tree.children(link).count(), 0);
    let uni = tree.find_child(data, "Ünïcødé 日本.txt").unwrap();
    assert!(tree.path(uni).exists());
    let sparse = tree.node(tree.find_child(ROOT, "sparse.bin").unwrap());
    assert_eq!((sparse.size, sparse.logical), (0, 10 << 20));
    data
}

fn write_tricky(p: &std::path::Path) {
    fs::create_dir(p.join("data")).unwrap();
    fs::write(p.join("one.bin"), vec![1u8; 100_000]).unwrap();
    fs::hard_link(p.join("one.bin"), p.join("data/same.bin")).unwrap();
    fs::write(p.join("data/Ünïcødé 日本.txt"), vec![1u8; 50_000]).unwrap();
    fs::File::create(p.join("sparse.bin")).unwrap();
}

#[cfg(windows)]
#[test]
fn counts_links_junctions_and_sparse_files_correctly() {
    use std::process::Command;
    let t = Temp::new("tricky");
    let p = &t.0;
    write_tricky(p);
    // Junction back to the parent: following it would never end.
    let ok = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(p.join(r"data\loop")).arg(p).output().unwrap();
    assert!(ok.status.success());
    let ok = Command::new("fsutil").args(["sparse", "setflag"]).arg(p.join("sparse.bin")).output().unwrap();
    assert!(ok.status.success());
    fs::OpenOptions::new().write(true).open(p.join("sparse.bin")).unwrap().set_len(10 << 20).unwrap();
    check_tricky(&scan(p, &Progress::default()).unwrap().unwrap());
}

#[cfg(unix)]
#[test]
fn counts_links_and_odd_files_correctly() {
    use std::ffi::OsStr;
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt, net::UnixListener};
    let t = Temp::new("tricky");
    let p = &t.0;
    write_tricky(p);
    std::os::unix::fs::symlink(p, p.join("data/loop")).unwrap();
    fs::OpenOptions::new().write(true).open(p.join("sparse.bin")).unwrap().set_len(10 << 20).unwrap();
    let _socket = UnixListener::bind(p.join("socket")).unwrap();
    // Letter case counts, and names need not be text. Macs insist on both.
    if cfg!(target_os = "linux") {
        fs::write(p.join("ONE.BIN"), "x").unwrap();
        fs::write(p.join(OsStr::from_bytes(b"bad\xFFname")), "x").unwrap();
    }
    let closed = p.join("closed");
    fs::create_dir(&closed).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let tree = scan(p, &Progress::default()).unwrap().unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    check_tricky(&tree);
    if !diskquilt::sys::is_admin() {
        assert_eq!(tree.denied_count(), 1);
    }
    if cfg!(target_os = "linux") {
        for name in [OsStr::new("one.bin"), OsStr::new("ONE.BIN"), OsStr::from_bytes(b"bad\xFFname")] {
            let id = tree.lookup(&p.join(name)).unwrap();
            assert_eq!(tree.path(id), p.join(name));
        }
        assert!(tree.lookup(&p.join("One.bin")).is_none());
    }
}

/// The whole disk, without wandering into other volumes or counting a Mac's data twice.
#[cfg(unix)]
#[test]
fn whole_disk_matches_what_the_system_says() {
    use diskquilt::sys;
    let root = std::path::Path::new("/");
    let tree = scan(root, &Progress::default()).unwrap().unwrap();
    let space = sys::space(root).unwrap();
    let (found, used) = (tree.node(ROOT).size, space.total - space.free);
    println!("found {found} of {used} bytes in use, {} unreadable", tree.denied_count());
    assert!(found < used + used / 10, "found {found} bytes, but only {used} are in use");
    assert!(found > used / 4, "found {found} bytes, but {used} are in use");
    for p in ["/proc", "/dev", "/System/Volumes/Data"] {
        if let Some(id) = tree.lookup(p.as_ref()) {
            assert!(tree.node(id).has(LINK), "{p} is another volume");
        }
    }
    let home = sys::resolve(std::env::var_os("HOME").unwrap().into());
    assert!(tree.lookup(&home).is_some_and(|h| tree.node(h).files > 0), "the home folder is part of the disk");
}

#[cfg(windows)]
#[test]
fn reads_paths_beyond_260_characters() {
    let t = Temp::new("long");
    let mut p = PathBuf::from(format!(r"\\?\{}", t.0.display()));
    for i in 0..8 {
        p.push(format!("{i}{}", "x".repeat(60)));
        fs::create_dir(&p).unwrap();
    }
    fs::write(p.join("deep.bin"), vec![1u8; 70_000]).unwrap();
    let tree = scan(&t.0, &Progress::default()).unwrap().unwrap();
    assert!(tree.node(ROOT).size >= 70_000);
    assert_eq!(tree.node(ROOT).files, 1);
    fs::remove_dir_all(format!(r"\\?\{}", t.0.display())).unwrap();
}

#[test]
fn missing_folder_and_cancel() {
    assert!(scan(&std::env::temp_dir().join("no-such-folder-9471"), &Progress::default()).is_err());
    let progress = Progress::default();
    progress.cancel.store(true, Relaxed);
    assert!(scan(&std::env::temp_dir(), &progress).unwrap().is_none());
}
