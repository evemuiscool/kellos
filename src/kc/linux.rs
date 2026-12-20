//! What the amdgpu port (csrc/amdgpu, Linux's own DRM code on a glue) needs from Rust
//! beyond the C kernel API: the address space of Linux's `struct page` array, a slot per
//! task for its Linux `task_struct`, WARN/BUG traps, and a few counters.
use crate::memory::{self, pte, RegionTables};
use crate::process;
use crate::sync::percpu;
use core::ffi::{c_int, c_ulong, c_void};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

extern "C" {
    /// csrc/amdgpu/linux/lk_print.c: 1 if `ip` is a WARN's ud2 (reported; go on after it).
    fn kellos_linux_report_bug(ip: c_ulong) -> c_int;
}

/// WARNs Linux code raised since boot (tests).
pub static WARNINGS: AtomicUsize = AtomicUsize::new(0);

/// From the #UD handler, in kernel mode: where to resume, if it was a Linux WARN.
pub fn warn_trap(ip: u64) -> Option<u64> {
    if unsafe { kellos_linux_report_bug(ip) } != 1 { return None; }
    WARNINGS.fetch_add(1, Ordering::Relaxed);
    Some(ip + 2) // past the ud2
}

static TEST_DRIVERS: AtomicBool = AtomicBool::new(false);
/// Let the Linux drivers built in for tests (bochs) bind. Before `kc::init`.
pub fn allow_test_drivers() { TEST_DRIVERS.store(true, Ordering::Relaxed); }
#[no_mangle]
extern "C" fn rk_linux_test_drivers() -> bool { TEST_DRIVERS.load(Ordering::Relaxed) }

// ---------------- memory ----------------

#[no_mangle]
extern "C" fn rk_phys_offset() -> u64 { memory::phys_offset() }
#[no_mangle]
extern "C" fn rk_total_ram_pages() -> u64 { crate::frame::stats().total_frames }
#[no_mangle]
extern "C" fn rk_free_ram_pages() -> u64 { crate::frame::free_frames() }
#[no_mangle]
extern "C" fn rk_linux_vmemmap_base() -> u64 { memory::slot_base(memory::LINUX_VMEMMAP_SLOT) }

/// Back `[va, va + len)` of the vmemmap with zeroed frames. The caller (lk_mem.c) holds
/// its lock, so nobody else writes these tables, and asks once per page.
#[no_mangle]
extern "C" fn rk_linux_vmemmap_populate(va: u64, len: u64) -> c_int {
    let t = RegionTables::for_slot(memory::LINUX_VMEMMAP_SLOT);
    for a in (va..va + len).step_by(4096) {
        let Some(f) = crate::frame::alloc_frame() else { return -12 };
        unsafe { core::ptr::write_bytes((memory::phys_offset() + f.as_u64()) as *mut u8, 0, 4096) };
        if let Err(e) = t.map_4k(a, f.as_u64(), pte::PRESENT | pte::WRITABLE | pte::NX) {
            crate::serial_println!("[linux] vmemmap {:#x}: {}", a, e);
            crate::frame::free_frame(f);
            return -22;
        }
    }
    0
}

// ---------------- the console ----------------

#[no_mangle]
extern "C" fn rk_fbcon_detach(base: u64, len: u64) -> bool { crate::fbcon::detach(base, len) }
#[no_mangle]
extern "C" fn rk_fbcon_restore() { crate::fbcon::restore() }
#[no_mangle]
extern "C" fn rk_fbcon_present() -> bool { crate::fbcon::present() }
#[no_mangle]
extern "C" fn rk_fbcon_attach(phys: u64, width: u32, height: u32, pitch: u32) -> c_int {
    match crate::fbcon::attach(phys, width as usize, height as usize, pitch as usize) {
        Ok(()) => 0,
        Err(e) => { crate::serial_println!("[fbcon] cannot move to {:#x}: {}", phys, e); -12 }
    }
}

/// # Safety
/// `sig` points to 4 readable bytes.
#[no_mangle]
unsafe extern "C" fn rk_acpi_table(sig: *const u8) -> *const u8 {
    crate::acpi::table(unsafe { &*(sig as *const [u8; 4]) }).map_or(core::ptr::null(), |t| t.as_ptr())
}

// ---------------- tasks ----------------

static TASK_DTOR: AtomicUsize = AtomicUsize::new(0);

#[no_mangle]
extern "C" fn rk_linux_set_task_dtor(f: extern "C" fn(*mut c_void)) { TASK_DTOR.store(f as usize, Ordering::Release); }

/// The current task's slot for its Linux task_struct. A lone pointer in its C view
/// (`CTaskStruct`), which lives as long as the task: Linux's `current` calls this often,
/// so the view is only made, not refreshed.
#[no_mangle]
extern "C" fn rk_linux_task_slot() -> *mut *mut c_void {
    let mut t = if process::sched_running() { process::with_current(|p| p.ctask) } else { 0 };
    if t == 0 { t = super::mm::rk_current() as usize; }
    unsafe { &raw mut (*(t as *mut super::mm::CTaskStruct)).linux }
}

/// The task is gone: let the Linux side free what it kept in the slot.
pub fn release_slot(p: *mut c_void) {
    let f = TASK_DTOR.load(Ordering::Acquire);
    if p.is_null() || f == 0 { return; }
    let f: extern "C" fn(*mut c_void) = unsafe { core::mem::transmute(f) };
    f(p)
}

#[no_mangle]
extern "C" fn rk_current_tgid() -> c_int {
    if !process::sched_running() { return 0; }
    process::with_current(|p| p.tgid as c_int)
}
#[no_mangle]
extern "C" fn rk_current_is_kthread() -> bool { !process::sched_running() || process::with_current(|p| !p.is_user()) }

#[no_mangle]
extern "C" fn rk_local_bh_disable() { percpu::local_bh_disable(); }
#[no_mangle]
extern "C" fn rk_local_bh_enable() { percpu::local_bh_enable(); }

/// The user's (or whoever's) x87/SSE state, around kernel code that uses the FPU:
/// `area` is 512 bytes, 16-byte aligned.
#[no_mangle]
unsafe extern "C" fn rk_fpu_save(area: *mut c_void) { unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) area, options(nostack)) } }
#[no_mangle]
unsafe extern "C" fn rk_fpu_restore(area: *const c_void) { unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) area, options(nostack)) } }
