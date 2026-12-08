//! Hardware that was looked for and not found (or deliberately left alone), so a boot
//! on a board without some legacy device continues and says what it skipped. Shown in
//! the boot log and in /proc/hardware.
use alloc::string::String;
use alloc::vec::Vec;
use crate::sync::SpinLock;

static SKIPPED: SpinLock<Vec<(&'static str, String)>> = SpinLock::new(Vec::new());

/// Record (and log) that `what` was skipped.
pub fn skipped(what: &'static str, why: &str) {
    crate::serial_println!("[hw] skipped {}: {}", what, why);
    x86_64::instructions::interrupts::without_interrupts(|| SKIPPED.lock().push((what, why.into())));
}

pub fn skipped_list() -> Vec<(&'static str, String)> {
    x86_64::instructions::interrupts::without_interrupts(|| SKIPPED.lock().clone())
}

pub fn was_skipped(what: &str) -> bool { skipped_list().iter().any(|(w, _)| *w == what) }

/// One line for the console: "skipped: ps2 (...), ata (...)".
pub fn summary() -> String {
    let l = skipped_list();
    if l.is_empty() { return String::from("all probed legacy devices present"); }
    let mut s = String::from("skipped:");
    for (i, (w, _)) in l.iter().enumerate() { s += if i == 0 { " " } else { ", " }; s += w; }
    s
}
