//! Kellos building itself: the native GCC and Rust toolchain, on Kellos, compile this
//! kernel from its source with no network (vendored crates) and no host tools. The data
//! disk is target/test-selfhost.img (tools/install-selfhost.sh): /disk/rust, /disk/gcc,
//! /disk/vendor, /disk/.cargo/config.toml and the tree at /disk/src/kellos. Afterwards
//! the runner takes the kernel built here off the disk and boots it.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::process::{self, exited};
use kellos::{entry_point, ext2, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("selfhost disk did not mount");
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

/// Runs `script` in /bin/sh with the self-hosting environment; (status, output).
fn sh(script: &str) -> (i32, String) {
    let script = format!(
        "export PATH=/disk/rust/bin:/disk/gcc/bin:/bin:/usr/bin HOME=/root CARGO_HOME=/disk/.cargo RUSTC_BOOTSTRAP=1\n. /disk/etc/profile.d/kellos-gcc.sh\n{}",
        script
    );
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out: String = String::from_utf8_lossy(&out).into();
    serial_println!("{}", out);
    (st, out)
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

/// The native GCC and binutils: a C program compiled, linked and run, branded Kellos.
#[test_case]
fn selfhost_gcc() {
    let (st, out) = sh(r#"gcc --version | head -1 && ld --version | head -1 && ar --version | head -1
mkdir -p /tmp/c && cd /tmp/c && cat > hello.c <<'C'
#include <stdio.h>
#include <string.h>
int main(void) {
    char buf[64] = "";
    FILE *f = fopen("/proc/self/status", "r");
    while (f && fgets(buf, sizeof buf, f)) if (!strncmp(buf, "Abi:", 4)) break;
    printf("hello from gcc on kellos, %s", buf);
    return 0;
}
C
gcc -O2 -o hello hello.c && ./hello
exit $?
"#);
    expect(&out, &["gcc (GCC) 14.2.0", "GNU ld (GNU Binutils) 2.44", "hello from gcc on kellos, Abi:"]);
    assert!(out.contains("Abi:\tkellos") || out.contains("Abi: kellos"), "gcc's program is not a Kellos program:\n{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

/// The kernel: `cargo build` of /disk/src/kellos (build-std, the C in csrc/, the user
/// programs), producing target/x86_64-kellos/debug/kellos, an x86_64 ELF executable.
#[test_case]
fn selfhost_kernel() {
    let (st, out) = sh(r#"cd /disk/src/kellos && cargo build --offline > /tmp/build.log 2>&1
r=$?
tail -30 /tmp/build.log
k=target/x86_64-kellos/debug/kellos
[ -f $k ] && echo "kernel: $(wc -c < $k) bytes, magic $(head -c 4 $k | od -An -c | tr -d ' ')"
sync   # the runner reads the kernel off the disk afterwards
exit $r
"#);
    expect(&out, &["Finished `dev` profile", "kernel: ", "magic 177ELF"]);
    assert_eq!(st, exited(0), "{}", out);
}
