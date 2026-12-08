//! Status bar on screen row 0: process count and uptime, redrawn once a second.
use crate::task::timer::{sleep_ms, uptime_ms};
use crate::vga::{Color, WRITER};
use alloc::format;

pub async fn run() {
    loop {
        let s = uptime_ms() / 1000;
        let left = format!(" rust-os   procs: {}", crate::process::process_count());
        let right = format!("up {:02}:{:02}:{:02} ", s / 3600, s / 60 % 60, s % 60);
        let line = format!("{:<w$}{}", left, right, w = crate::vga::size().0.saturating_sub(right.len()));
        x86_64::instructions::interrupts::without_interrupts(|| {
            WRITER.lock().write_at(0, 0, &line, Color::Black, Color::LightGray);
        });
        sleep_ms(1000).await;
    }
}
