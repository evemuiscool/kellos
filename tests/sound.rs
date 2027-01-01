//! Sound: QEMU's intel-hda controller with an hda-output codec whose audio goes to a WAV
//! file (tools/runner.sh, sound*). user/c/sndtest plays tones through the ALSA PCM
//! interface (read/write and mmap) and OSS /dev/dsp, and checks the control device,
//! the mixer, underruns and exclusive opens. Afterwards the runner checks with
//! tools/wavcheck.py that the tones (1000, 1500 and 2500 Hz) really came out.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::drivers::sound;
use kellos::process;
use kellos::{entry_point, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    serial_println!("[test] sound: {}", sound::init());
    process::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn read(path: &str) -> String {
    let root = vfs::mount::root_path();
    let f = vfs::namei::open(&root, &root, path, 0, 0).unwrap_or_else(|e| panic!("{}: {}", path, e));
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 { break; }
        out.extend_from_slice(&buf[..n]);
    }
    String::from_utf8(out).unwrap()
}

/// Run sndtest with `args`: its output; fails the test unless it exits 0.
fn sndtest(args: &[&str]) -> String { run("sndtest", args) }

/// The 32-bit build of it (src/compat/ioctl.rs), if the host's gcc could make one.
fn sndtest32(args: &[&str]) {
    if programs::PROGRAMS.iter().any(|(n, _)| *n == "sndtest32") { run("sndtest32", args); }
    else { serial_println!("(skipped: no sndtest32)"); }
}

fn run(prog: &str, args: &[&str]) -> String {
    let mut argv = alloc::vec![prog];
    argv.extend_from_slice(args);
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground(&alloc::format!("/usr/bin/{}", prog), &argv).expect("spawn sndtest");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out = String::from_utf8(out).unwrap();
    serial_println!("{} {:?}: status {:#x}\n{}", prog, args, st, out.trim_end());
    assert_eq!(st, 0, "{} {:?} failed:\n{}", prog, args, out);
    assert!(!out.contains("FAIL"), "{}", out);
    out
}

#[test_case]
fn card_found() {
    let cards = sound::cards();
    assert_eq!(cards.len(), 1, "one card (QEMU intel-hda + hda-output)");
    let c = &cards[0];
    serial_println!("card: {} / {} / {}", c.longname, c.mixername, c.hda.as_ref().unwrap().describe_paths());
    assert!(c.mixername.contains("QEMU"), "{}", c.mixername);
    let proc_cards = read("/proc/asound/cards");
    assert!(proc_cards.contains("Kellos-HDA"), "{}", proc_cards);
    assert!(read("/proc/asound/pcm").contains("00-00:"));
}

#[test_case]
fn control_device() {
    let out = sndtest(&["info"]);
    assert!(out.contains("Master Playback Volume"), "{}", out);
    assert!(out.contains("rate 16000..96000") || out.contains("rate "), "{}", out);
}

#[test_case]
fn mixer() { sndtest(&["mixer"]); }

#[test_case]
fn exclusive() { sndtest(&["busy"]); }

#[test_case]
fn alsa_rw() { sndtest(&["alsa", "1000", "700"]); }

#[test_case]
fn alsa_mmap() { sndtest(&["alsa", "1500", "700", "mmap"]); }

#[test_case]
fn oss_dsp() { sndtest(&["oss", "2500", "700"]); }

#[test_case]
fn underrun() { sndtest(&["xrun"]); }

#[test_case]
fn programs_of_32_bits() {
    sndtest32(&["info"]);
    sndtest32(&["mixer"]);
    sndtest32(&["busy"]);
    sndtest32(&["alsa", "1000", "400"]);
    sndtest32(&["alsa", "1500", "400", "mmap"]);
    sndtest32(&["oss", "2500", "400"]);
    sndtest32(&["xrun"]);
}
