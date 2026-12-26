//! Scans real folders built in the temp directory.
use diskquilt::scan::{Progress, scan};
use diskquilt::tree::{DUPLICATE, LINK, ROOT};
use std::{fs, path::PathBuf, process::Command, sync::atomic::Ordering::Relaxed};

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

#[test]
fn counts_links_junctions_and_sparse_files_correctly() {
    let t = Temp::new("tricky");
    let p = &t.0;
    fs::create_dir(p.join("data")).unwrap();
    fs::write(p.join("one.bin"), vec![1u8; 100_000]).unwrap();
    fs::hard_link(p.join("one.bin"), p.join(r"data\same.bin")).unwrap();
    fs::write(p.join(r"data\Ünïcødé 日本.txt"), vec![1u8; 50_000]).unwrap();
    // Junction back to the parent: following it would never end.
    let ok = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(p.join(r"data\loop")).arg(p).output().unwrap();
    assert!(ok.status.success());
    // 10 MB sparse file using no space.
    fs::File::create(p.join("sparse.bin")).unwrap();
    let ok = Command::new("fsutil").args(["sparse", "setflag"]).arg(p.join("sparse.bin")).output().unwrap();
    assert!(ok.status.success());
    fs::OpenOptions::new().write(true).open(p.join("sparse.bin")).unwrap().set_len(10 << 20).unwrap();

    let progress = Progress::default();
    let tree = scan(p, &progress).unwrap().unwrap();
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
}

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
