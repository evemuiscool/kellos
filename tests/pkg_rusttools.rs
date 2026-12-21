//! Rust command-line tools (kpkg's recipes/{ripgrep,fd,bat,eza,hyperfine,zoxide}.sh),
//! native Kellos programs built with the Kellos Rust toolchain: installed from a signed
//! repository over HTTPS (tools/runner.sh pkg_rusttools*), then each used.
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
    // Without the shell's echo of what it was given (after its `... # ` prompt): a
    // command's text isn't its result.
    let out = String::from_utf8_lossy(&out);
    let out: Vec<&str> = out.lines().filter(|l| !l.contains(" # ")).collect();
    (st, out.join("\n"))
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

const PROFILE: &str = "set -e\n. /etc/profile\ncd /root\n";
const TOOLS: &str = "ripgrep fd bat eza hyperfine zoxide";

fn run(script: &str) -> (i32, String) { sh(&alloc::format!("{}{}exit 0\n", PROFILE, script)) }

#[test_case]
fn a_install() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh(&alloc::format!("kpkg install {} || exit 1\nkpkg list\nexit 0\n", TOOLS));
    for t in TOOLS.split(' ') { expect(&out, &[&alloc::format!("installed {} ", t)]); }
    assert_eq!(st, exited(0), "{}", out);
}

/// A tree of files, made once for the tests after it, with a .gitignore.
#[test_case]
fn b_ripgrep_fd() {
    let (st, out) = run(r#"rm -rf t && mkdir -p t/src/deep t/skip t/.git && cd t && echo skip/ > .gitignore
for i in $(seq 1 200); do seq 1 500 | sed "s/^/file $i line /" > src/deep/f$i.txt; done
echo 'fn main() { println!("needle ünï"); }' > src/main.rs; echo needle > skip/x.rs; echo needle > .hidden
rg --version | head -4
rg needle | cat
rg -c 'line 500$' | wc -l | sed 's/^ */rg-files=/'
rg -P '(?<=file 7 )line 4\d\d' -o --no-filename | wc -l | sed 's/^ */pcre=/'
rg -uu -l needle | sort | tr '\n' ' '; echo
rg nothere || echo "rg-status=$?"
fd --version
fd -e rs | cat
fd -HI -t f 'x|hidden' | grep -v f1 | sort | tr '\n' ' '; echo
fd 'f1\d\d\.txt' -x echo ran | wc -l | sed 's/^ */fd-exec=/'
"#);
    expect(&out, &["ripgrep 15.2.0", "+pcre2", "src/main.rs:fn main() { println!(\"needle", "rg-files=200", "pcre=100",
                   ".hidden skip/x.rs src/main.rs", "rg-status=1", "fd 10.5.2", "fd-exec=100"]);
    assert_eq!(out.lines().filter(|l| l.trim() == "src/main.rs").count(), 1, "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn c_bat_eza() {
    let (st, out) = run(r#"cd t; bat --version
bat --color=always --paging=never --style=numbers src/main.rs | grep -c "$(printf '\033')\[38" | sed 's/^/bat-colour=/'
bat -pp src/main.rs | cat
eza --version | cat
eza --tree --level 2 --icons=never . | cat
ln -sf src/main.rs link; chmod 640 src/main.rs
eza -l --no-user --no-time --icons=never src/main.rs link | cat
eza -l --sort=size -r --no-permissions --no-time --no-user src/deep | wc -l | sed 's/^ */eza-lines=/'
"#);
    expect(&out, &["bat 0.27.0", "bat-colour=1", "needle ünï", "v0.23.5", "├── deep", ".rw-r-----", "link -> src/main.rs", "eza-lines=200"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn d_hyperfine_zoxide() {
    let (st, out) = run(r#"hyperfine --version
hyperfine -N --warmup 1 --runs 5 --export-json h.json 'sleep 0.05' 'true' 2>/dev/null | grep -E 'Time|Range|faster' | head -4
grep -c '"mean"' h.json | sed 's/^/means=/'; grep -o '"mean": 0.05' h.json | head -1
zoxide --version
export _ZO_DATA_DIR=/root/zo; mkdir -p /root/proj/kellos-src; zoxide add /root/proj/kellos-src; zoxide add /root/t
zoxide query kel; zoxide query -l | wc -l | sed 's/^ */zo=/'
bash -c 'eval "$(zoxide init bash)"; z kel; pwd | sed "s/^/z went to /"'
"#);
    expect(&out, &["hyperfine 1.20.0", "Time (mean", "means=2", "\"mean\": 0.05", "zoxide 0.11.0", "/root/proj/kellos-src", "zo=2",
                   "z went to /root/proj/kellos-src"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn y_remove() {
    let (st, out) = sh(&alloc::format!("kpkg remove {} || exit 1\n\
        [ ! -e /opt/bat ] && [ ! -e /usr/local/bin/rg ] && echo tools-gone\nexit 0\n", TOOLS));
    expect(&out, &["removed ripgrep", "tools-gone"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}
