//! Freestanding C in the kernel: the Rust half of the C kernel API.
//!
//! C sources live in `csrc/` (headers in `csrc/include/kellos/`), are compiled by
//! `build.rs` with kernel flags (`-mcmodel=kernel -mno-red-zone -mgeneral-regs-only
//! -fno-pic`, stack protector against a global canary) and linked in whole as
//! `libkc.a`, together with any prebuilt objects named in `KELLOS_KC_OBJECTS` (the way
//! NVIDIA's `nv-kernel.o` will come in). Everything C calls that isn't in `csrc/lib`
//! is an `extern "C"` function here, named `rk_*` (the headers wrap them in the Linux
//! names) or with the Linux name where the C side needs no wrapper.
//!
//! Layout: every struct shared with C is `#[repr(C)]` here and listed in
//! `rk_c_layout` (csrc/lib/runtime.c); `init` compares the two and panics on any
//! difference, so a header edit that breaks the ABI fails at boot, not by corruption.
//!
//! Context: C code obeys the same rules as Rust code (src/sync/mod.rs). The wrappers
//! call `might_sleep` where Rust would, so a C driver sleeping under a spinlock
//! panics with a location instead of deadlocking.
use crate::serial_print;
use core::ffi::{c_char, c_int, c_long, c_void, CStr};
use core::sync::atomic::{AtomicBool, Ordering};

pub mod chrdev;
pub mod firmware;
#[cfg(kellos_amdgpu)]
pub mod linux;
pub mod mem;
pub mod pci;
pub mod mm;
pub mod sync;

/// The canary `-fstack-protector-strong -mstack-protector-guard=global` checks.
#[no_mangle]
pub static mut __stack_chk_guard: u64 = 0x595e_9fbd_94fd_a766;

/// A C function's canary was overwritten: its stack frame is corrupt.
#[no_mangle]
pub extern "C" fn __stack_chk_fail() -> ! {
    panic!("C stack smashing detected: a stack canary was overwritten (buffer overflow in a C function)")
}

/// What C's `module_init` & co. put in the `kc_initcalls` section.
#[repr(C)]
struct Initcall { f: extern "C" fn() -> c_int, name: *const c_char, level: c_long }

extern "C" {
    static __start_kc_initcalls: Initcall;
    static __stop_kc_initcalls: Initcall;
    static rk_c_layout: [u32; 41];
}

/// Sizes and offsets the C headers must agree with (same order as `rk_c_layout`).
fn rust_layout() -> [u32; 41] {
    use core::mem::{offset_of, size_of};
    use chrdev::{CFile, CFileOps, CVma, PollTable};
    use pci::{CDevice, CPciDev, CPciDeviceId, CPciDriver};
    use sync::{CDelayedWork, CTimer, CWork, RkWait};
    let s = |n: usize| n as u32;
    [
        s(size_of::<usize>()), s(size_of::<*mut c_void>()),
        s(size_of::<RkWait>()), s(offset_of!(RkWait, deadline_ns)), s(offset_of!(RkWait, interruptible)),
        s(size_of::<CTimer>()), s(offset_of!(CTimer, function)),
        s(size_of::<CWork>()), s(offset_of!(CWork, func)),
        s(size_of::<CDelayedWork>()), s(offset_of!(CDelayedWork, rk)),
        s(size_of::<Initcall>()),
        s(size_of::<CDevice>()), s(offset_of!(CDevice, name)), s(offset_of!(CDevice, rk)),
        s(size_of::<CPciDev>()), s(offset_of!(CPciDev, vendor)), s(offset_of!(CPciDev, class)),
        s(offset_of!(CPciDev, devfn)), s(offset_of!(CPciDev, irq)), s(offset_of!(CPciDev, resource)),
        s(offset_of!(CPciDev, driver)), s(offset_of!(CPciDev, rk)),
        s(size_of::<CPciDeviceId>()), s(size_of::<CPciDriver>()), s(offset_of!(CPciDriver, rk)),
        s(size_of::<CFile>()), s(offset_of!(CFile, rk)),
        s(offset_of!(CFile, f_op)),
        // CVma: the C struct, then fields of ours from `key` on.
        s(offset_of!(CVma, key)), s(offset_of!(CVma, vm_page_prot)), s(offset_of!(CVma, rk)), s(offset_of!(CVma, vm_mm)),
        s(size_of::<mm::CVmOps>()), s(offset_of!(mm::CVmOps, page_mkwrite)),
        s(size_of::<mm::CVmFault>()), s(offset_of!(mm::CVmFault, pfn)),
        s(size_of::<CFileOps>()), s(offset_of!(CFileOps, poll)),
        s(size_of::<PollTable>()),
        0xC0FFEE,
    ]
}

static STARTED: AtomicBool = AtomicBool::new(false);

/// Check the C ABI, seed the stack canary and run the C init calls. Needs the
/// scheduler (`process::init`), PCI and the VFS. Runs once; later calls do nothing.
pub fn init() {
    if STARTED.swap(true, Ordering::SeqCst) { return; }
    check_layout();
    // No C function is on the stack yet, so changing the canary is safe.
    let seed = crate::syscall::rand_u64() & !0xFF; // low byte 0 stops string overreads leaking it
    unsafe { core::ptr::write_volatile(&raw mut __stack_chk_guard, seed) };
    let mut calls: alloc::vec::Vec<&Initcall> = initcalls().collect();
    calls.sort_by_key(|c| c.level); // stable: link order within a level
    for c in calls {
        let name = unsafe { CStr::from_ptr(c.name) }.to_str().unwrap_or("?");
        let r = (c.f)();
        if r < 0 { crate::serial_println!("[kc] initcall {} failed: errno {}", name, -r); }
    }
}

fn initcalls() -> impl Iterator<Item = &'static Initcall> {
    let start = &raw const __start_kc_initcalls;
    let stop = &raw const __stop_kc_initcalls;
    let n = (stop as usize - start as usize) / core::mem::size_of::<Initcall>();
    (0..n).map(move |i| unsafe { &*start.add(i) })
}

/// Names of the C init calls (for tests and /proc/kc).
pub fn initcall_names() -> alloc::vec::Vec<&'static str> {
    initcalls().map(|c| unsafe { CStr::from_ptr(c.name) }.to_str().unwrap_or("?")).collect()
}

pub fn check_layout() {
    let c = unsafe { core::ptr::read_volatile(&raw const rk_c_layout) };
    let r = rust_layout();
    for (i, (a, b)) in c.iter().zip(r.iter()).enumerate() {
        assert!(a == b, "C/Rust layout mismatch at rk_c_layout[{}]: C says {}, Rust {} (csrc/lib/runtime.c vs src/kc)", i, a, b);
    }
}

/// A C string argument (NULL -> "").
pub(crate) unsafe fn cstr<'a>(p: *const c_char) -> &'a str {
    if p.is_null() { return ""; }
    unsafe { CStr::from_ptr(p) }.to_str().unwrap_or("<non-UTF-8>")
}

// ---------------- logging, panics ----------------

const LEVELS: [&str; 8] = ["EMERG", "ALERT", "CRIT", "ERR", "WARN", "NOTICE", "INFO", "DEBUG"];

#[no_mangle]
extern "C" fn rk_printk(level: c_int, msg: *const u8, len: usize) {
    let bytes = unsafe { core::slice::from_raw_parts(msg, len) };
    let s = core::str::from_utf8(bytes).unwrap_or("<non-UTF-8 printk>");
    if level <= 3 {
        serial_print!("{}: {}", LEVELS[level.clamp(0, 7) as usize], s);
    } else {
        serial_print!("{}", s);
    }
    if !s.ends_with('\n') { serial_print!("\n"); }
}

#[no_mangle]
extern "C" fn rk_panic(msg: *const u8, len: usize) -> ! {
    let bytes = unsafe { core::slice::from_raw_parts(msg, len) };
    panic!("C: {}", core::str::from_utf8(bytes).unwrap_or("<non-UTF-8 panic message>").trim_end())
}

#[no_mangle]
extern "C" fn rk_bug(file: *const c_char, line: c_int, func: *const c_char) -> ! {
    panic!("BUG in C at {}:{} ({})", unsafe { cstr(file) }, line, unsafe { cstr(func) })
}

pub static WARNINGS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[no_mangle]
extern "C" fn rk_warn(file: *const c_char, line: c_int, func: *const c_char) {
    WARNINGS.fetch_add(1, Ordering::Relaxed);
    crate::serial_println!("WARNING: C at {}:{} ({})", unsafe { cstr(file) }, line, unsafe { cstr(func) });
}

/// Print the frame-pointer chain of the caller as return addresses (for addr2line). C is
/// built with frame pointers; Rust frames without one end the walk early.
#[no_mangle]
extern "C" fn dump_stack() {
    let mut rbp: u64;
    unsafe { core::arch::asm!("mov {}, rbp", out(reg) rbp) };
    crate::serial_println!("Call trace (cpu {}):", crate::sync::percpu::cpu_id());
    for _ in 0..32 {
        // Kernel stacks and the boot stack all live in the upper half.
        if rbp < 0xFFFF_8000_0000_0000 || rbp & 7 != 0 { break; }
        let (next, ret) = unsafe { (*(rbp as *const u64), *((rbp + 8) as *const u64)) };
        if ret == 0 { break; }
        crate::serial_println!("  {:#x}", ret);
        if next <= rbp { break; }
        rbp = next;
    }
}

#[no_mangle]
extern "C" fn rk_get_random_bytes(buf: *mut u8, len: usize) {
    let out = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    for chunk in out.chunks_mut(8) {
        let r = crate::syscall::rand_u64().to_le_bytes();
        chunk.copy_from_slice(&r[..chunk.len()]);
    }
}

/// The current process's name, NUL-terminated and truncated to `len` bytes.
#[no_mangle]
extern "C" fn rk_current_comm(buf: *mut u8, len: usize) {
    if len == 0 { return; }
    let out = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    let n = crate::process::with_current(|p| {
        let n = p.name.len().min(len - 1);
        out[..n].copy_from_slice(&p.name.as_bytes()[..n]);
        n
    });
    out[n] = 0;
}

/// Whether the machine booted through UEFI (as Linux's efi_enabled(EFI_BOOT)).
#[no_mangle]
extern "C" fn rk_efi_booted() -> bool { crate::boot::booted_uefi() }

#[repr(C)]
struct CScreenInfo { phys: u64, width: u32, height: u32, depth: u32, pitch: u32, size: u64 }

/// The boot framebuffer, for drivers that must leave it alone (NVIDIA's console
/// reservation). False if there is none or its physical address is unknown.
#[no_mangle]
unsafe extern "C" fn rk_screen_info(out: *mut CScreenInfo) -> bool {
    let Some(i) = crate::fbcon::info() else { return false };
    *out = CScreenInfo {
        phys: i.phys, width: i.width as u32, height: i.height as u32,
        depth: (i.bytes_per_pixel * 8) as u32, pitch: i.pitch as u32,
        size: (i.pitch * i.height) as u64,
    };
    true
}

/// Physical address of the ACPI RSDP the firmware handed over, or 0.
#[no_mangle]
extern "C" fn rk_acpi_rsdp() -> u64 { crate::boot::handover().and_then(|h| h.rsdp).unwrap_or(0) }

// ---------------- context ----------------

#[no_mangle]
extern "C" fn rk_cpu_relax() { crate::sync::cpu_relax(); }

#[no_mangle]
extern "C" fn rk_local_irq_save() -> u64 {
    let on = x86_64::instructions::interrupts::are_enabled();
    x86_64::instructions::interrupts::disable();
    on as u64
}

#[no_mangle]
extern "C" fn rk_local_irq_restore(flags: u64) {
    if flags != 0 { x86_64::instructions::interrupts::enable(); }
}

/// Busy-wait `ns`, letting interrupts in meanwhile when nothing forbids it: not in an
/// interrupt, softirq or under a spinlock (`in_atomic`). System calls run with
/// interrupts off, so a driver polling for its own device's interrupt from one (NVIDIA's
/// RM does, testing MSI delivery at init) would otherwise wait in vain when it runs on
/// CPU 0, where device interrupts go. Kernel threads already run with them on; this
/// gives a system call the same state for the length of the wait.
#[no_mangle]
extern "C" fn rk_ndelay_irqs_on(ns: u64) {
    use x86_64::instructions::interrupts;
    if crate::sync::percpu::in_atomic() || interrupts::are_enabled() {
        crate::time::ndelay(ns);
        return;
    }
    interrupts::enable();
    crate::time::ndelay(ns);
    interrupts::disable();
}

#[no_mangle]
extern "C" fn irqs_disabled() -> bool { !x86_64::instructions::interrupts::are_enabled() }

#[no_mangle]
extern "C" fn in_atomic() -> bool { crate::sync::percpu::in_atomic() }

#[no_mangle]
extern "C" fn in_interrupt() -> bool { crate::sync::percpu::in_irq() || crate::sync::percpu::in_softirq() }

#[no_mangle]
extern "C" fn might_sleep() { crate::sync::percpu::might_sleep(); }

#[no_mangle]
extern "C" fn smp_processor_id() -> c_int { crate::sync::percpu::cpu_id() as c_int }

#[no_mangle]
extern "C" fn num_online_cpus() -> c_int { crate::sync::percpu::online_count() as c_int }

// ---------------- time ----------------

#[no_mangle]
extern "C" fn rk_ktime_get_ns() -> u64 { crate::time::monotonic_ns() }

#[no_mangle]
extern "C" fn rk_ktime_get_real_ns() -> u64 { crate::time::realtime_ns() }

#[no_mangle]
extern "C" fn rk_jiffies() -> u64 { crate::interrupts::TICKS.load(Ordering::Relaxed) }

#[no_mangle]
extern "C" fn rk_ndelay(ns: u64) { crate::time::ndelay(ns); }

#[no_mangle]
extern "C" fn rk_msleep(ms: u32) { crate::timer::msleep(ms as u64); }

#[no_mangle]
extern "C" fn rk_usleep_range(min_us: u64, max_us: u64) { crate::timer::usleep_range(min_us, max_us); }
