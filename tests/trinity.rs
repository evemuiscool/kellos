//! Regression tests for kernel bugs found by Trinity (~/rust-os-fuzz/trinity.sh, rows
//! with target `trinity` in fuzz/bugs/BUGS.md) and syzkaller. Each is a minimised C reproducer in
//! user/c/repro_*.c that prints "<name>: ok" when the kernel behaves.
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
use kellos::{vfs, programs, tty};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    kellos::net::init().expect("no network"); // loopback for repro_timeouts
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

/// Run /usr/bin/<argv[0]> in the foreground; returns (wait status, output).
fn run(argv: &[&str]) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let path = alloc::format!("/usr/bin/{}", argv[0]);
    let pid = process::spawn_foreground(&path, argv).expect("spawn failed");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into())
}

fn expect_ok(argv: &[&str]) {
    let (st, out) = run(argv);
    let want = alloc::format!("{}: ok", argv[0]);
    assert!(out.contains(&want), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

/// mlock / mlockall of a shared anonymous region bigger than RAM: killable (populate
/// yields and stops on SIGKILL; reclaim doesn't rescan the whole LRU with interrupts off
/// on every fault once nothing is reclaimable), and the exit that frees it all with no
/// memory left doesn't need a heap allocation (pt::zap, AddressSpace::drop).
#[test_case]
fn mlock_populate_is_killable() { expect_ok(&["repro_mlock"]); }

#[test_case]
fn mlockall_populate_is_killable() { expect_ok(&["repro_mlock", "all"]); }

/// Huge or malformed user times and lengths: clock_nanosleep/nanosleep, setitimer/alarm,
/// ppoll/pselect6/select/poll, SO_RCVTIMEO waits, sendmsg control-message and iovec
/// lengths used to overflow and panic; now EINVAL or saturated like Linux.
#[test_case]
fn huge_times_and_lengths_do_not_overflow() { expect_ok(&["repro_timeouts"]); }

/// Periodic timerfd / ITIMER_REAL with a tiny interval: re-arming from the timer softirq
/// refired forever, so the CPU never returned to user mode and SIGKILL had no effect.
#[test_case]
fn tiny_periodic_timers_do_not_starve_the_cpu() { expect_ok(&["repro_timerstorm"]); }

/// sendfile /dev/zero -> /dev/null with a huge count, and big reads: the copy loops ran
/// until the count was done (forever for 2^62) without yielding or checking SIGKILL.
#[test_case]
fn huge_copies_are_killable() { expect_ok(&["repro_sendfile"]); }


/// writev/pwritev added up the user's iovec lengths unchecked and panicked on overflow
/// (syzkaller); readv/preadv share the checks.
#[test_case]
fn huge_iovec_lengths_do_not_overflow() { expect_ok(&["repro_writev"]); }

/// A string pointer into the very last page of the address space overflowed the "end of
/// this page" sum in read_cstr and panicked (syzkaller, mount(2)); now EFAULT.
#[test_case]
fn string_pointers_at_the_top_of_memory_fault() { expect_ok(&["repro_badstr"]); }

/// rename onto a directory that contains the source locked that directory twice
/// (syzkaller); and rename took two directory locks in the opposite order of rmdir.
#[test_case]
fn rename_locks_parents_first_and_once() { expect_ok(&["repro_rename"]); }

/// connect() of a stream AF_UNIX socket to its own name locked it twice (syzkaller); now
/// ECONNREFUSED like Linux.
#[test_case]
fn unix_connect_to_itself_is_refused() { expect_ok(&["repro_unixself"]); }

/// sendfile with a user offset near 2^64 overflowed adding the bytes copied (syzkaller);
/// now EINVAL for a negative offset and the count cut at 2^63 - 1.
#[test_case]
fn sendfile_offsets_do_not_overflow() { expect_ok(&["repro_sendfile_off"]); }

/// A user stack segment fault (clone with a non-canonical stack) had no IDT gate and
/// double faulted (syzkaller); now SIGBUS. #NP and #TS have handlers too.
#[test_case]
fn non_canonical_user_stack_is_sigbus() { expect_ok(&["repro_badstack"]); }

/// An empty write to a full pipe (writev with an empty iovec) waited for 0 bytes of room
/// and spun forever with interrupts off (syzkaller, "no output from test machine").
#[test_case]
fn empty_writes_to_a_full_pipe_return() { expect_ok(&["repro_pipefull"]); }

#[test_case]
fn packet_pipes() { expect_ok(&["pipepacket"]); }

/// With 127.0.0.1 set as lo's broadcast address (SIOCSIFBRDADDR), TCP to it was dropped
/// as broadcast (syzkaller, "no output from test machine"): a local address wins.
#[test_case]
fn local_address_is_never_broadcast() { expect_ok(&["repro_lobcast"]); }

/// lseek on a /proc file or a block device added the offset to the size or position
/// unchecked and panicked on overflow (syzkaller); now EINVAL like Linux.
#[test_case]
fn huge_seek_offsets_do_not_overflow() { expect_ok(&["repro_lseek"]); }

/// recv(MSG_WAITALL) on a stream AF_UNIX socket stopped in front of a message with file
/// descriptors and spun forever with interrupts off (syzkaller, "failed to recv rpc");
/// now it reads on into that message and stops after it, like Linux.
#[test_case]
fn unix_waitall_stops_at_message_boundaries() { expect_ok(&["repro_waitall"]); }

/// A blocking send to a datagram AF_UNIX socket with a full queue that then stopped
/// receiving (shutdown(SHUT_RD)) spun forever with interrupts off (syzkaller, "no output
/// from test machine"); now EPIPE like Linux.
#[test_case]
fn unix_datagrams_to_a_shut_socket_fail() { expect_ok(&["repro_dgramshut"]); }

/// PR_SET_PDEATHSIG was accepted and ignored, so a stopped test process outlived its
/// sandbox and kept its TAP device (syzkaller, "tun: ioctl(TUNSETIFF) failed").
#[test_case]
fn parent_death_signals_are_sent() { expect_ok(&["repro_pdeath"]); }

/// Two threads in execve at once waited for each other to exit, for ever and unkillably
/// (syzkaller, "tun: ioctl(TUNSETIFF) failed": the leftovers kept the TAP device); now the
/// first one wins, like Linux.
#[test_case]
fn threads_racing_to_execve_do_not_deadlock() { expect_ok(&["repro_execrace"]); }
