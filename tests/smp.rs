//! SMP: the other CPUs start, run kernel threads and user processes in parallel, share
//! locks correctly, answer TLB shootdowns, wake each other with IPIs, and see each
//! other's kills. The runner boots this with 4 CPUs (RUSTOS_SMP); on one CPU the tests
//! that need several skip.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use rust_os::kthread;
use rust_os::process;
use rust_os::sync::percpu::{self, cpu_id, online_count};
use rust_os::sync::{Mutex, SpinLock, SpinLockNoIrq};
use rust_os::time::monotonic_ns;
use rust_os::timer::msleep;
use rust_os::{entry_point, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    rust_os::vfs::rootfs::init_with_applets(rust_os::programs::PROGRAMS, rust_os::programs::BUSYBOX_APPLETS);
    process::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn multi() -> bool {
    let ok = online_count() > 1;
    if !ok { serial_println!("(skipped: one CPU)"); }
    ok
}

/// Run `f` on every online CPU at once (a pinned kernel thread each) and wait for all.
fn on_each_cpu(name: &str, f: impl Fn(usize) + Send + Sync + 'static) {
    let f = Arc::new(f);
    let threads: Vec<_> = percpu::online_cpus().map(|c| {
        let f = f.clone();
        kthread::spawn_on(c, name, move || { f(c); 0 })
    }).collect();
    for t in threads { t.stop(); }
}

#[test_case]
fn a_all_cpus_came_up() {
    let n = online_count();
    serial_println!("{} CPUs online", n);
    let madt = rust_os::acpi::get().and_then(|a| a.madt.as_ref()).map(|m| m.lapics.iter().filter(|l| l.enabled).count()).unwrap_or(1);
    assert_eq!(n, madt, "MADT lists {} CPUs, {} came up", madt, n);
    // Distinct APIC IDs, each CPU knows its own.
    let ids: Vec<u32> = percpu::online_cpus().map(|c| percpu::cpu(c).apic_id.load(Relaxed)).collect();
    for (i, a) in ids.iter().enumerate() { assert!(!ids[..i].contains(a), "duplicate APIC ID {}", a); }
    let seen = Arc::new(SpinLock::new(Vec::new()));
    let s2 = seen.clone();
    on_each_cpu("smp-whoami", move |c| {
        assert_eq!(cpu_id(), c, "pinned to {} but running on {}", c, cpu_id());
        assert_eq!(rust_os::lapic::id(), percpu::cpu(c).apic_id.load(Relaxed));
        assert!(rust_os::smp::same_control_registers(), "cpu {} control registers", c);
        assert_eq!(rust_os::pat::read_pat(), rust_os::pat::PAT_VALUE, "cpu {} PAT", c);
        s2.lock().push(c);
    });
    let mut v = seen.lock().clone();
    v.sort();
    assert_eq!(v, percpu::online_cpus().collect::<Vec<_>>());
}

#[test_case]
fn b_kernel_threads_run_in_parallel() {
    if !multi() { return; }
    // Kernel code is not preemptible: these spinning threads can only all get past the
    // barrier if they really run at the same time on different CPUs.
    static ARRIVED: AtomicUsize = AtomicUsize::new(0);
    static OK: AtomicUsize = AtomicUsize::new(0);
    let n = online_count();
    on_each_cpu("smp-barrier", move |_| {
        ARRIVED.fetch_add(1, SeqCst);
        let end = monotonic_ns() + 5_000_000_000;
        while ARRIVED.load(SeqCst) < n && monotonic_ns() < end { rust_os::sync::cpu_relax(); }
        if ARRIVED.load(SeqCst) >= n { OK.fetch_add(1, SeqCst); }
    });
    assert_eq!(OK.load(SeqCst), n, "not every CPU was running at once");
}

#[test_case]
fn c_locks_under_contention() {
    if !multi() { return; }
    const N: u64 = 20_000;
    static SPIN: SpinLock<u64> = SpinLock::new(0);
    static SPIN_NOIRQ: SpinLockNoIrq<(u64, u64)> = SpinLockNoIrq::new((0, 0));
    static MUTEX: Mutex<u64> = Mutex::new(0);
    static ATOMIC: AtomicU64 = AtomicU64::new(0);
    let t0 = monotonic_ns();
    on_each_cpu("smp-locks", |_| {
        for i in 0..N {
            *SPIN.lock() += 1;
            // Two fields updated under one lock never seen torn.
            { let mut g = SPIN_NOIRQ.lock(); assert_eq!(g.0, g.1); g.0 += 1; g.1 += 1; }
            if i % 8 == 0 { *MUTEX.lock() += 1; }
            ATOMIC.fetch_add(1, Relaxed);
        }
    });
    let n = online_count() as u64;
    assert_eq!(*SPIN.lock(), N * n);
    assert_eq!(SPIN_NOIRQ.lock().0, N * n);
    assert_eq!(*MUTEX.lock(), N.div_ceil(8) * n);
    assert_eq!(ATOMIC.load(Relaxed), N * n);
    serial_println!("{} CPUs x {} lock rounds: {} ms", n, N, (monotonic_ns() - t0) / 1_000_000);
}

#[test_case]
fn d_heap_and_frames_from_every_cpu() {
    // The allocators under concurrent use: allocate, fill, check, free, from all CPUs.
    let free0 = rust_os::frame::stats().free_frames;
    on_each_cpu("smp-alloc", |c| {
        for round in 0..200u64 {
            let mut v: Vec<Vec<u64>> = Vec::new();
            for k in 0..16u64 { v.push(alloc::vec![c as u64 ^ round ^ k; 1 + (k as usize * 37) % 700]); }
            for (k, x) in v.iter().enumerate() { assert!(x.iter().all(|&y| y == c as u64 ^ round ^ k as u64)); }
            let f: Vec<_> = (0..8).filter_map(|_| rust_os::frame::alloc_frame()).collect();
            for p in &f { unsafe { *((rust_os::memory::phys_offset() + p.as_u64()) as *mut u64) = c as u64; } }
            for p in &f { assert_eq!(unsafe { *((rust_os::memory::phys_offset() + p.as_u64()) as *const u64) }, c as u64); }
            for p in f { rust_os::frame::free_frame(p); }
        }
    });
    assert_eq!(rust_os::frame::stats().free_frames, free0, "frames leaked");
}

#[test_case]
fn e_tlb_shootdowns_reach_every_cpu() {
    if !multi() { return; }
    // Every CPU touches a vmalloc'd buffer (caching its translation), then it is freed
    // here: each other CPU must have flushed before vfree returns.
    static STOP: AtomicBool = AtomicBool::new(false);
    static ADDR: AtomicU64 = AtomicU64::new(0);
    static READS: AtomicU64 = AtomicU64::new(0);
    let (sent0, handled0) = (rust_os::tlb::SENT.load(SeqCst), rust_os::tlb::HANDLED.load(SeqCst));
    let n = online_count();
    for _ in 0..20 {
        // Where we are now (we may have moved while sleeping in `stop`): a reader pinned
        // to our own CPU could never run while we spin.
        let me = cpu_id();
        let p = rust_os::vmm::vmalloc(4 * 4096).expect("vmalloc");
        unsafe { core::ptr::write_bytes(p, 0x5A, 4 * 4096) };
        ADDR.store(p as u64, SeqCst);
        READS.store(0, SeqCst);
        STOP.store(false, SeqCst);
        let readers: Vec<_> = percpu::online_cpus().filter(|&c| c != me).map(|c| kthread::spawn_on(c, "smp-tlb", || {
            // Read until told to stop (interrupts on: we take the shootdown IPI).
            let a = ADDR.load(SeqCst);
            let mut x = 0u64;
            unsafe { x += *(a as *const u8) as u64; }
            READS.fetch_add(1, SeqCst);
            while !STOP.load(SeqCst) { rust_os::sync::cpu_relax(); }
            x as i32
        })).collect();
        while READS.load(SeqCst) < (n - 1) as u64 { rust_os::sync::cpu_relax(); }
        rust_os::vmm::vfree(p);
        STOP.store(true, SeqCst);
        for r in readers { assert_eq!(r.stop(), 0x5A); }
    }
    let (sent, handled) = (rust_os::tlb::SENT.load(SeqCst) - sent0, rust_os::tlb::HANDLED.load(SeqCst) - handled0);
    serial_println!("shootdowns sent {}, handled {}", sent, handled);
    assert!(sent >= 20, "vfree sent only {} shootdowns", sent);
    assert!(handled >= 20 * (n as u64 - 1), "only {} remote flushes for {} shootdowns", handled, sent);
}

#[test_case]
fn f_idle_cpu_wakes_for_new_work() {
    if !multi() { return; }
    // Let every other CPU go idle (tick stopped), then queue work pinned to each: without
    // the reschedule IPI it would wait for the CPU's next timer (seconds).
    msleep(200);
    for c in percpu::online_cpus().filter(|&c| c != cpu_id()) {
        static STARTED: AtomicU64 = AtomicU64::new(0);
        let t0 = monotonic_ns();
        STARTED.store(0, SeqCst);
        let t = kthread::spawn_on(c, "smp-wake", || { STARTED.store(monotonic_ns(), SeqCst); 0 });
        while STARTED.load(SeqCst) == 0 && monotonic_ns() - t0 < 2_000_000_000 { rust_os::sync::cpu_relax(); }
        let lat = STARTED.load(SeqCst).saturating_sub(t0);
        t.stop();
        assert!(lat > 0 && lat < 100_000_000, "cpu {} took {} us to start a task", c, lat / 1000);
    }
}

#[test_case]
fn g_timers_armed_on_other_cpus_fire_on_time() {
    if !multi() { return; }
    msleep(100); // CPU 0's clock event far away (tickless idle)
    on_each_cpu("smp-sleep", |c| {
        for ms in [3u64, 17] {
            let t0 = monotonic_ns();
            msleep(ms);
            let dt = (monotonic_ns() - t0) / 1_000_000;
            assert!(dt >= ms && dt < ms + 50, "cpu {}: msleep({}) took {} ms", c, ms, dt);
        }
    });
}

#[test_case]
fn h_user_processes_spread_and_die_on_kill() {
    if !multi() { return; }
    // CPU-bound user processes run on every CPU; a kill from here reaches each one
    // while it is running in user mode elsewhere.
    let n = online_count();
    let pids: Vec<_> = (0..n).map(|_| process::spawn("/usr/bin/spin", &["spin"]).expect("spawn spin")).collect();
    let mut cpus = Vec::new();
    let end = monotonic_ns() + 3_000_000_000;
    while monotonic_ns() < end {
        msleep(20);
        for p in process::procs_info().iter().filter(|p| pids.contains(&p.pid) && p.state == 'R') {
            if !cpus.contains(&p.cpu) { cpus.push(p.cpu); }
        }
        if cpus.len() == n { break; }
    }
    let t0 = monotonic_ns();
    for &p in &pids { assert!(process::kill(p, process::SIGKILL)); }
    for &p in &pids { assert_eq!(process::wait_blocking(p), process::signaled(process::SIGKILL)); }
    let kill_ms = (monotonic_ns() - t0) / 1_000_000;
    cpus.sort();
    serial_println!("spinners ran on CPUs {:?}; all killed in {} ms", cpus, kill_ms);
    assert!(cpus.len() >= 2, "user processes only ever ran on {:?}", cpus);
    assert!(kill_ms < 1000, "SIGKILL took {} ms to land", kill_ms);
}

#[test_case]
fn i_proc_shows_every_cpu() {
    let n = online_count();
    let read = |p: &str| {
        let root = rust_os::vfs::current_root();
        let f = rust_os::vfs::namei::open(&root, &root, p, 0, 0).expect(p);
        let mut v = alloc::vec![0u8; 16384];
        let k = f.pread(&mut v, 0).unwrap();
        v.truncate(k);
        alloc::string::String::from_utf8(v).unwrap()
    };
    let cpuinfo = read("/proc/cpuinfo");
    assert_eq!(cpuinfo.matches("processor\t:").count(), n, "{}", cpuinfo);
    let stat = read("/proc/stat");
    for c in 0..n { assert!(stat.contains(&alloc::format!("cpu{} ", c)), "{}", stat); }
}
