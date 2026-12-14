//! Claude Code (the host's `claude`, a glibc Bun program) on kellos, installed as on a
//! real machine: glibc on /disk (the ramdisk's place), the program on the data
//! partition by tools/install-claude.sh (tools/runner.sh claude*). No login is used:
//! the checks stop at what works without one.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::drivers::usb;
use kellos::process::{self, exited};
use kellos::vfs::{self, mount};
use kellos::{entry_point, ext2, net, persist, programs, serial_println, tty, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    serial_println!("[test] usb: {}", usb::init());
    serial_println!("[test] net: {:?}", net::init());
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    serial_println!("{}", out.escape_ascii());
    (st, String::from_utf8_lossy(&out).into())
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

#[test_case]
fn a_installed_on_the_data_partition() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh("ls -l /opt/claude/bin/claude /usr/local/bin/claude /lib64/ld-linux-x86-64.so.2\nexit $?\n");
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn b_version() {
    let (st, out) = sh("claude --version\nexit $?\n");
    expect(&out, &["(Claude Code)"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// The interactive TUI on the console tty (no login: its first screen is onboarding).
/// All on one line, so the shell has read it all before claude takes the tty.
#[test_case]
fn c_interactive_first_screen() {
    let (_, out) = sh("export HOME=/root TERM=xterm-256color; timeout -s KILL 90 claude; stty sane; echo; echo TUI-DONE; exit 0\n");
    // The TUI places words with cursor moves (ESC [ n G), so look for single words.
    expect(&out, &["TUI-DONE", "Welcome", "Claude", "v2.", "started.", "/theme", "Dark", "Light"]);
}

/// A real request from Claude Code to Anthropic's API (DNS, TLS, HTTP from Bun on
/// kellos) with a key that can't work: the answer must be the API's own rejection.
#[test_case]
fn d_api_reachable() {
    let (_, out) = sh("export HOME=/tmp/nologin; mkdir -p $HOME; ANTHROPIC_API_KEY=sk-ant-invalid-kellos-test timeout 120 claude -p hello 2>&1; echo \"rc=$?\"; exit 0\n");
    assert!(out.contains("Invalid API key") || out.contains("invalid x-api-key") || out.contains("401"), "no API answer:\n{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
}
