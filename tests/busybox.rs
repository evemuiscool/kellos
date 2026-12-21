//! BusyBox (static musl build) running on kellos: the ash shell and a cross-section of
//! applets. Skipped when BusyBox hasn't been built (tools/build-busybox.sh).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use kellos::process::{self, exited};
use kellos::{ext2, vfs, net, programs, serial_println, tty};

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

fn have_busybox() -> bool {
    let ok = programs::find("busybox").is_some();
    if !ok { serial_println!("(skipped: BusyBox not built; run tools/build-busybox.sh)"); }
    ok
}

/// Run a script with BusyBox ash, stdin from the test script queue.
fn ash(script: &str) -> (i32, String) {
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

#[test_case]
fn ash_language() {
    if !have_busybox() { return; }
    let (st, out) = ash(r#"
echo $((6 * 7))
for i in 1 2 3; do printf "n%s " $i; done; echo
f() { echo "func got $1"; return 3; }; f arg; echo "ret $?"
x=hello; echo "${x}-world ${#x}"
case foo in f*) echo matched;; esac
if [ -d /disk ]; then echo isdir; fi
echo $(echo command substitution) "$(uname -s)"
trap 'echo trapped USR1' USR1; kill -USR1 $$; echo after-trap
sleep 1 & wait $!; echo "bg exit $?"
exit 7
"#);
    assert_eq!(st, exited(7), "{}", out);
    expect(&out, &["42\n", "n1 n2 n3", "func got arg\nret 3", "hello-world 5", "matched", "isdir",
                   "command substitution kellos", "trapped USR1\nafter-trap", "bg exit 0"]);
}

#[test_case]
fn text_tools_and_pipes() {
    if !have_busybox() { return; }
    let (_, out) = ash(r#"
seq 10 | awk '{s+=$1} END {print "sum", s}'
printf 'b\na\nc\na\n' | sort | uniq -c | sed 's/^ *//'
echo hello world | tr a-z A-Z | rev
echo one two three | wc -w
yes | head -n 3 | tr -d '\n'; echo
echo abc | md5sum
grep -c root /etc/passwd
exit
"#);
    expect(&out, &["sum 55", "2 a\n1 b\n1 c", "DLROW OLLEH", "3\n", "yyy\n",
                   "0bee89b07a248e27c83fc3d5951213c1", "1\n"]);
}

#[test_case]
fn files_on_ext2() {
    if !have_busybox() { return; }
    let (_, out) = ash(r#"
mkdir -p /disk/bb/sub && echo data > /disk/bb/sub/f
cp /disk/bb/sub/f /disk/bb/g && mv /disk/bb/sub /disk/bb/moved
find /disk/bb | sort
cat /disk/bb/moved/f /disk/bb/g
tar cf /tmp/t.tar -C /disk bb && tar tf /tmp/t.tar | sort | head -n 2
cat /etc/motd | gzip | gunzip | head -n 1
rm -r /disk/bb && ls /disk/bb
df /disk | tail -n 1 | awk '{print $1, $6}'
exit
"#);
    expect(&out, &["/disk/bb\n/disk/bb/g\n/disk/bb/moved\n/disk/bb/moved/f", "data\ndata",
                   "bb/\nbb/g", "Welcome to Kellos!", "No such file or directory", "/dev/ahci0p1 /disk"]);
}

#[test_case]
fn processes_via_proc() {
    if !have_busybox() { return; }
    let (_, out) = ash("sleep 5 &\nps\ncat /proc/$!/cmdline | tr '\\0' ' '; echo\nkill $!\nwait\nfree | head -n 2 | tail -n 1 | awk '{print $1}'\nexit\n");
    expect(&out, &["PID   USER     TIME  COMMAND", "sleep 5", "Mem:"]);
}

#[test_case]
fn kernel_threads_in_ps_and_immune_to_kill() {
    if !have_busybox() { return; }
    let t = kellos::kthread::spawn("kdemo", || {
        while !kellos::kthread::kthread_should_stop() { kellos::timer::msleep(5); }
        0
    });
    let (_, out) = ash(&alloc::format!("ps | grep kdemo\nkill -9 {0}; echo kill=$?\nsleep 1\nps | grep -c '\\[kdemo\\]'\nexit\n", t.pid));
    expect(&out, &["[kdemo]", "kill=0"]);
    assert!(kellos::process::proc_info(t.pid).is_some(), "kill -9 from the shell killed a kernel thread:\n{}", out);
    assert_eq!(t.stop(), 0);
}

#[test_case]
fn wget_through_our_tcp() {
    if !have_busybox() { return; }
    // The host side of QEMU's network: a connection refused by 10.0.2.2:1 proves the
    // whole socket path without needing the internet.
    let (_, out) = ash("wget -q -O - http://10.0.2.2:1/ ; echo rc=$?\nexit\n");
    expect(&out, &["Connection refused", "rc=1"]);
}

/// Performance canary (not asserted beyond correctness): BusyBox httpd serves a 4 MiB
/// file over loopback TCP to BusyBox wget, through pipes, sockets and the scheduler.
#[test_case]
fn httpd_wget_transfer_time() {
    if !have_busybox() { return; }
    let (st, out) = ash("dd if=/dev/zero of=/tmp/big bs=4096 count=1024 2>/dev/null\n\
        httpd -f -p 8081 -h /tmp &\nH=$!\nsleep 1\necho start\n\
        wget -q -O - http://127.0.0.1:8081/big | wc -c\necho done\nkill $H\nwait\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["4194304"]);
    // Time just the transfers (httpd already listening): best of 3.
    use core::sync::atomic::Ordering::Relaxed;
    let (n0, h0, t0) = (kellos::process::IDLE_NS.load(Relaxed), kellos::process::IDLE_HLTS.load(Relaxed), kellos::time::monotonic_ns());
    let (_, out2) = ash("httpd -f -p 8082 -h /tmp &\nH=$!\nsleep 1\n\
        for i in 1 2 3; do time wget -q -O /dev/null http://127.0.0.1:8082/big; done\necho rc=$?\nkill $H\nwait\nexit 0\n");
    expect(&out2, &["rc=0", "real"]);
    // BusyBox time: "real\t0m 1.23s"
    let best = out2.lines().filter_map(|l| l.strip_prefix("real")).filter_map(|r| {
        let r = r.trim().trim_end_matches('s');
        let (m, s) = r.split_once('m')?;
        let (si, sf) = s.trim().split_once('.')?;
        Some(m.parse::<u64>().ok()? * 60_000 + si.parse::<u64>().ok()? * 1000 + sf.parse::<u64>().ok()? * 10)
    }).min().expect("no timing");
    serial_println!("[perf] httpd -> wget 4 MiB over loopback: best of 3 = {} ms (whole script {} ms, {} ms idle in {} halts)", best,
        (kellos::time::monotonic_ns() - t0) / 1_000_000, (kellos::process::IDLE_NS.load(Relaxed) - n0) / 1_000_000, kellos::process::IDLE_HLTS.load(Relaxed) - h0);
}

#[test_case]
fn terminal_answers_cursor_position_report() {
    // Raw mode, then ask the terminal where the cursor is: the reply arrives as input.
    let mut t = tty::termios();
    let saved = t;
    t.lflag &= !(tty::ICANON | tty::ECHO);
    tty::set_termios(t, true);
    tty::write(b"\x1b[5;10H\x1b[6n");
    assert_eq!(tty::available(), b"\x1b[5;10R".len());
    tty::set_termios(saved, true);
}

/// The kernel log: BusyBox dmesg reads it through syslog(2) (SYSLOG_ACTION_READ_ALL);
/// /proc/kmsg and /dev/kmsg are the same ring as text and as kmsg records.
#[test_case]
fn dmesg_reads_the_kernel_log() {
    if !have_busybox() { return; }
    kellos::serial_println!("kmsg-marker-8842");
    let (st, out) = ash("dmesg | grep -c kmsg-marker-8842\ndmesg | grep -m1 -o 'ACPI rev [0-9]'\ngrep -c kmsg-marker-8842 /proc/kmsg\ngrep -m1 -o '^6,[0-9]*,[0-9]*,-;.*kmsg-marker-8842' /dev/kmsg\nexit\n");
    assert_eq!(st, 0, "{}", out);
    expect(&out, &["ACPI rev ", ",-;"]); // rev 2 under OVMF, 0 under SeaBIOS
    let ones = out.lines().filter(|l| l.trim() == "1").count();
    assert!(ones >= 2, "marker once in dmesg and once in /proc/kmsg: {}", out);
    // Timestamps: "[    1.234567] " on every line.
    let snap = kellos::klog::snapshot();
    let text = core::str::from_utf8(&snap).unwrap();
    let line = text.lines().find(|l| l.contains("kmsg-marker-8842")).unwrap();
    assert!(line.starts_with('[') && line.as_bytes()[13] == b']', "{}", line);
}

/// Writing to /dev/kmsg logs the text as a kernel message, minus a "<level>" prefix.
#[test_case]
fn dev_kmsg_write_logs() {
    if !have_busybox() { return; }
    let (st, out) = ash("echo '<4>kmsg-write-5531' > /dev/kmsg\necho plain-kmsg-5531 > /dev/kmsg\ndmesg | grep -c -e -5531\nexit\n");
    assert_eq!(st, 0, "{}", out);
    let snap = kellos::klog::snapshot();
    let text = core::str::from_utf8(&snap).unwrap();
    assert!(text.lines().any(|l| l.ends_with("] kmsg-write-5531")), "{}", text);
    assert!(text.lines().any(|l| l.ends_with("] plain-kmsg-5531")), "{}", text);
    expect(&out, &["2"]);
}

/// execve takes what Linux does: a string of up to 128 KiB, thousands of arguments, and
/// 2 MiB in all, and refuses more with E2BIG ("Argument list too long"). Build tools
/// need it: aclocal runs autom4te through `sh -c` with a command of many kilobytes.
#[test_case]
fn exec_argument_limits() {
    if !have_busybox() { return; }
    let (st, out) = ash(r#"
x=$(head -c 100000 /dev/zero | tr '\0' a)
/bin/sh -c 'echo "one arg of ${#1} bytes"' sh "$x"
set -- $(seq 1 5000)
/bin/sh -c 'echo "$# args, last $5000"' sh "$@"
X="$x" /bin/sh -c 'echo "environment string of ${#X} bytes"'
y=$(head -c 140000 /dev/zero | tr '\0' b)
echo "too long refused: $(/bin/sh -c : sh "$y" 2>&1 | grep -c 'Argument list too long')"
set --; for i in $(seq 1 30); do set -- "$@" "$x"; done
echo "too much refused: $(/bin/sh -c : sh "$@" 2>&1 | grep -c 'Argument list too long')"
exit 0
"#);
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["one arg of 100000 bytes", "5000 args, last 5000", "environment string of 100000 bytes",
                   "too long refused: 1", "too much refused: 1"]);
}

/// Scripts that find their interpreter through `#!/usr/bin/env` start.
#[test_case]
fn env_shebang() {
    if !have_busybox() { return; }
    let (st, out) = ash("printf '#!/usr/bin/env sh\\necho \"env shebang ran with $# args\"\\n' > /tmp/envsh\n\
        chmod +x /tmp/envsh\n/tmp/envsh a b\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["env shebang ran with 2 args"]);
}
