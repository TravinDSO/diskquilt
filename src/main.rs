#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use diskquilt::{app::App, mcp, sys};

fn main() -> eframe::Result {
    if std::env::args().nth(1).as_deref() == Some("--mcp") {
        mcp::run_stdio();
        return Ok(());
    }
    sys::prepare();
    let start = std::env::args_os().nth(1).map(|a| sys::normalize(&a));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("DiskQuilt")
            .with_app_id("diskquilt")
            .with_inner_size([1180.0, 780.0])
            .with_min_inner_size([560.0, 360.0])
            // An empty icon keeps the one in the Mac app bundle.
            .with_icon(if cfg!(target_os = "macos") { egui::IconData::default() } else { icon() }),
        ..Default::default()
    };
    eframe::run_native("DiskQuilt", options, Box::new(|cc| Ok(Box::new(App::new(cc, start)))))
}

/// A miniature treemap.
fn icon() -> egui::IconData {
    const N: usize = 64;
    let blocks: [(usize, usize, usize, usize, [u8; 3]); 5] = [
        (2, 2, 36, 62, [246, 178, 107]),
        (38, 2, 62, 28, [142, 200, 240]),
        (38, 30, 50, 62, [163, 217, 140]),
        (52, 30, 62, 46, [244, 154, 170]),
        (52, 48, 62, 62, [196, 170, 235]),
    ];
    let mut rgba = [45u8, 48, 56, 255].repeat(N * N);
    for (x0, y0, x1, y1, c) in blocks {
        for y in y0..y1 {
            for x in x0..x1 {
                let edge = if x == x0 || y == y0 { 30 } else if x + 1 == x1 || y + 1 == y1 { -50 } else { 0 };
                for k in 0..3 {
                    rgba[(y * N + x) * 4 + k] = (c[k] as i32 + edge).clamp(0, 255) as u8;
                }
            }
        }
    }
    egui::IconData { rgba, width: N as u32, height: N as u32 }
}
