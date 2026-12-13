//! Integration tests: real user programs under the preemptive scheduler.
//! The test harness itself runs as pid 0 and spawns/waits like a tiny init.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use rust_os::process::{self, signaled, exited};
use rust_os::task::timer::uptime_ms;
use rust_os::{vfs, programs, tty};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn start_capture(stdin: &str) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(stdin.bytes());
    });
}

fn take_capture() -> String {
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    String::from_utf8(out).unwrap()
}

/// Run a program in the foreground; returns (wait status, output).
fn run(path: &str, argv: &[&str], stdin: &str) -> (i32, String) {
    start_capture(stdin);
    let pid = process::spawn_foreground(path, argv).expect("spawn failed");
    let st = process::wait_blocking(pid);
    (st, take_capture())
}

#[test_case]
fn hello_runs_in_ring3_with_args() {
    let (st, out) = run("/usr/bin/hello", &["hello", "foo", "bar"], "");
    assert_eq!(st, exited(0));
    assert!(out.contains("running in ring 3"), "{}", out);
    assert!(out.contains("argc = 3: [hello] [foo] [bar]"), "{}", out);
}

#[test_case]
fn rust_program_exit_status() {
    let (st, out) = run("/usr/bin/rust-hello", &["rust-hello"], "");
    assert_eq!(st, exited(42), "{}", out);
}

#[test_case]
fn brk_and_mmap_work() {
    let (st, out) = run("/usr/bin/memtest", &["memtest"], "");
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("munmap ok"), "{}", out);
}

#[test_case]
fn kernel_memory_access_is_sigsegv() {
    let (st, out) = run("/usr/bin/segv", &["segv"], "");
    assert_eq!(st, signaled(process::SIGSEGV), "{}", out);
}

#[test_case]
fn read_from_stdin() {
    let (st, out) = run("/usr/bin/rev", &["rev"], "hello\nrust-os\nquit\n");
    assert_eq!(st, exited(0));
    assert!(out.contains("olleh") && out.contains("so-tsur"), "{}", out);
}

#[test_case]
fn fork_and_wait() {
    let (st, out) = run("/usr/bin/forktest", &["forktest"], "");
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("exit codes sum to 15"), "{}", out);
}

#[test_case]
fn fork_is_copy_on_write() {
    let (st, out) = run("/usr/bin/cowtest", &["cowtest"], "");
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("cow ok"), "{}", out);
}

#[test_case]
fn preemption_lets_other_processes_run() {
    // `spin` never yields; without preemption nothing else would ever run again.
    let spinner = process::spawn("/usr/bin/spin", &["spin"]).unwrap();
    let (st, out) = run("/usr/bin/hello", &["hello"], "");
    assert_eq!(st, exited(0), "{}", out);
    assert!(process::kill(spinner, process::SIGKILL));
    assert_eq!(process::wait_blocking(spinner), signaled(process::SIGKILL));
}

#[test_case]
fn sleeping_processes_overlap() {
    let t0 = uptime_ms();
    let a = process::spawn("/usr/bin/sleep", &["sleep", "1"]).unwrap();
    let b = process::spawn("/usr/bin/sleep", &["sleep", "1"]).unwrap();
    assert_eq!(process::wait_blocking(a), exited(0));
    assert_eq!(process::wait_blocking(b), exited(0));
    let dt = uptime_ms() - t0;
    assert!(dt >= 950 && dt < 1800, "two 1s sleeps in parallel took {} ms", dt);
}

#[test_case]
fn shell_session() {
    let script = "\
echo hello world > /tmp/f
echo second line >> /tmp/f
cat /tmp/f
mkdir /tmp/d
cd /tmp/d
pwd
ls /bin
nosuchcmd
segv
forktest > /tmp/ft
cat < /tmp/ft
cat /proc/ps
exit 3
";
    let (st, out) = run("/usr/bin/sh", &["sh"], script);
    assert_eq!(st, exited(3), "{}", out);
    for want in ["hello world\nsecond line", "/tmp/d $", "forktest", "rust-hello",
                 "nosuchcmd: command not found", "Segmentation fault", "sum to 15", "PID  PPID"] {
        assert!(out.contains(want), "missing {:?} in:\n{}", want, out);
    }
}

#[test_case]
fn pipelines() {
    let script = "\
echo hello pipes | rev
cat /etc/hostname /etc/hostname | wc -l
echo one two three | rev | rev | wc
yes | head -n 2
cat /etc/motd | head -n 1 | rev > /tmp/r
cat /tmp/r
exit
";
    let (st, out) = run("/usr/bin/sh", &["sh"], script);
    assert_eq!(st, exited(0), "{}", out);
    let nprogs = 2; // two files listed
    for want in [String::from("sepip olleh\n"), alloc::format!("{}\n", nprogs),
                 String::from("      1       3      14\n"), String::from("y\ny\n/ $"),
                 String::from("!so-tsur ot emocleW")] {
        assert!(out.contains(want.as_str()), "missing {:?} in:\n{}", want, out);
    }
    // `yes` was killed by SIGPIPE when `head` exited: nothing left running.
    assert_eq!(process::process_count(), 0, "{:?}", process::ps());
}

#[test_case]
fn signal_handlers() {
    let (st, out) = run("/usr/bin/sigtest", &["sigtest"], "");
    assert!(out.contains("all signal tests passed"), "{}", out);
    assert_eq!(st, exited(0));
}

/// uids/gids, groups, capabilities and kill permissions (user/c/credtest.c): a child
/// that drops to nobody can't get root back or signal root's processes.
#[test_case]
fn credentials_and_kill_permissions() {
    let (st, out) = run("/usr/bin/credtest", &["credtest"], "");
    assert!(out.contains("credtest: ok"), "{}", out);
    assert_eq!(st, exited(0));
}

#[test_case]
fn pipe_eof_and_epipe() {
    // Directly through the syscall layer's building blocks.
    use rust_os::pipe;
    let p = pipe::new();
    assert_eq!(pipe::write(&p, b"abc", false), Ok(3));
    let mut b = [0u8; 8];
    assert_eq!(pipe::read(&p, &mut b, false), Ok(3));
    assert_eq!(pipe::read(&p, &mut b, true), Err(rust_os::syscall::errno::EAGAIN));
    pipe::close_end(&p, true);
    assert_eq!(pipe::read(&p, &mut b, false), Ok(0), "no writers: EOF");
}

#[test_case]
fn exec_rejects_non_elf() {
    assert!(process::spawn("/etc/motd", &["motd"]).is_err());
    assert!(process::spawn("/usr/bin/nope", &["nope"]).is_err());
}

#[test_case]
fn no_memory_leaks() {
    run("/usr/bin/memtest", &["memtest"], "");
    let frames = process::frames_in_use();
    let heap = rust_os::allocator::heap_free_bytes();
    for _ in 0..10 {
        assert_eq!(run("/usr/bin/memtest", &["memtest"], "").0, exited(0));
        assert_eq!(run("/usr/bin/segv", &["segv"], "").0, signaled(process::SIGSEGV));
        assert_eq!(run("/usr/bin/forktest", &["forktest"], "").0, exited(0));
        assert_eq!(run("/usr/bin/cowtest", &["cowtest"], "").0, exited(0));
    }
    assert_eq!(process::frames_in_use(), frames, "physical frames leaked");
    assert!(rust_os::allocator::heap_free_bytes() + 64 * 1024 >= heap, "kernel heap leaked");
}

#[test_case]
fn signals_restart_blocking_calls() {
    // EINTR vs SA_RESTART on a pipe read and wait4, stop/continue, and 20000 pipe
    // ping-pong round trips plus a 700 KB producer/consumer stream (lost wakeups hang).
    let t0 = rust_os::time::monotonic_ns();
    let (i0, k0) = (timer_irqs(), rust_os::task::timer::ticks());
    let (f0, r0) = (rust_os::timer::FIRED.load(core::sync::atomic::Ordering::Relaxed), rust_os::softirq::RUNS.load(core::sync::atomic::Ordering::Relaxed));
    let (n0, h0) = (rust_os::process::IDLE_NS.load(core::sync::atomic::Ordering::Relaxed), rust_os::process::IDLE_HLTS.load(core::sync::atomic::Ordering::Relaxed));
    let (st, out) = run("/usr/bin/restarttest", &["restarttest", "20000"], "");
    rust_os::serial_println!("[perf] restarttest (20000 round trips + 700 KB stream): {} ms, {} timer irqs, {} ticks, idle {} ms in {} halts, {} timers fired, {} softirqs",
        (rust_os::time::monotonic_ns() - t0) / 1_000_000, timer_irqs() - i0, rust_os::task::timer::ticks() - k0,
        (rust_os::process::IDLE_NS.load(core::sync::atomic::Ordering::Relaxed) - n0) / 1_000_000,
        rust_os::process::IDLE_HLTS.load(core::sync::atomic::Ordering::Relaxed) - h0,
        rust_os::timer::FIRED.load(core::sync::atomic::Ordering::Relaxed) - f0, rust_os::softirq::RUNS.load(core::sync::atomic::Ordering::Relaxed) - r0);
    assert!(out.contains("all restart tests passed"), "{}", out);
    assert_eq!(st, exited(0));
}

#[test_case]
fn futex_wait_wake_timeout() {
    let (st, out) = run("/usr/bin/futextest", &["futextest"], "");
    assert!(out.contains("all futex tests passed"), "{}", out);
    assert_eq!(st, exited(0));
    assert_eq!(rust_os::futex::waiters(), 0, "futex waiters left behind");
}

#[test_case]
fn eventfd_counter_semaphore_poll() {
    let (st, out) = run("/usr/bin/eventfdtest", &["eventfdtest"], "");
    assert!(out.contains("all eventfd tests passed"), "{}", out);
    assert_eq!(st, exited(0));
}

#[test_case]
fn timerfd_signalfd_inotify_shm() {
    let (st, out) = run("/usr/bin/fdtimertest", &["fdtimertest"], "");
    for c in ["timerfd", "signalfd", "misc", "seals", "gs"] {
        assert!(out.contains(&alloc::format!("ok {}", c)), "case {} missing:\n{}", c, out);
    }
    assert!(out.contains("all fdtimer tests passed"), "{}", out);
    assert_eq!(st, exited(0));
}

#[test_case]
fn epoll() {
    let (st, out) = run("/usr/bin/epolltest", &["epolltest"], "");
    for c in ["errors", "level", "edge", "closing", "blocking", "nested", "sockets", "signals"] {
        assert!(out.contains(&alloc::format!("ok {}", c)), "case {} missing:\n{}", c, out);
    }
    assert!(out.contains("epolltest: all ok"), "{}", out);
    assert_eq!(st, exited(0));
}

#[test_case]
fn pseudo_terminals() {
    let (st, out) = run("/usr/bin/ptytest", &["ptytest"], "");
    assert!(out.contains("all pty tests passed"), "{}", out);
    assert_eq!(st, exited(0));
    assert_eq!(rust_os::pty::count(), 0, "ptys left behind");
}

#[test_case]
fn unix_sockets() {
    let (st, out) = run("/usr/bin/unixtest", &["unixtest"], "");
    for c in ["pair_stream", "pair_msgs", "path", "abstract_dgram", "rights", "ns"] {
        assert!(out.contains(&alloc::format!("ok {}", c)), "case {} missing:\n{}", c, out);
    }
    assert!(out.contains("unixtest: all ok"), "{}", out);
    assert_eq!(st, exited(0));
}

fn timer_irqs() -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    rust_os::interrupts::COUNTS[rust_os::lapic::TIMER_VECTOR as usize].load(Relaxed) + rust_os::interrupts::COUNTS[0x20].load(Relaxed)
}
