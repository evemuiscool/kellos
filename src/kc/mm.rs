//! Linux's view of tasks, address spaces and VMAs for C (nvidia-uvm): `struct
//! task_struct` (`current`), `struct mm_struct` (an `Mm`), `struct vm_area_struct` (a
//! `Vma`'s persistent C view), `struct page` (the `page::Page` array) and the mm calls
//! Linux drivers make on them: find_vma, vm_insert_page, get_user_pages,
//! unmap_mapping_range, handle_mm_fault...
//!
//! Locking follows Linux: the calls that take an `mm_struct` or a VMA expect the
//! caller to hold its mmap lock (`rk_mmap_lock`, which is `Mm::vm`), and use the VMA
//! state through it. A driver's fault hook runs with that lock held by the fault
//! handler, so it may call them too.
use crate::kthread::{self, Kthread};
use crate::mm::{self, fault, pt, Mm, VmState, Vma, VmOps};
use crate::page;
use crate::process;
use crate::sync::{Completion, Mutex};
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use x86_64::PhysAddr;

use super::chrdev::CFile;

// ---------------- tasks ----------------

const PF_KTHREAD: c_uint = 0x0020_0000;
const TASK_COMM_LEN: usize = 16;

/// C's `struct task_struct` (uvm-os.h), then our own fields. One per task, for the
/// task's lifetime: `current` is used as an identity. Refreshed by `rk_current`.
#[repr(C)]
pub struct CTaskStruct {
    pub mm: *mut CMm,
    pub pid: c_int,
    pub tgid: c_int,
    pub flags: c_uint,
    pub comm: [u8; TASK_COMM_LEN],
    pub stack: *mut c_void,
    pub rk: *mut c_void,
    // Ours. References: the task's `Process::ctask`, and kthread_create's caller until
    // kthread_stop.
    refs: AtomicU32,
    kthread: Option<Kthread>,
    /// kthread_create: the thread waits for wake_up_process (or kthread_stop) first.
    start: Option<Arc<Completion>>,
    /// Its Linux task_struct, if it ran Linux code (kc/linux.rs).
    pub linux: *mut c_void,
}
const _: () = assert!(core::mem::offset_of!(CTaskStruct, rk) == 48);

impl CTaskStruct {
    fn new(refs: u32) -> Box<CTaskStruct> {
        Box::new(CTaskStruct {
            mm: core::ptr::null_mut(), pid: 0, tgid: 0, flags: 0, comm: [0; TASK_COMM_LEN],
            stack: core::ptr::null_mut(), rk: core::ptr::null_mut(),
            refs: AtomicU32::new(refs), kthread: None, start: None, linux: core::ptr::null_mut(),
        })
    }
    fn refresh(&mut self, p: &process::Process) {
        self.mm = p.space.as_ref().map_or(core::ptr::null_mut(), |m| m.cmm());
        self.pid = p.pid as c_int;
        self.tgid = p.tgid as c_int;
        self.flags = if p.is_user() { 0 } else { PF_KTHREAD };
        let n = p.name.len().min(TASK_COMM_LEN - 1);
        self.comm[..n].copy_from_slice(&p.name.as_bytes()[..n]);
        self.comm[n] = 0;
    }
}

/// Drop a reference to a task's C view (`Process` drop, kthread_stop).
pub fn release_ctask(t: usize) {
    let t = t as *mut CTaskStruct;
    if unsafe { &*t }.refs.fetch_sub(1, Ordering::AcqRel) == 1 {
        let b = unsafe { Box::from_raw(t) };
        #[cfg(kellos_amdgpu)]
        super::linux::release_slot(b.linux);
        drop(b);
    }
}

/// What `current` is before the scheduler runs (boot-time initcalls).
static mut BOOT_TASK: CTaskStruct = CTaskStruct {
    mm: core::ptr::null_mut(), pid: 0, tgid: 0, flags: PF_KTHREAD, comm: *b"swapper\0\0\0\0\0\0\0\0\0",
    stack: core::ptr::null_mut(), rk: core::ptr::null_mut(), refs: AtomicU32::new(1), kthread: None, start: None, linux: core::ptr::null_mut(),
};

#[no_mangle]
pub(super) extern "C" fn rk_current() -> *mut CTaskStruct {
    if !process::sched_running() { return &raw mut BOOT_TASK; }
    let have = process::with_current(|p| p.ctask);
    let fresh = if have == 0 { Box::into_raw(CTaskStruct::new(1)) as usize } else { 0 };
    let (t, unused) = process::with_current(|p| {
        let unused = if p.ctask == 0 { p.ctask = fresh; 0 } else { fresh };
        let t = p.ctask as *mut CTaskStruct;
        unsafe { (*t).refresh(p) };
        (t, unused)
    });
    if unused != 0 { drop(unsafe { Box::from_raw(unused as *mut CTaskStruct) }); }
    t
}

#[no_mangle]
extern "C" fn rk_signal_pending() -> bool { process::sched_running() && process::signal_pending() }

#[no_mangle]
extern "C" fn rk_fatal_signal_pending() -> bool {
    process::sched_running()
        && process::with_current(|p| p.sig.zap || p.sig.deliverable() & crate::signal::bit(crate::signal::SIGKILL) != 0)
}

#[no_mangle]
extern "C" fn rk_in_atomic() -> bool { crate::sync::percpu::in_atomic() }

/// A kernel thread running `f(data)`; with `stopped` it waits for wake_up_process
/// first. Returns its C view (the same object `current` is in it), or ERR_PTR.
pub(super) fn kthread_create(f: unsafe extern "C" fn(*mut c_void) -> c_int, data: *mut c_void, name: &str, cpu: c_int, stopped: bool) -> *mut CTaskStruct {
    if cpu >= 0 && !crate::sync::percpu::is_online(cpu as usize) { return (-EINVAL as isize) as *mut CTaskStruct; }
    let mut t = CTaskStruct::new(2);
    if stopped { t.start = Some(Arc::new(Completion::new())); }
    let n = name.len().min(TASK_COMM_LEN - 1);
    t.comm[..n].copy_from_slice(&name.as_bytes()[..n]);
    t.flags = PF_KTHREAD;
    let tp = Box::into_raw(t) as usize;
    let data = data as usize;
    let body = move || {
        process::with_current(|p| { debug_assert!(p.ctask == 0); p.ctask = tp });
        let t = tp as *mut CTaskStruct;
        if let Some(s) = unsafe { (*t).start.clone() } {
            s.wait();
            if kthread::kthread_should_stop() { return -EINTR as i32; }
        }
        unsafe { f(data as *mut c_void) }
    };
    let k = if cpu >= 0 { kthread::spawn_on(cpu as usize, name, body) } else { kthread::spawn(name, body) };
    let t = tp as *mut CTaskStruct;
    unsafe {
        (*t).pid = k.pid as c_int;
        (*t).tgid = k.pid as c_int;
        (*t).kthread = Some(k);
    }
    t
}

#[no_mangle]
unsafe extern "C" fn rk_kthread_create_stopped(f: Option<unsafe extern "C" fn(*mut c_void) -> c_int>, data: *mut c_void, name: *const c_char, cpu: c_int) -> *mut CTaskStruct {
    let Some(f) = f else { return (-EINVAL as isize) as *mut CTaskStruct };
    let name = String::from(unsafe { super::cstr(name) });
    kthread_create(f, data, &name, cpu, true)
}

/// Let a thread made stopped run (and wake a sleeping one).
#[no_mangle]
unsafe extern "C" fn wake_up_process(t: *mut CTaskStruct) {
    let t = unsafe { &*t };
    if let Some(s) = &t.start { if !s.is_done() { s.complete_all(); return; } }
    match &t.kthread {
        Some(k) => k.wake(),
        None => { process::wake_up_process(t.pid as process::Pid); }
    }
}

/// Stop a thread made by kthread_create/kthread_run and wait for it to exit. The
/// task pointer is no longer valid after.
#[no_mangle]
unsafe extern "C" fn kthread_stop(t: *mut CTaskStruct) -> c_int {
    let k = unsafe { (*t).kthread.clone() }.expect("kthread_stop of a task that kthread_create didn't make");
    let start = unsafe { (*t).start.clone() };
    // The flag first: a thread never woken then exits without running its function.
    if let Some(s) = start {
        k.request_stop();
        s.complete_all();
    }
    let r = k.stop();
    release_ctask(t as usize);
    r
}

#[no_mangle]
unsafe extern "C" fn task_pid_nr(t: *mut CTaskStruct) -> c_int { unsafe { (*t).pid } }

/// UVM only asks for a NUMA node's CPUs, which (one node) are all of them: nothing to
/// do. A narrower mask is refused.
#[no_mangle]
unsafe extern "C" fn set_cpus_allowed_ptr(_t: *mut CTaskStruct, mask: *const u64) -> c_int {
    let bits = unsafe { *mask };
    if crate::sync::percpu::online_cpus().all(|c| c < 64 && bits & (1 << c) != 0) { 0 } else { -EINVAL as c_int }
}

// ---------------- CPUs and memory ----------------

static POSSIBLE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[no_mangle]
extern "C" fn rk_cpu_possible_mask() -> *const u64 {
    let mut m = 0u64;
    for c in crate::sync::percpu::online_cpus() { if c < 64 { m |= 1 << c; } }
    POSSIBLE.store(m, Ordering::Relaxed);
    POSSIBLE.as_ptr()
}

#[no_mangle]
extern "C" fn rk_num_possible_cpus() -> c_int { crate::sync::percpu::online_cpus().count() as c_int }

#[no_mangle]
extern "C" fn rk_max_pfn() -> c_ulong { page::max_pfn() }

#[no_mangle]
extern "C" fn rk_pfn_valid(pfn: c_ulong) -> bool { page::pfn_to_page(pfn).is_some() }

/// Is `p` a direct-map address of a frame with a `struct page` (Linux's
/// virt_addr_valid: kmalloc memory, not vmalloc or the kernel image)?
#[no_mangle]
extern "C" fn rk_virt_addr_valid(p: *const c_void) -> bool {
    let (a, off) = (p as u64, crate::memory::phys_offset());
    a >= off && page::pfn_to_page((a - off) / 4096).is_some()
}

/// C's `struct page *` of frame `pa`.
fn cpage(pa: u64) -> *mut page::Page { page::page(PhysAddr::new(pa)) as *const page::Page as *mut page::Page }
fn page_pa(p: *const page::Page) -> PhysAddr { unsafe { &*p }.phys() }

#[no_mangle]
extern "C" fn vmalloc_to_page(addr: *const c_void) -> *mut page::Page {
    if !crate::vmm::is_vmalloc(addr as u64) { return core::ptr::null_mut(); }
    match crate::memory::kernel_virt_to_phys(addr as u64) {
        Some(pa) if page::page_of(PhysAddr::new(pa)).is_some() => cpage(pa & !0xfff),
        _ => core::ptr::null_mut(),
    }
}

const GFP_DMA32: c_uint = 0x4;
const GFP_ZERO: c_uint = 0x100;
const GFP_COMP: c_uint = 0x4000;

/// 2^order frames, each with its own reference (freed one by one by __free_pages or
/// its last put_page). A compound block (__GFP_COMP) is one object to C as on Linux:
/// its first frame's references are the block's (put_page of it frees the block),
/// though mapping a frame of it (vm_insert_page) holds just that frame.
#[no_mangle]
extern "C" fn alloc_pages(gfp: c_uint, order: c_uint) -> *mut page::Page {
    if order as usize > crate::frame::MAX_ORDER { return core::ptr::null_mut(); }
    let zone = if gfp & GFP_DMA32 != 0 { crate::frame::Zone::Dma32 } else { crate::frame::Zone::Any };
    let Some(pa) = crate::frame::alloc_pages(order as usize, zone) else { return core::ptr::null_mut() };
    if gfp & GFP_ZERO != 0 {
        unsafe { core::ptr::write_bytes((crate::memory::phys_offset() + pa.as_u64()) as *mut u8, 0, 4096 << order) };
    }
    let pg = page::page(pa);
    if gfp & GFP_COMP != 0 && order > 0 {
        pg.index.store(order as u64, Ordering::Relaxed);
        pg.set(page::PG_C_COMPOUND);
    }
    cpage(pa.as_u64())
}

/// Drop a reference to `p` (for a compound block's first frame, possibly the block:
/// page::put_page).
unsafe fn c_put_page(p: *mut page::Page) { page::put_page(page_pa(p)); }

#[no_mangle]
unsafe extern "C" fn __free_pages(p: *mut page::Page, order: c_uint) {
    if unsafe { &*p }.test(page::PG_C_COMPOUND) { return unsafe { c_put_page(p) }; }
    let pa = page_pa(p).as_u64();
    for i in 0..1u64 << order { page::put_page(PhysAddr::new(pa + i * 4096)); }
}

#[no_mangle]
unsafe extern "C" fn get_page(p: *mut page::Page) { page::get_page(page_pa(p)); }

#[no_mangle]
unsafe extern "C" fn put_page(p: *mut page::Page) { unsafe { c_put_page(p) } }

#[no_mangle]
unsafe extern "C" fn lock_page(p: *mut page::Page) { unsafe { &*p }.lock(); }

#[no_mangle]
unsafe extern "C" fn unlock_page(p: *mut page::Page) { unsafe { &*p }.unlock(); }

#[no_mangle]
unsafe extern "C" fn trylock_page(p: *mut page::Page) -> c_int { unsafe { &*p }.trylock() as c_int }

/// Pages of UVM's own (not in the page cache) have nothing to write back.
#[no_mangle]
unsafe extern "C" fn set_page_dirty(p: *mut page::Page) -> bool {
    let pa = page_pa(p);
    page::get_page(pa); // mark_dirty_pages consumes one
    mm::mark_dirty_pages(alloc::vec![pa.as_u64()]);
    true
}

// ---------------- address spaces ----------------

/// C's `struct mm_struct` (uvm-os.h), inside each `Mm`. The `Mm` is found from it by
/// its offset in `Mm`; mm_users references are the `Arc`'s strong ones, mm_count its
/// weak ones (the memory stays while either exists).
#[repr(C)]
pub struct CMm {
    rk: usize,
    mm_users: AtomicI32,
    mm_count: AtomicI32,
    mmap_lock: [u64; 4],
    flags: c_ulong,
}
const _: () = assert!(core::mem::size_of::<CMm>() == 56);

impl CMm {
    pub fn new() -> CMm { CMm { rk: 0, mm_users: AtomicI32::new(1), mm_count: AtomicI32::new(1), mmap_lock: [0; 4], flags: 0 } }
}

/// The `Mm` of a C mm_struct (its memory: the `Mm` may have been dropped if only
/// mm_count references are left).
fn mm_ptr(c: *const CMm) -> *const Mm { (c as usize - core::mem::offset_of!(Mm, c)) as *const Mm }
/// The `Mm` of a C mm_struct the caller holds a user reference to (or that is the
/// caller's own address space).
unsafe fn mm_of<'a>(c: *const CMm) -> &'a Mm { unsafe { &*mm_ptr(c) } }
/// The VMAs of `c`, whose mmap lock the caller holds.
unsafe fn vm_of<'a>(c: *const CMm) -> &'a mut VmState {
    let m = unsafe { mm_of(c) };
    debug_assert!(m.vm.is_locked(), "VMA access without the mmap lock");
    unsafe { m.vm.data_locked() }
}

#[no_mangle]
unsafe extern "C" fn mmget(c: *mut CMm) { unsafe { Arc::increment_strong_count(mm_ptr(c)) } }

#[no_mangle]
unsafe extern "C" fn mmput(c: *mut CMm) { unsafe { Arc::decrement_strong_count(mm_ptr(c)) } }

#[no_mangle]
unsafe extern "C" fn mmget_not_zero(c: *mut CMm) -> bool {
    let w = ManuallyDrop::new(unsafe { Weak::from_raw(mm_ptr(c)) });
    match w.upgrade() { Some(a) => { core::mem::forget(a); true } None => false }
}

#[no_mangle]
unsafe extern "C" fn mmgrab(c: *mut CMm) {
    let w = ManuallyDrop::new(unsafe { Weak::from_raw(mm_ptr(c)) });
    core::mem::forget(Weak::clone(&w));
}

#[no_mangle]
unsafe extern "C" fn mmdrop(c: *mut CMm) { drop(unsafe { Weak::from_raw(mm_ptr(c)) }); }

#[no_mangle]
unsafe extern "C" fn rk_mmap_lock(c: *mut CMm) { unsafe { mm_of(c) }.vm.lock_raw(); }

#[no_mangle]
unsafe extern "C" fn rk_mmap_trylock(c: *mut CMm) -> c_int { unsafe { mm_of(c) }.vm.try_lock_raw() as c_int }

#[no_mangle]
unsafe extern "C" fn rk_mmap_unlock(c: *mut CMm) { unsafe { mm_of(c).vm.unlock_raw() } }

#[no_mangle]
unsafe extern "C" fn rk_mmap_locked(c: *mut CMm) -> bool { unsafe { mm_of(c) }.vm.is_locked() }

// ---------------- VMAs ----------------

/// C's `struct vm_area_struct` (kellos/fs.h), then our own fields: the persistent C
/// view of one VMA (`Vma::cview`).
#[repr(C)]
#[derive(Clone)]
pub struct CVma {
    pub vm_start: c_ulong,
    pub vm_end: c_ulong,
    pub vm_pgoff: c_ulong,
    pub vm_flags: c_ulong,
    pub vm_page_prot: c_ulong,
    pub vm_private_data: *mut c_void,
    pub vm_ops: *const CVmOps,
    /// The `Vma`, during the driver's mmap hook only (it moves afterwards).
    pub rk: *mut Vma,
    pub vm_file: *mut CFile,
    pub vm_mm: *mut CMm,
    /// The address_space this VMA is listed under for unmap_mapping_range (0: none).
    pub(super) key: usize,
}
const _: () = assert!(core::mem::offset_of!(CVma, key) == 80);

// The driver's private data is its business (as on Linux).
unsafe impl Send for CVma {}
unsafe impl Sync for CVma {}

/// vm_flags bits the C side owns (ours, `mm::VM_*`, are all below).
pub const VM_C_ONLY: c_ulong = !0xF_FFFF;
/// pgprot_t (kellos/fs.h).
pub const PGPROT_CACHE_MASK: c_ulong = 0xf;
pub const PGPROT_WRITE: c_ulong = 0x100;

impl CVma {
    /// The C view of `v`, in `mm`.
    pub fn of(v: &Vma, mm: &Mm) -> CVma {
        use crate::pat::CacheType as C;
        let cache = match v.cache { C::WriteBack => 0, C::WriteCombining => 1, C::Uncached => 2, C::UncachedMinus => 3, C::WriteThrough => 4 };
        CVma {
            vm_start: v.start, vm_end: v.end, vm_pgoff: v.pgoff,
            vm_flags: (v.flags & !(mm::VM_HEAP | mm::VM_STACK)) as c_ulong,
            vm_page_prot: cache | if v.flags & mm::VM_WRITE != 0 { PGPROT_WRITE } else { 0 },
            vm_private_data: core::ptr::null_mut(), vm_ops: core::ptr::null(), rk: core::ptr::null_mut(),
            vm_file: core::ptr::null_mut(), vm_mm: mm.cmm(), key: 0,
        }
    }
}

/// The C view of `v` (made now if it has none).
fn cview(mm: &Mm, v: &mut Vma) -> *mut CVma {
    if v.cview.is_none() { v.cview = Some(Box::new(CVma::of(v, mm))); }
    &mut **v.cview.as_mut().unwrap()
}

#[no_mangle]
unsafe extern "C" fn find_vma(c: *mut CMm, addr: c_ulong) -> *mut CVma {
    let (m, vm) = unsafe { (mm_of(c), vm_of(c)) };
    let key = match vm.vmas.range(..=addr).next_back() {
        Some((&k, v)) if v.end > addr => Some(k),
        _ => vm.vmas.range(addr..).next().map(|(&k, _)| k),
    };
    match key { Some(k) => cview(m, vm.vmas.get_mut(&k).unwrap()), None => core::ptr::null_mut() }
}

#[no_mangle]
unsafe extern "C" fn find_vma_intersection(c: *mut CMm, start: c_ulong, end: c_ulong) -> *mut CVma {
    let v = unsafe { find_vma(c, start) };
    if !v.is_null() && unsafe { (*v).vm_start } < end { v } else { core::ptr::null_mut() }
}

#[no_mangle]
unsafe extern "C" fn vma_lookup(c: *mut CMm, addr: c_ulong) -> *mut CVma {
    let v = unsafe { find_vma(c, addr) };
    if !v.is_null() && unsafe { (*v).vm_start } <= addr { v } else { core::ptr::null_mut() }
}

/// A C driver's vm_operations_struct (kellos/fs.h).
#[repr(C)]
pub struct CVmOps {
    pub open: Option<unsafe extern "C" fn(*mut CVma)>,
    pub close: Option<unsafe extern "C" fn(*mut CVma)>,
    pub fault: Option<unsafe extern "C" fn(*mut CVmFault) -> c_int>,
    pub page_mkwrite: Option<unsafe extern "C" fn(*mut CVmFault) -> c_int>,
}

/// C's `struct vm_fault`.
#[repr(C)]
pub struct CVmFault {
    pub vma: *mut CVma,
    pub flags: c_uint,
    pub pgoff: c_ulong,
    pub address: c_ulong,
    pub page: *mut page::Page,
    pub pfn: c_ulong,
}
const _: () = assert!(core::mem::size_of::<CVmFault>() == 48);

const RK_FAULT_PFN: c_int = 0;
const RK_FAULT_NOPAGE: c_int = 0x100;
const VM_FAULT_OOM: c_int = 0x1;
const VM_FAULT_SIGBUS: c_int = 0x2;
const FAULT_FLAG_WRITE: c_uint = 0x1;

/// The hooks a C driver's mmap left on a VMA. Every piece and copy of the VMA shares
/// this; each has its own C view (`Vma::cview`), which the hooks get.
pub struct CMapping { pub ops: *const CVmOps }

unsafe impl Send for CMapping {}
unsafe impl Sync for CMapping {}

impl CMapping {
    fn ops(&self) -> &CVmOps { unsafe { &*self.ops } }
    fn cv(v: &Vma) -> *mut CVma {
        let c = v.cview.as_ref().expect("C mapping without a C view");
        &**c as *const CVma as *mut CVma
    }
    fn call(&self, f: unsafe extern "C" fn(*mut CVmFault) -> c_int, vma: &Vma, addr: u64, write: bool) -> core::result::Result<mm::FaultPage, mm::FaultError> {
        let mut vmf = CVmFault {
            vma: Self::cv(vma), flags: if write { FAULT_FLAG_WRITE } else { 0 }, pgoff: vma.index_of(addr),
            address: addr, page: core::ptr::null_mut(), pfn: 0,
        };
        match unsafe { f(&mut vmf) } {
            RK_FAULT_PFN => Ok(mm::FaultPage::Pfn(vmf.pfn)),
            r if r & (VM_FAULT_OOM | VM_FAULT_SIGBUS) == VM_FAULT_OOM => Err(mm::FaultError::Oom),
            r if r & (VM_FAULT_OOM | VM_FAULT_SIGBUS) != 0 => Err(mm::FaultError::Bus(mm::BUS_ADRERR)),
            r if r & RK_FAULT_NOPAGE != 0 => Ok(mm::FaultPage::Retry),
            _ => Err(mm::FaultError::Bus(mm::BUS_ADRERR)),
        }
    }
}

impl VmOps for CMapping {
    fn fault(&self, vma: &Vma, addr: u64, write: bool) -> core::result::Result<mm::FaultPage, mm::FaultError> {
        let Some(f) = self.ops().fault else { return Err(mm::FaultError::Bus(mm::BUS_ADRERR)) };
        self.call(f, vma, addr, write)
    }
    fn page_mkwrite(&self, vma: &Vma, addr: u64) -> Option<core::result::Result<bool, mm::FaultError>> {
        let f = self.ops().page_mkwrite?;
        Some(self.call(f, vma, addr, true).map(|p| !matches!(p, mm::FaultPage::Retry)))
    }
    fn open(&self, vma: &Vma) {
        if let Some(f) = self.ops().open { unsafe { f(Self::cv(vma)) }; }
    }
    fn close(&self, vma: &Vma) {
        if let Some(f) = self.ops().close { unsafe { f(Self::cv(vma)) }; }
    }
    fn as_any(&self) -> Option<&dyn core::any::Any> { Some(self) }
}

/// Map RAM page `p` at `addr` of `cv` (mmap lock held): writable if vm_page_prot says
/// so, with a reference the unmapping drops. -EBUSY if something is mapped there.
#[no_mangle]
unsafe extern "C" fn vm_insert_page(cv: *mut CVma, addr: c_ulong, p: *mut page::Page) -> c_int {
    let cv = unsafe { &*cv };
    if addr % 4096 != 0 || addr < cv.vm_start || addr >= cv.vm_end { return -EFAULT as c_int; }
    let m = unsafe { mm_of(cv.vm_mm) };
    let Some(cache) = super::mem::cache_type((cv.vm_page_prot & PGPROT_CACHE_MASK) as u32) else { return -EINVAL as c_int };
    let mut flags = pt::USER | pt::PRESENT | mm::cache_bits(cache);
    if cv.vm_flags & mm::VM_EXEC as c_ulong == 0 { flags |= pt::NX; }
    if cv.vm_flags & mm::VM_SHARED as c_ulong != 0 { flags |= pt::SHARED; }
    if cv.vm_page_prot & PGPROT_WRITE != 0 { flags |= pt::WRITABLE; }
    let pa = page_pa(p).as_u64();
    let r = crate::memory::with(|mem| {
        let Some(e) = pt::entry(mem, m.l4, addr, true) else { return -ENOMEM as c_int };
        if pt::is_mapped(*e) { return -EBUSY as c_int; }
        fault::take_map_ref(pa);
        *e = pa | flags;
        pt::flush_page(m.l4, addr);
        0
    });
    if r == 0 { m.rss.fetch_add(1, Ordering::Relaxed); }
    r
}

/// Linux's vmf_insert_pfn_prot: map frame `pfn` at `addr` of `cv` (mmap lock held) with its
/// own cache type, no page reference. 0 also if something is mapped there already.
#[no_mangle]
unsafe extern "C" fn rk_vm_insert_pfn(cv: *mut CVma, addr: c_ulong, pfn: c_ulong, cache: c_uint, write: bool) -> c_int {
    let cv = unsafe { &*cv };
    if addr % 4096 != 0 || addr < cv.vm_start || addr >= cv.vm_end { return -EFAULT as c_int; }
    let m = unsafe { mm_of(cv.vm_mm) };
    let Some(cache) = super::mem::cache_type(cache) else { return -EINVAL as c_int };
    let mut flags = pt::USER | pt::PRESENT | pt::SPECIAL | mm::cache_bits(cache);
    if cv.vm_flags & mm::VM_EXEC as c_ulong == 0 { flags |= pt::NX; }
    if cv.vm_flags & mm::VM_SHARED as c_ulong != 0 { flags |= pt::SHARED; }
    if write && cv.vm_flags & mm::VM_WRITE as c_ulong != 0 { flags |= pt::WRITABLE; }
    crate::memory::with(|mem| {
        let Some(e) = pt::entry(mem, m.l4, addr, true) else { return -ENOMEM as c_int };
        if !pt::is_mapped(*e) {
            *e = (pfn << 12) | flags;
            pt::flush_page(m.l4, addr);
        }
        0
    })
}

/// Resolve a fault at `addr` of `cv` as a CPU access would (mmap lock held).
#[no_mangle]
unsafe extern "C" fn handle_mm_fault(cv: *mut CVma, addr: c_ulong, flags: c_uint, _regs: *mut c_void) -> c_int {
    let c = unsafe { (*cv).vm_mm };
    let (m, vm) = unsafe { (mm_of(c), vm_of(c)) };
    match fault::handle_locked(m, vm, addr, fault::Access { write: flags & FAULT_FLAG_WRITE != 0, ..Default::default() }) {
        Ok(()) => 0,
        Err(mm::FaultError::Oom) => VM_FAULT_OOM,
        Err(_) => VM_FAULT_SIGBUS,
    }
}

// ---------------- user pages ----------------

const FOLL_WRITE: c_uint = 0x1;

/// Fault in and take (`pin`: pin) `n` pages of `m` from `start`, the mmap lock held.
/// Returns how many (stops at the first that fails; -errno if that's the first).
unsafe fn gup(m: &Mm, start: u64, n: u64, gup_flags: c_uint, pages: *mut *mut page::Page, pin: bool) -> c_long {
    crate::sync::percpu::might_sleep();
    if start % 4096 != 0 { return -EINVAL as c_long; }
    let write = gup_flags & FOLL_WRITE != 0;
    let vm = unsafe { m.vm.data_locked() };
    let mut done = 0u64;
    let mut tries = 0;
    while done < n {
        let va = start + done * 4096;
        let got = crate::memory::with(|mem| {
            let e = pt::get(mem, m.l4, va);
            if e & pt::PRESENT == 0 || e & pt::USER == 0 || (write && e & pt::WRITABLE == 0) { return Ok(None); }
            if pages.is_null() { return Ok(Some(0)); }
            if e & pt::SPECIAL != 0 { return Err(EFAULT); }
            let pa = pt::frame_of(e);
            if pin { page::pin_page(PhysAddr::new(pa)) } else { page::get_page(PhysAddr::new(pa)) }
            Ok(Some(pa))
        });
        match got {
            Ok(Some(pa)) => {
                if !pages.is_null() { unsafe { *pages.add(done as usize) = cpage(pa) }; }
                done += 1;
                tries = 0;
            }
            Ok(None) => {
                tries += 1;
                let r = if tries > 1000 { Err(mm::FaultError::Oom) } else {
                    fault::handle_locked(m, vm, va, fault::Access { write, force: gup_flags & 0x10 != 0, ..Default::default() })
                };
                if let Err(e) = r {
                    if done > 0 { break; }
                    return -(match e { mm::FaultError::Oom => ENOMEM, _ => EFAULT }) as c_long;
                }
            }
            Err(e) => { if done > 0 { break; } return -e as c_long; }
        }
    }
    done as c_long
}

fn current_cmm() -> *mut CMm { unsafe { (*rk_current()).mm } }

#[no_mangle]
unsafe extern "C" fn get_user_pages_remote(c: *mut CMm, start: c_ulong, n: c_ulong, gup_flags: c_uint, pages: *mut *mut page::Page, _locked: *mut c_int) -> c_long {
    unsafe { gup(mm_of(c), start, n, gup_flags, pages, false) }
}

#[no_mangle]
unsafe extern "C" fn get_user_pages(start: c_ulong, n: c_ulong, gup_flags: c_uint, pages: *mut *mut page::Page) -> c_long {
    let c = current_cmm();
    if c.is_null() { return -EFAULT as c_long; }
    unsafe { gup(mm_of(c), start, n, gup_flags, pages, false) }
}

#[no_mangle]
unsafe extern "C" fn pin_user_pages_remote(c: *mut CMm, start: c_ulong, n: c_ulong, gup_flags: c_uint, pages: *mut *mut page::Page, _locked: *mut c_int) -> c_long {
    if pages.is_null() { return -EINVAL as c_long; }
    unsafe { gup(mm_of(c), start, n, gup_flags, pages, true) }
}

#[no_mangle]
unsafe extern "C" fn pin_user_pages(start: c_ulong, n: c_ulong, gup_flags: c_uint, pages: *mut *mut page::Page) -> c_long {
    let c = current_cmm();
    if c.is_null() || pages.is_null() { return -EFAULT as c_long; }
    unsafe { gup(mm_of(c), start, n, gup_flags, pages, true) }
}

#[no_mangle]
unsafe extern "C" fn unpin_user_page(p: *mut page::Page) { page::unpin_page(page_pa(p)); }

#[no_mangle]
unsafe extern "C" fn unpin_user_pages(pages: *mut *mut page::Page, n: c_ulong) {
    for i in 0..n as usize { unsafe { unpin_user_page(*pages.add(i)) }; }
}

#[no_mangle]
unsafe extern "C" fn unpin_user_pages_dirty_lock(pages: *mut *mut page::Page, n: c_ulong, dirty: bool) {
    for i in 0..n as usize {
        let p = unsafe { *pages.add(i) };
        if dirty { unsafe { set_page_dirty(p) }; }
        unsafe { unpin_user_page(p) };
    }
}

// ---------------- unmap_mapping_range ----------------

/// The C views of driver VMAs by the address_space they map (Linux's i_mmap tree): a
/// file's f_mapping, or the file itself. Kept current under this lock (taken under
/// `Mm::vm`, never the other way round).
static I_MMAP: Mutex<BTreeMap<usize, Vec<usize>>> = Mutex::new(BTreeMap::new());

/// List `cv` under its file's mapping (a new VMA of a driver mapping).
pub fn i_mmap_add(cv: &mut CVma) {
    cv.key = 0; // a copy's, until listed
    if cv.vm_file.is_null() { return; }
    let f = unsafe { &*cv.vm_file };
    cv.key = if f.f_mapping.is_null() { cv.vm_file as usize } else { f.f_mapping as usize };
    I_MMAP.lock().entry(cv.key).or_default().push(cv as *mut CVma as usize);
}

/// Take `cv` off the list (the VMA is going).
pub fn i_mmap_remove(cv: &mut CVma) {
    if cv.key == 0 { return; }
    let mut t = I_MMAP.lock();
    if let Some(v) = t.get_mut(&cv.key) {
        v.retain(|&p| p != cv as *mut CVma as usize);
        if v.is_empty() { t.remove(&cv.key); }
    }
    cv.key = 0;
}

/// Change `cv`'s bounds (a split, mremap or mprotect, under its mmap lock).
pub fn cview_update(cv: &mut CVma, start: u64, end: u64, pgoff: u64, flags: u32) {
    let _g = if cv.key != 0 { Some(I_MMAP.lock()) } else { None };
    cv.vm_start = start;
    cv.vm_end = end;
    cv.vm_pgoff = pgoff;
    cv.vm_flags = (flags & !(mm::VM_HEAP | mm::VM_STACK)) as c_ulong | (cv.vm_flags & VM_C_ONLY);
}

/// Unmap bytes `[holebegin, holebegin+holelen)` of the file offsets (0 = to the end)
/// from every VMA mapping `as` in every process. The VMAs stay; touching them runs
/// their fault hook again.
#[no_mangle]
unsafe extern "C" fn unmap_mapping_range(r#as: *mut c_void, holebegin: i64, holelen: i64, _even_cows: c_int) {
    let lo = (holebegin as u64) / 4096;
    let hi = if holelen == 0 { u64::MAX } else { (holebegin as u64).saturating_add(holelen as u64).div_ceil(4096) };
    let t = I_MMAP.lock();
    let Some(list) = t.get(&(r#as as usize)) else { return };
    for &p in list {
        let cv = unsafe { &*(p as *const CVma) };
        let pages = (cv.vm_end - cv.vm_start) / 4096;
        let (s, e) = (lo.max(cv.vm_pgoff), hi.min(cv.vm_pgoff + pages));
        if s >= e { continue; }
        let m = unsafe { mm_of(cv.vm_mm) };
        m.zap(cv.vm_start + (s - cv.vm_pgoff) * 4096, cv.vm_start + (e - cv.vm_pgoff) * 4096);
    }
}

/// Unmap every page of the VMAs a C driver mapped with `ops` (and, unless NULL,
/// `private`) in every process. The VMAs stay; touching them runs `fault` again. Like
/// unmap_mapping_range, takes no mmap lock (a fault hook may wait for the caller).
#[no_mangle]
extern "C" fn rk_unmap_vmas(ops: *const CVmOps, private: *mut c_void) {
    let t = I_MMAP.lock();
    for &p in t.values().flatten() {
        let cv = unsafe { &*(p as *const CVma) };
        if cv.vm_ops != ops || (!private.is_null() && cv.vm_private_data != private) { continue; }
        unsafe { mm_of(cv.vm_mm) }.zap(cv.vm_start, cv.vm_end);
    }
}
