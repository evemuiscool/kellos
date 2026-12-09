//! Kernel threads: they sleep on every primitive, ignore signals, show up in /proc,
//! and stop cleanly with their stacks freed.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering::*};
use rust_os::kthread::{self, kthread_should_stop};
use rust_os::process::{self, KSTACK_BYTES};
use rust_os::sync::{Completion, Mutex, Semaphore, WaitQueue};
use rust_os::timer::msleep;
use rust_os::{entry_point, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    rust_os::vfs::rootfs::init(rust_os::programs::PROGRAMS);
    process::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[test_case]
fn kthread_sleeps_on_every_primitive() {
    static WQ: WaitQueue = WaitQueue::new();
    static FLAG: AtomicU64 = AtomicU64::new(0);
    let m = Arc::new(Mutex::new(0u64));
    let sem = Arc::new(Semaphore::new(0));
    let started = Arc::new(Completion::new());
    let (m2, sem2, st2) = (m.clone(), sem.clone(), started.clone());
    let t = kthread::spawn("ktest-prims", move || {
        st2.complete();
        WQ.wait_event(|| FLAG.load(SeqCst) == 1);           // wait queue
        sem2.down();                                         // semaphore
        { let mut g = m2.lock(); *g += 1; msleep(20); }      // mutex held across a sleep
        let t0 = rust_os::time::monotonic_ns();
        msleep(30);                                          // timer
        assert!(rust_os::time::monotonic_ns() - t0 >= 30_000_000);
        while !kthread_should_stop() {
            WQ.wait_event(|| kthread_should_stop());
        }
        42
    });
    started.wait();
    FLAG.store(1, SeqCst);
    WQ.wake_all();
    msleep(5);
    sem.up();
    msleep(5);
    // The thread holds the mutex across its msleep: we sleep until it lets go.
    let v = *m.lock();
    assert_eq!(v, 1);
    msleep(50);
    assert!(!t.has_exited());
    assert_eq!(t.stop(), 42);
    assert!(t.has_exited());
    assert!(process::proc_info(t.pid).is_none(), "stopped thread still listed");
}

#[test_case]
fn kthreads_are_listed_and_ignore_signals() {
    let t = kthread::spawn("ktest-ps", || {
        while !kthread_should_stop() { WaitQueue::new().wait_event_timeout(|| kthread_should_stop(), 10_000_000); }
        7
    });
    msleep(5);
    let info = process::proc_info(t.pid).expect("kthread not in the process table");
    assert!(info.kernel_thread);
    assert!(info.cmdline.is_empty(), "kernel threads have an empty cmdline (ps shows [name])");
    assert_eq!(info.name, "ktest-ps");
    let r = rust_os::vfs::mount::root_path();
    let f = rust_os::vfs::namei::open(&r, &r, &alloc::format!("/proc/{}/stat", t.pid), 0, 0).expect("no /proc/<pid>/stat");
    let mut buf = [0u8; 512];
    let n = f.read(&mut buf).unwrap();
    let stat = alloc::string::String::from_utf8_lossy(&buf[..n]).into_owned();
    assert!(stat.contains("(ktest-ps)"), "{}", stat);
    let flags: u64 = stat.split(' ').nth(8).unwrap().parse().unwrap();
    assert!(flags & 0x0020_0000 != 0, "PF_KTHREAD missing: {}", stat);
    // User signals don't touch it, SIGKILL included.
    for sig in [process::SIGTERM, process::SIGINT, process::SIGKILL] { process::kill(t.pid, sig); }
    msleep(30);
    assert!(process::proc_info(t.pid).is_some(), "a signal killed a kernel thread");
    assert!(process::ps().iter().any(|p| p.0 == t.pid));
    assert_eq!(t.stop(), 7);
}

/// Start and stop 100 threads (some sleep first, some exit right away).
fn cycle(ran: &Arc<AtomicU64>) {
    for round in 0..5 {
        let ts: Vec<_> = (0..20).map(|i| {
            let r = ran.clone();
            kthread::spawn("ktest-leak", move || {
                r.fetch_add(1, SeqCst);
                if i % 2 == 0 { msleep(1 + i as u64 % 3); }
                while !kthread_should_stop() { WaitQueue::new().wait_event_timeout(|| kthread_should_stop(), 5_000_000); }
                round * 100 + i
            })
        }).collect();
        msleep(10);
        for (i, t) in ts.iter().enumerate() { assert_eq!(t.stop(), round * 100 + i as i32); }
    }
}

#[test_case]
fn stop_frees_stacks_no_leaks() {
    let stacks0 = KSTACK_BYTES.load(SeqCst);
    let procs0 = process::procs_info().len();
    let ran = Arc::new(AtomicU64::new(0));
    // The first 100 grow tables to their working size (timer heap, process map, run
    // queue); a second 100 must then not cost any more memory.
    cycle(&ran);
    msleep(20); // let leftover sleep timers expire
    let mut free = Vec::new();
    for _ in 0..3 { cycle(&ran); msleep(20); free.push(rust_os::allocator::heap_free_bytes()); }
    serial_println!("[kthread] heap free after cycles: {:?}", free);
    let (heap1, heap2) = (free[1], free[2]);
    assert_eq!(ran.load(SeqCst), 400);
    assert_eq!(KSTACK_BYTES.load(SeqCst), stacks0, "kernel stacks leaked");
    assert_eq!(process::procs_info().len(), procs0, "tasks left behind");
    serial_println!("[kthread] 2 x 100 threads: kstack bytes {} -> {}, heap free after 1st {} / 2nd {}", stacks0, KSTACK_BYTES.load(SeqCst), heap1, heap2);
    assert!(heap2 + 1024 >= heap1, "the second 100 threads leaked {} heap bytes", heap1 - heap2);
}

#[test_case]
fn thread_that_returns_on_its_own() {
    // A thread may finish before anyone stops it; stop() then just collects it.
    let t = kthread::spawn("ktest-quick", || 3);
    msleep(10);
    assert!(t.has_exited());
    assert_eq!(t.stop(), 3);
}
