//! SSH (Dropbear, embedded as /bin/ssh, /bin/dropbear, ...) over loopback: key login, exit
//! status, data both ways, a terminal, scp, refused keys, a killed client, kellos-sshd.
//! Skipped when Dropbear hasn't been built (tools/build-dropbear.sh).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::process::{self, exited};
use kellos::{entry_point, ext2, net, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    net::init().expect("no network");
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn have_ssh() -> bool {
    let ok = programs::find("dropbearmulti").is_some();
    if !ok { serial_println!("(skipped: Dropbear not built; run tools/build-dropbear.sh)"); }
    ok
}

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into())
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

/// No authorized keys: kellos-sshd (run at every boot) must not open the port.
#[test_case]
fn a_no_keys_no_server() {
    if !have_ssh() { return; }
    let (st, out) = sh("kellos-sshd start\nnetstat -tln | grep -c ':22 ' | sed 's/^/listening=/'\nexit 0\n");
    expect(&out, &["not started: no keys", "listening=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn b_key_login() {
    if !have_ssh() { return; }
    let (st, out) = sh("mkdir -p -m 700 /root/.ssh\n\
        ssh-keygen -t ed25519 -f /root/.ssh/id_dropbear >/dev/null 2>&1\n\
        ssh-keygen -y -f /root/.ssh/id_dropbear | grep ^ssh- > /root/.ssh/authorized_keys\n\
        chmod 600 /root/.ssh/authorized_keys\n\
        kellos-sshd start; sleep 1\n\
        ssh -y root@127.0.0.1 'echo remote=$(uname -s)' </dev/null 2>/dev/null\n\
        ssh -y root@127.0.0.1 'exit 7' </dev/null 2>/dev/null; echo \"status=$?\"\n\
        ssh -y -t root@127.0.0.1 'tty; exit 0' 2>/dev/null </dev/ptmx | grep -c /dev/pts/ | sed 's/^/pty=/'\n\
        exit 0\n");
    expect(&out, &["kellos-sshd: started", "remote=kellos", "status=7", "pty=1"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn c_data_and_scp() {
    if !have_ssh() { return; }
    let (st, out) = sh("head -c 3000000 /dev/urandom > /tmp/a\n\
        ssh -y root@127.0.0.1 'cat > /tmp/b' < /tmp/a 2>/dev/null; cmp /tmp/a /tmp/b && echo up-ok\n\
        ssh -y root@127.0.0.1 'cat /tmp/a' </dev/null 2>/dev/null > /tmp/c; cmp /tmp/a /tmp/c && echo down-ok\n\
        scp /tmp/a root@127.0.0.1:/tmp/d </dev/null >/dev/null 2>&1; cmp /tmp/a /tmp/d && echo scp-ok\n\
        exit 0\n");
    expect(&out, &["up-ok", "down-ok", "scp-ok"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn d_other_keys_are_refused() {
    if !have_ssh() { return; }
    // HOME elsewhere: the client also tries ~/.ssh/id_dropbear by itself.
    let (st, out) = sh("mkdir -p -m 700 /tmp/h/.ssh; ssh-keygen -t ed25519 -f /tmp/h/bad >/dev/null 2>&1\n\
        HOME=/tmp/h ssh -y -i /tmp/h/bad root@127.0.0.1 'echo GOT-IN' </dev/null 2>/dev/null | sed 's/GOT/HAS-GOT/'\n\
        HOME=/tmp/h ssh -y root@127.0.0.1 'echo GOT-IN' </dev/null 2>/dev/null | sed 's/GOT/HAS-GOT/'\n\
        echo refused-done\nexit 0\n");
    expect(&out, &["refused-done"]);
    assert!(!out.contains("HAS-GOT-IN"), "logged in without an authorized key:\n{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

/// A client killed while it waits in select() closes its connection, so the server's
/// session ends (signal::check_in_wait).
#[test_case]
fn e_killed_client_disconnects() {
    if !have_ssh() { return; }
    let (st, out) = sh("ssh -y root@127.0.0.1 'sleep 100' </dev/null >/dev/null 2>&1 & p=$!\n\
        sleep 2; netstat -tn | grep -c '127.0.0.1:22 .*ESTABLISHED' | sed 's/^/before=/'\n\
        kill $p; sleep 2; netstat -tn | grep -c '127.0.0.1:22 .*ESTABLISHED' | sed 's/^/after=/'\n\
        setsid sh -c '(: </dev/tty) 2>/dev/null && echo tty-opened || echo no-ctty'\n\
        kellos-sshd stop\n\
        exit 0\n");
    expect(&out, &["before=2", "after=0", "no-ctty", "kellos-sshd: stopped"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// The kernel side of the above without SSH (user/c/exittest.c).
#[test_case]
fn f_process_exit_as_seen_from_outside() {
    let (st, out) = sh("exittest\nexit $?\n");
    expect(&out, &["exittest: all ok"]);
    assert_eq!(st, exited(0), "{}", out);
}
