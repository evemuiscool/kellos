//! Rust on Kellos: rustc and cargo compiling, linking and running programs, all inside
//! Kellos. The data disk is target/test-rust.img, which the runner builds and attaches
//! instead of the usual test disk: the native toolchain (target x86_64-unknown-kellos,
//! from tools/build-kellos-toolchain.sh + tools/install-kellos-toolchain.sh) at
//! /disk/rust when it has been built, otherwise the host's Linux toolchain with gcc/ld
//! (tools/install-rust.sh) at /disk/rust-host.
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
    ext2::init().expect("test disk did not mount");
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

#[derive(Clone, Copy, PartialEq)]
enum Toolchain { Native, Host }

fn toolchain() -> Option<Toolchain> {
    let has = |dir: &str| ext2::with(|fs| fs.walk(&[String::from(dir), String::from("bin"), String::from("rustc")]).map(|_| ())).is_ok();
    if has("rust") { return Some(Toolchain::Native); }
    if has("rust-host") { return Some(Toolchain::Host); }
    serial_println!("(skipped: no toolchain on the disk; see tools/install-kellos-toolchain.sh or tools/install-rust.sh)");
    None
}

fn have_rust() -> bool { toolchain().is_some() }

fn triple() -> &'static str {
    if toolchain() == Some(Toolchain::Native) { "x86_64-unknown-kellos" } else { "x86_64-unknown-linux-gnu" }
}

/// The ABI personality (/proc/<pid>/status `Abi:`, docs/abi.md) of programs the
/// toolchain builds, and of the toolchain itself: the native one brands its executables
/// as Kellos programs; the host's Linux toolchain makes (and is) Linux binaries.
fn abi() -> &'static str {
    if toolchain() == Some(Toolchain::Native) { "kellos" } else { "linux" }
}

/// Rust source of `fn abi_of(pid: &str) -> String`: the `Abi:` line of /proc/<pid>/status.
const ABI_OF: &str = r#"fn abi_of(pid: &str) -> String {
    let s = std::fs::read_to_string(format!("/proc/{}/status", pid)).unwrap();
    s.lines().find_map(|l| l.strip_prefix("Abi:")).map(|a| a.trim().to_string()).unwrap_or_default()
}"#;

fn sh(script: &str) -> (i32, String) {
    let path = match toolchain() {
        Some(Toolchain::Native) => "/disk/rust/bin:/bin:/usr/bin",
        _ => "/disk/rust-host/bin:/bin:/usr/bin:/disk/usr/bin",
    };
    let script = format!("export PATH={} HOME=/root CARGO_HOME=/tmp/cargo-home\n{}", path, script);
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

#[test_case]
fn rustc_version() {
    if !have_rust() { return; }
    let (st, out) = sh("rustc -vV && cargo -V\nexit $?\n");
    expect(&out, &[&format!("host: {}", triple()), "LLVM version", "cargo 1."]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn rustc_hello() {
    if !have_rust() { return; }
    let (st, out) = sh(&format!(r#"mkdir -p /tmp/h && cd /tmp/h && cat > hello.rs <<'RS'
{}
fn main() {{
    let v: Vec<u64> = (1..=10).map(|x| x * x).collect();
    println!("hello from rustc on {{}}: {{}}", std::env::consts::OS, v.iter().sum::<u64>());
    println!("hello abi={{}}", abi_of("self"));
    // The dynamic linker mapped into this process, if any.
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    let ld = maps.lines().find_map(|l| l.find("/lib/ld-").map(|i| &l[i..])).unwrap_or("none");
    println!("hello interp={{}}", ld);
}}
RS
rustc hello.rs && ./hello
{}
exit $?
"#, ABI_OF, if toolchain() == Some(Toolchain::Native) {
        // Dynamically linked (the Kellos libc's dynamic linker), and static non-PIE (no
        // interpreter): branded too.
        "rustc -C target-feature=-crt-static -o hello-dyn hello.rs && ./hello-dyn | sed s/hello/dyn/ &&\n\
         rustc -C relocation-model=static -o hello-static hello.rs && ./hello-static | sed s/hello/static/"
    } else { "" }));
    let os = if toolchain() == Some(Toolchain::Native) { "kellos" } else { "linux" };
    expect(&out, &[&format!("hello from rustc on {}: 385", os), &format!("hello abi={}", abi())]);
    if toolchain() == Some(Toolchain::Native) {
        expect(&out, &["hello interp=none", "dyn from rustc on kellos: 385", "dyn abi=kellos",
                       "dyn interp=/lib/ld-kellos-x86_64.so.1", "static from rustc on kellos: 385",
                       "static abi=kellos", "static interp=none"]);
    }
    assert_eq!(st, exited(0), "{}", out);
}

/// Optimised build with threads, channels, a panic caught by catch_unwind (unwinding
/// through libgcc_s), files and process spawning.
#[test_case]
fn rustc_std_optimised() {
    if !have_rust() { return; }
    let (st, out) = sh(r#"mkdir -p /tmp/s && cd /tmp/s && cat > s.rs <<'RS'
use std::{sync::mpsc, thread, collections::HashMap, io::Write};
fn main() {
    let (tx, rx) = mpsc::channel();
    let hs: Vec<_> = (0..8u64).map(|i| { let tx = tx.clone(); thread::spawn(move || tx.send((i, (0..100_000u64).map(|x| x % (i + 2)).sum::<u64>())).unwrap()) }).collect();
    drop(tx);
    for h in hs { h.join().unwrap(); }
    let m: HashMap<u64, u64> = rx.iter().collect();
    println!("threads {} {}", m.len(), m[&0]);
    let r = std::panic::catch_unwind(|| { let v: Vec<i32> = Vec::new(); v[3] });
    println!("caught {}", r.is_err());
    let p = "/tmp/s/out.txt";
    std::fs::File::create(p).unwrap().write_all(b"file ok").unwrap();
    println!("{}", std::fs::read_to_string(p).unwrap());
    let o = std::process::Command::new("/bin/echo").arg("spawned").output().unwrap();
    print!("{}", String::from_utf8_lossy(&o.stdout));
}
RS
rustc -O -C codegen-units=4 s.rs 2>&1 && ./s
exit $?
"#);
    expect(&out, &["threads 8 50000", "caught true", "file ok", "spawned"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// cargo: a workspace with a library, a proc-macro crate (rustc dlopens it), a build
/// script, and a test, built offline.
#[test_case]
fn rustc_cargo_project() {
    if !have_rust() { return; }
    let (st, out) = sh(&format!(r#"set -e
rm -rf /tmp/ws && mkdir -p /tmp/ws/app/src /tmp/ws/mac/src && cd /tmp/ws
cat > Cargo.toml <<'T'
[workspace]
members = ["app", "mac"]
resolver = "2"
T
cat > mac/Cargo.toml <<'T'
[package]
name = "mac"
version = "0.1.0"
edition = "2021"
[lib]
proc-macro = true
T
cat > mac/src/lib.rs <<'RS'
use proc_macro::TokenStream;
{abi_of}
#[proc_macro]
pub fn answer(_: TokenStream) -> TokenStream {{ "6 * 7".parse().unwrap() }}
/// The ABI of the process the macro runs in: rustc's.
#[proc_macro]
pub fn rustc_abi(_: TokenStream) -> TokenStream {{ format!("{{:?}}", abi_of("self")).parse().unwrap() }}
RS
cat > app/Cargo.toml <<'T'
[package]
name = "app"
version = "0.1.0"
edition = "2021"
[dependencies]
mac = {{ path = "../mac" }}
T
cat > app/build.rs <<'RS'
{abi_of}
fn main() {{
    println!("cargo:rustc-env=BUILT_BY=build-script-{{}}", std::env::var("TARGET").unwrap());
    // The build script's own ABI, and that of its parent, cargo.
    println!("cargo:rustc-env=BUILD_ABI={{}}", abi_of("self"));
    println!("cargo:rustc-env=CARGO_ABI={{}}", abi_of(&std::os::unix::process::parent_id().to_string()));
}}
RS
cat > app/src/main.rs <<'RS'
{abi_of}
fn add(a: i32, b: i32) -> i32 {{ a + b }}
fn main() {{
    println!("cargo app: answer={{}} {{}}", mac::answer!(), env!("BUILT_BY"));
    println!("abis: app={{}} rustc={{}} build-script={{}} cargo={{}}", abi_of("self"), mac::rustc_abi!(), env!("BUILD_ABI"), env!("CARGO_ABI"));
}}
#[test] fn adds() {{ assert_eq!(add(2, 2), 4); }}
RS
cargo build --offline 2>&1
cargo run --offline -q 2>&1
cargo test --offline -q 2>&1
echo cargo-done
exit 0
"#, abi_of = ABI_OF));
    let a = abi();
    expect(&out, &[
        &format!("cargo app: answer=42 build-script-{}", triple()),
        &format!("abis: app={a} rustc={a} build-script={a} cargo={a}"),
        "test result: ok. 1 passed",
        "cargo-done",
    ]);
    assert_eq!(st, exited(0), "{}", out);
}

/// std::os::kellos and the libc crate's Kellos port: kellos_abi_info, the first
/// Kellos-only system call, from a program the native rustc builds on Kellos (the same
/// source tools/build-dynamic.sh cross-builds on the host as rabiinfo).
#[test_case]
fn rustc_kellos_abi_info() {
    if toolchain() != Some(Toolchain::Native) { return; }
    let src = include_str!("../user/kellos/abiinfo.rs");
    let (st, out) = sh(&format!(r#"mkdir -p /tmp/k && cd /tmp/k && cat > abiinfo.rs <<'RS'
{src}
RS
export RUSTC_BOOTSTRAP=1
rustc -O abiinfo.rs && ./abiinfo &&
rustc -C target-feature=-crt-static -o abiinfo-dyn abiinfo.rs && ./abiinfo-dyn
exit $?
"#));
    for p in ["abiinfo", "abiinfo-dyn"] {
        expect(&out, &[&format!("{p} std abi_info: abi_version=1 versions=1..=1 personality=Kellos cpus="),
                       &format!("{p} std features=LINUX_ABI"),
                       &format!("{p} std release=0.2.0 build="),
                       &format!("{p} libc kellos_abi_info=128 size=128 syscall(1024)=8 same_features=true\n"),
                       &format!("{p} std::os::kellos::fs st_ino(/)=")]);
    }
    assert_eq!(st, exited(0), "{}", out);
}

/// The host toolchain's C compiler (for build scripts using the cc crate) works too.
#[test_case]
fn rustc_cc() {
    if toolchain() != Some(Toolchain::Host) { return; }
    let (st, out) = sh(r#"cd /tmp && printf '#include <stdio.h>\nint main(void){printf("cc ok %%d\\n", 6*7);return 0;}\n' > c.c && cc -O2 -o c c.c && ./c
exit $?
"#);
    expect(&out, &["cc ok 42"]);
    assert_eq!(st, exited(0), "{}", out);
}
