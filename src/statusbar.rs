//! Status bar on screen row 0: process count and uptime, redrawn once a second by
//! delayed work.
use crate::task::timer::uptime_ms;
use crate::vga::{Color, WRITER};
use alloc::format;

fn draw() {
    let s = uptime_ms() / 1000;
    let left = format!(" rust-os   procs: {}", crate::process::process_count());
    let right = format!("up {:02}:{:02}:{:02} ", s / 3600, s / 60 % 60, s % 60);
    let line = format!("{:<w$}{}", left, right, w = crate::vga::size().0.saturating_sub(right.len()));
    WRITER.lock().write_at(0, 0, &line, Color::Black, Color::LightGray);
}

/// Draw now and then every second.
pub fn start() {
    static WORK: spin::Once<crate::workqueue::DelayedWork> = spin::Once::new();
    let w = WORK.call_once(|| crate::workqueue::DelayedWork::new("statusbar", || {
        draw();
        WORK.get().unwrap().queue(1000);
    }));
    w.queue(0);
}
