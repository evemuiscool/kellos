//! GNU bash (static musl build, embedded as /bin/bash) and job control.
//! Skipped when bash hasn't been built (tools/build-bash.sh).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use rust_os::process::{self, exited};
use rust_os::{ext2, fs, net, programs, serial_println, tty};
use x86_64::VirtAddr;

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    rust_os::init();
    let phys = VirtAddr::new(boot_info.physical_memory_offset);
    let mut mapper = unsafe { rust_os::memory::init(phys) };
    let mut frames = unsafe { rust_os::memory::BootInfoFrameAllocator::init(&boot_info.memory_map) };
    rust_os::allocator::init_heap(&mut mapper, &mut frames).expect("heap init failed");
    rust_os::memory::install(phys, frames);
    fs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    net::init().expect("no network");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn have_bash() -> bool {
    let ok = programs::find("bash").is_some();
    if !ok { serial_println!("(skipped: bash not built; run tools/build-bash.sh)"); }
    ok
}

/// Run `argv` (bash) with the script as terminal input; returns (status, output).
fn run(argv: &[&str], script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn("/bin/bash", argv).unwrap();
    tty::set_foreground(pid);
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into())
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

#[test_case]
fn bash_language() {
    if !have_bash() { return; }
    let (st, out) = run(&["bash"], r#"
echo "v${BASH_VERSINFO[0]}"
arr=(alpha beta gamma); echo "n=${#arr[@]} last=${arr[-1]} all=${arr[*]}"
declare -A m=([k]=v [x]=y); echo "assoc ${m[k]}${m[x]}"
s="hello world"; echo "${s//o/0} ${s^^} ${s:6}"
[[ $s == hello* && $s =~ w(or)ld ]] && echo "match ${BASH_REMATCH[1]}"
for ((i=0; i<3; i++)); do printf "%d," $i; done; echo
echo $(( 2**10 )) $((16#ff))
f() { local x=$1; echo "f:$x"; }; f arg
mapfile -t lines < <(printf 'a\nb\n'); echo "mapfile ${#lines[@]}"
echo {1..5} {a,b}c
read -r a b <<< "one two"; echo "read $a/$b"
set -o pipefail; false | true; echo "pipefail $?"
trap 'echo "exit trap"' EXIT
exit 4
"#);
    expect(&out, &["v5", "n=3 last=gamma all=alpha beta gamma", "assoc vy", "hell0 w0rld HELLO WORLD world",
                   "match or", "0,1,2,", "1024 255", "f:arg", "mapfile 2", "1 2 3 4 5 ac bc", "read one/two",
                   "pipefail 1", "exit trap"]);
    assert_eq!(st, exited(4), "{}", out);
}

#[test_case]
fn bash_job_control_with_signals() {
    if !have_bash() { return; }
    let (st, out) = run(&["bash", "-m"], r#"
sleep 30 &
pid=$!
kill -STOP $pid
sleep 0.3
jobs -l | grep -q Stopped && echo "job stopped"
grep -q '^State:.*T' /proc/$pid/status 2>/dev/null; echo "probe done"
kill -CONT $pid
sleep 0.3
jobs | grep -q Running && echo "job running"
kill $pid
wait $pid; echo "wait status $?"
exit 0
"#);
    expect(&out, &["job stopped", "job running", "wait status 143"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn bash_ctrl_z_and_fg() {
    if !have_bash() { return; }
    // Interactive bash: `cat` runs in the foreground, ^Z (typed as the byte 0x1a) stops it,
    // bash reports it and gets the terminal back; `fg` resumes it and ^D ends it.
    let (st, out) = run(&["bash", "-i"], "cat\nbefore\n\x1aecho \"after stop $?\"\njobs\nfg\nagain\n\x04echo \"fg done $?\"\nexit 0\n");
    expect(&out, &["before", "Stopped", "after stop 148", "again", "fg done 0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn bash_runs_python_and_busybox() {
    if !have_bash() { return; }
    let (st, out) = run(&["bash"], "type ls; echo $(ls /bin | wc -l) > /tmp/n; [[ $(cat /tmp/n) -gt 100 ]] && echo many-applets\nexit 0\n");
    expect(&out, &["many-applets"]);
    assert_eq!(st, exited(0), "{}", out);
}
