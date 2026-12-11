//! Render the boot logo (src/splash/logo.svg) into the kernel's splash asset.
//!
//!   cargo run --release --manifest-path tools/splash/Cargo.toml -- [WIDTH]
//!
//! Writes src/splash/logo.rle (embedded by the kernel, see src/splash.rs) and
//! target/splash/logo.png (a preview). WIDTH (default 1200) is the master's width in
//! pixels: the kernel only ever scales it down, so it should cover the largest logo
//! wanted on screen (about 40% of the screen width at 4K, or 1500 pixels).
//!
//! logo.rle: "RSPL", width u16 LE, height u16 LE, then premultiplied RGBA pixels in
//! rows, PackBits-style: a byte n < 128 is followed by n + 1 literal pixels; a byte
//! n >= 128 by one pixel repeated n - 126 times.
use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let width: u32 = std::env::args().nth(1).map(|a| a.parse().expect("WIDTH")).unwrap_or(1200);

    let svg = std::fs::read(root.join("src/splash/logo.svg")).expect("read logo.svg");
    let fonts = resvg::usvg::FontdbResolver::system();
    let resolvers = resvg::usvg::Resolvers { font: &fonts, ..Default::default() };
    let tree = resvg::usvg::Tree::from_data(&svg, &resvg::usvg::Options::default(), &resolvers).expect("parse logo.svg");
    let size = tree.size();
    let scale = width as f32 / size.width();
    let height = (size.height() * scale).round() as u32;
    let mut pix = resvg::tiny_skia::Pixmap::new(width, height).unwrap();
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pix.as_mut());

    // Trim fully transparent borders so the kernel knows the logo's real extent.
    let px: Vec<u32> = pix.data().chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
    let (w, h) = (width as usize, height as usize);
    let used = |x: usize, y: usize| px[y * w + x] >> 24 != 0;
    let rows: Vec<usize> = (0..h).filter(|&y| (0..w).any(|x| used(x, y))).collect();
    let cols: Vec<usize> = (0..w).filter(|&x| (0..h).any(|y| used(x, y))).collect();
    let (y0, y1) = (rows[0], rows[rows.len() - 1] + 1);
    let (x0, x1) = (cols[0], cols[cols.len() - 1] + 1);
    let (tw, th) = (x1 - x0, y1 - y0);
    let trimmed: Vec<u32> = (y0..y1).flat_map(|y| px[y * w + x0..y * w + x1].iter().copied()).collect();

    let mut out = b"RSPL".to_vec();
    out.extend((tw as u16).to_le_bytes());
    out.extend((th as u16).to_le_bytes());
    let mut i = 0;
    while i < trimmed.len() {
        let mut run = 1;
        while i + run < trimmed.len() && run < 129 && trimmed[i + run] == trimmed[i] { run += 1; }
        if run >= 2 {
            out.push((run + 126) as u8);
            out.extend(trimmed[i].to_le_bytes());
            i += run;
        } else {
            let start = i;
            while i < trimmed.len() && i - start < 128 && !(i + 1 < trimmed.len() && trimmed[i + 1] == trimmed[i]) { i += 1; }
            if i == start { i += 1; }
            out.push((i - start - 1) as u8);
            for p in &trimmed[start..i] { out.extend(p.to_le_bytes()); }
        }
    }
    std::fs::write(root.join("src/splash/logo.rle"), &out).expect("write logo.rle");

    let mut preview = resvg::tiny_skia::Pixmap::new(tw as u32, th as u32).unwrap();
    preview.data_mut().copy_from_slice(&trimmed.iter().flat_map(|p| p.to_le_bytes()).collect::<Vec<u8>>());
    std::fs::create_dir_all(root.join("target/splash")).unwrap();
    preview.save_png(root.join("target/splash/logo.png")).expect("write preview");
    eprintln!("splash: {}x{} logo, {} KiB (raw {} KiB)", tw, th, out.len() / 1024, tw * th * 4 / 1024);
}
