//! `cargo run --release --example scan_report -- C:\ [threads]` prints totals and timings.
use diskquilt::{scan, sys, tree::ROOT};
use std::{sync::atomic::Ordering::Relaxed, time::Instant};

fn main() {
    let path = sys::normalize(&std::env::args_os().nth(1).expect("usage: scan_report <folder>"));
    let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
    let progress = scan::Progress::default();
    let start = Instant::now();
    let mut tree = match std::env::args().nth(2) {
        Some(n) => scan::scan_with(&path, &progress, n.parse().unwrap()),
        None => scan::scan(&path, &progress),
    }
    .unwrap()
    .unwrap();
    println!("scan      {:.2}s", start.elapsed().as_secs_f32());
    let t = Instant::now();
    tree.finalize();
    println!("finalize  {:.0}ms", t.elapsed().as_secs_f32() * 1000.0);
    println!("files     {}  folders {}  unreadable {}", tree.node(ROOT).files, progress.dirs.load(Relaxed), tree.denied_count());
    println!("on disk   {:.2} GB  (before hard-link correction {:.2} GB)", gb(tree.node(ROOT).size), gb(progress.bytes.load(Relaxed)));
    if sys::is_volume_root(&path)
        && let Some(s) = sys::space(&path)
    {
        println!("volume    {:.2} GB used, {:.2} GB free", gb(s.total - s.free), gb(s.free));
    }
    for c in tree.children(ROOT).take(12) {
        println!("  {:>9.2} GB  {}", gb(tree.node(c).size), tree.name(c));
    }
}
