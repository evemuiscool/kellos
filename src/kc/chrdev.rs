//! Character devices, user memory and mmap for C: `register_chrdev` makes a major
//! whose files call the C `file_operations`; `copy_to_user` & co. check and fault in
//! user memory like the kernel's own syscalls do, and copy with the fault-safe routines
//! of uaccess.rs (the memory may be unmapped by another thread meanwhile).
use crate::mm::{self, Vma};
use crate::process::{USER_END, USER_START};
use crate::syscall::check_user;
use crate::syscall::errno::*;
use crate::vfs::chrdev as vchr;
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::Result;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};

// ---------------- user memory ----------------

/// Where an address points: user memory (checked), kernel memory (direct), or nowhere.
enum Space { User, Kernel, Bad }

fn space(addr: u64, n: u64) -> Space {
    let Some(end) = addr.checked_add(n) else { return Space::Bad };
    if addr >= USER_START && end <= USER_END { Space::User }
    else if addr >= 0xFFFF_8000_0000_0000 { Space::Kernel }
    else { Space::Bad }
}

/// Make `[addr, addr+n)` safe to access, or say why not.
fn prepare(addr: u64, n: u64, write: bool) -> bool {
    if n == 0 { return true; }
    match space(addr, n) {
        Space::User => { crate::sync::percpu::might_sleep(); check_user(addr, n, write).is_ok() }
        Space::Kernel => true,
        Space::Bad => false,
    }
}

#[no_mangle]
unsafe extern "C" fn copy_to_user(dst: *mut c_void, src: *const c_void, n: c_ulong) -> c_ulong {
    if !prepare(dst as u64, n, true) { return n; }
    unsafe { crate::uaccess::copy_raw(dst as *mut u8, src as *const u8, n) }
}

#[no_mangle]
unsafe extern "C" fn copy_from_user(dst: *mut c_void, src: *const c_void, n: c_ulong) -> c_ulong {
    if !prepare(src as u64, n, false) {
        unsafe { core::ptr::write_bytes(dst as *mut u8, 0, n as usize) }; // Linux zero-fills what wasn't copied
        return n;
    }
    let left = unsafe { crate::uaccess::copy_raw(dst as *mut u8, src as *const u8, n) };
    unsafe { core::ptr::write_bytes((dst as *mut u8).add((n - left) as usize), 0, left as usize) };
    left
}

#[no_mangle]
unsafe extern "C" fn clear_user(dst: *mut c_void, n: c_ulong) -> c_ulong {
    if !prepare(dst as u64, n, true) { return n; }
    unsafe { crate::uaccess::clear_raw(dst as *mut u8, n) }
}

#[no_mangle]
unsafe extern "C" fn strncpy_from_user(dst: *mut c_char, src: *const c_char, count: c_long) -> c_long {
    if count <= 0 { return 0; }
    let mut i = 0;
    while i < count {
        let a = src as u64 + i as u64;
        // A page at a time, so a string ending just before an unmapped page works.
        let chunk = ((a & !0xFFF) + 0x1000 - a).min((count - i) as u64);
        if !prepare(a, chunk, false) { return -EFAULT as c_long; }
        let d = unsafe { dst.add(i as usize) } as *mut u8;
        if unsafe { crate::uaccess::copy_raw(d, a as *const u8, chunk) } != 0 { return -EFAULT as c_long; }
        for j in 0..chunk as c_long {
            if unsafe { *dst.add((i + j) as usize) } == 0 { return i + j; }
        }
        i += chunk as c_long;
    }
    count
}

// ---------------- pinning user pages ----------------

/// Linux's pin_user_pages (FOLL_LONGTERM): fault in `n` pages of the current process
/// from `uaddr` (writable ones if `write`: copy-on-write is broken first) and pin each
/// frame, which then stays allocated and in place until `rk_unpin_user_page`. Device
/// mappings (no `struct Page`) can't be pinned. Returns the number pinned (all `n`) or
/// -errno with nothing left pinned. Sleeps.
///
/// Limitation: a later fork marks the pinned page copy-on-write in both processes, and
/// the first write after that moves the writer to a copy (Linux copies pinned pages at
/// fork instead). Drivers pin buffers of processes that don't fork meanwhile.
#[no_mangle]
unsafe extern "C" fn rk_pin_user_pages(uaddr: c_ulong, n: c_ulong, write: bool, phys: *mut u64) -> c_long {
    crate::sync::percpu::might_sleep();
    if uaddr % 4096 != 0 { return -EINVAL as c_long; }
    let Some(len) = n.checked_mul(4096) else { return -EINVAL as c_long };
    if !matches!(space(uaddr, len), Space::User) { return -EFAULT as c_long; }
    let Some(mm) = mm::current_mm() else { return -EFAULT as c_long };
    let mut done = 0u64;
    let undo = |done: u64| for j in 0..done { crate::page::unpin_page(x86_64::PhysAddr::new(unsafe { *phys.add(j as usize) })) };
    while done < n {
        let va = uaddr + done * 4096;
        if let Err(e) = mm::fault::fault_in(va, va + 4096, write) { undo(done); return -e as c_long; }
        // Read the entry and pin under the memory lock, which unmapping also takes: the
        // frame can't go away in between. If it went before, fault it in again.
        let got = crate::memory::with(|m| {
            let e = mm::pt::get(m, mm.l4, va);
            if e & mm::pt::PRESENT == 0 || (write && e & mm::pt::WRITABLE == 0) { return Ok(None); }
            if e & mm::pt::SPECIAL != 0 { return Err(EFAULT); }
            let pa = mm::pt::frame_of(e);
            crate::page::pin_page(x86_64::PhysAddr::new(pa));
            Ok(Some(pa))
        });
        match got {
            Ok(Some(pa)) => { unsafe { *phys.add(done as usize) = pa }; done += 1; }
            Ok(None) => continue,
            Err(e) => { undo(done); return -e as c_long; }
        }
    }
    n as c_long
}

/// Drop a pin taken by `rk_pin_user_pages`. `dirty`: the device wrote the page (a
/// page-cache page is then written back).
#[no_mangle]
extern "C" fn rk_unpin_user_page(phys: u64, dirty: bool) {
    let pa = x86_64::PhysAddr::new(phys);
    if dirty {
        crate::page::get_page(pa); // mark_dirty_pages consumes one reference
        mm::mark_dirty_pages(alloc::vec![phys]);
    }
    crate::page::unpin_page(pa);
}

/// Linux's follow_pfn: the frame number mapped at `uaddr` of the current process, if
/// that is a device mapping (VM_IO or VM_PFNMAP); a driver mapping is faulted in
/// first. 0 or -errno.
#[no_mangle]
unsafe extern "C" fn rk_follow_pfn(uaddr: c_ulong, pfn: *mut c_ulong) -> c_int {
    crate::sync::percpu::might_sleep();
    let Some(mm) = mm::current_mm() else { return -EFAULT as c_int };
    let page = uaddr & !0xFFF;
    let io = mm.vm.lock().find(page).is_some_and(|v| v.flags & (mm::VM_IO | mm::VM_PFNMAP) != 0);
    if !io { return -EINVAL as c_int; }
    for _ in 0..1000 {
        let e = crate::memory::with(|m| mm::pt::get(m, mm.l4, page));
        if e & mm::pt::PRESENT != 0 {
            unsafe { *pfn = mm::pt::frame_of(e) / 4096 };
            return 0;
        }
        if mm::fault::handle(&mm, page, mm::fault::Access::default()).is_err() { return -EFAULT as c_int; }
    }
    -EFAULT as c_int
}

#[no_mangle]
extern "C" fn access_ok(p: *const c_void, n: c_ulong) -> bool { n == 0 || matches!(space(p as u64, n), Space::User) }

// ---------------- files ----------------

#[repr(C)]
pub struct CFile {
    pub private_data: *mut c_void,
    pub f_flags: c_uint,
    pub major: c_uint,
    pub minor: c_uint,
    pad: c_uint,
    pub rk: *mut c_void,
    /// What unmap_mapping_range calls this file's mappings (NULL: the file itself).
    pub f_mapping: *mut c_void,
    /// The driver's file_operations (an identity for C).
    pub f_op: *const c_void,
}

#[repr(C)]
pub struct PollTable { rk: *mut Vec<PollWait> }

pub use super::mm::CVma;
use super::mm::CMapping;

type Isize = isize;

#[repr(C)]
pub struct CFileOps {
    pub open: Option<unsafe extern "C" fn(*mut CFile) -> c_int>,
    pub release: Option<unsafe extern "C" fn(*mut CFile) -> c_int>,
    pub read: Option<unsafe extern "C" fn(*mut CFile, *mut c_char, usize, *mut i64) -> Isize>,
    pub write: Option<unsafe extern "C" fn(*mut CFile, *const c_char, usize, *mut i64) -> Isize>,
    pub unlocked_ioctl: Option<unsafe extern "C" fn(*mut CFile, c_uint, c_ulong) -> c_long>,
    pub mmap: Option<unsafe extern "C" fn(*mut CFile, *mut CVma) -> c_int>,
    pub poll: Option<unsafe extern "C" fn(*mut CFile, *mut PollTable) -> c_uint>,
    pub llseek: Option<unsafe extern "C" fn(*mut CFile, i64, c_int) -> i64>,
}

/// An open file of a C character device.
struct CDevFile { fops: *const CFileOps, cf: UnsafeCell<CFile> }

// The C driver synchronises its own state, as on Linux (struct file is shared).
unsafe impl Send for CDevFile {}
unsafe impl Sync for CDevFile {}

impl CDevFile {
    fn ops(&self) -> &CFileOps { unsafe { &*self.fops } }
    fn file(&self, f: &File) -> *mut CFile {
        let cf = self.cf.get();
        // rk = the File, which outlives every call into the driver (fget/fput use it).
        unsafe { (*cf).f_flags = f.flags(); (*cf).rk = f as *const File as *mut c_void };
        cf
    }
}

fn ret(r: isize) -> Result<usize> { if r < 0 { Err(-r as i64) } else { Ok(r as usize) } }

const POLLIN: c_uint = 0x1;
const POLLOUT: c_uint = 0x4;
const POLLERR: c_uint = 0x8;
const POLLHUP: c_uint = 0x10;
const POLLRDNORM: c_uint = 0x40;
const POLLWRNORM: c_uint = 0x100;

impl FileOps for CDevFile {
    fn open(&self, f: &File) -> Result<()> {
        let cf = self.file(f);
        match self.ops().open {
            Some(o) => { let r = unsafe { o(cf) }; if r < 0 { Err(-r as i64) } else { Ok(()) } }
            None => Ok(()),
        }
    }
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> {
        let Some(rd) = self.ops().read else { return Err(EINVAL) };
        let mut p = *pos as i64;
        let r = unsafe { rd(self.file(f), buf.as_mut_ptr() as *mut c_char, buf.len(), &mut p) };
        *pos = p as u64;
        ret(r)
    }
    fn write(&self, f: &File, buf: &[u8], pos: &mut u64) -> Result<usize> {
        let Some(wr) = self.ops().write else { return Err(EINVAL) };
        let mut p = *pos as i64;
        let r = unsafe { wr(self.file(f), buf.as_ptr() as *const c_char, buf.len(), &mut p) };
        *pos = p as u64;
        ret(r)
    }
    fn ioctl(&self, f: &File, cmd: u64, arg: u64) -> Result<u64> {
        let Some(io) = self.ops().unlocked_ioctl else { return Err(ENOTTY) };
        let r = unsafe { io(self.file(f), cmd as c_uint, arg) };
        if r < 0 { Err(-r) } else { Ok(r as u64) }
    }
    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        let Some(seek) = self.ops().llseek else { return crate::vfs::file::generic_llseek(f, pos, off, whence) };
        let r = unsafe { seek(self.file(f), off, whence as c_int) };
        if r < 0 { return Err(-r); }
        *pos = r as u64;
        Ok(*pos)
    }
    fn mmap_late(&self) -> bool { true }
    fn mmap(&self, f: &File, vma: &mut Vma) -> Result<()> {
        let Some(mm_hook) = self.ops().mmap else { return Err(ENODEV) };
        // Runs as on Linux: vm_start is known and the caller holds the mmap lock.
        let cur = mm::current_mm().ok_or(EINVAL)?;
        let mut cv = alloc::boxed::Box::new(CVma::of(vma, &cur));
        drop(cur);
        cv.vm_page_prot &= !super::mm::PGPROT_WRITE; // the driver sets it (vm_get_page_prot) if it wants
        cv.vm_page_prot |= if vma.flags & mm::VM_SHARED != 0 && vma.flags & mm::VM_WRITE != 0 { super::mm::PGPROT_WRITE } else { 0 };
        cv.vm_file = self.file(f);
        cv.rk = vma;
        let r = unsafe { mm_hook(self.file(f), &mut *cv) };
        cv.rk = core::ptr::null_mut();
        if r < 0 { return Err(-r as i64); }
        // The driver may add "don't copy/expand", I/O and PFN-map bits, and drop access
        // and MAY* bits (a read-only mapping); nothing else.
        let add = (mm::VM_DONTCOPY | mm::VM_DONTEXPAND | mm::VM_IO | mm::VM_PFNMAP) as c_ulong;
        let narrow = (mm::VM_WRITE | mm::VM_EXEC | mm::VM_MAYREAD | mm::VM_MAYWRITE | mm::VM_MAYEXEC | mm::VM_MAYSHARE) as c_ulong;
        vma.flags |= (cv.vm_flags & add) as u32;
        vma.flags &= !((narrow & !cv.vm_flags) as u32);
        // As on Linux, the driver may rebase the offset its fault hook sees.
        vma.pgoff = cv.vm_pgoff;
        if !cv.vm_ops.is_null() {
            // Pages come from the driver's fault hook, with the cache type it set.
            let Some(cache) = super::mem::cache_type((cv.vm_page_prot & super::mm::PGPROT_CACHE_MASK) as u32) else { return Err(EINVAL) };
            vma.cache = cache;
            vma.ops = Some(Arc::new(CMapping { ops: cv.vm_ops }));
        }
        let (s, e, p, fl) = (vma.start, vma.end, vma.pgoff, vma.flags);
        super::mm::cview_update(&mut cv, s, e, p, fl);
        super::mm::i_mmap_add(&mut cv);
        vma.cview = Some(cv);
        if vma.pfn.is_none() && vma.ops.is_none() {
            crate::serial_println!("[kc] C mmap hook mapped nothing; the mapping is anonymous memory");
        }
        Ok(())
    }
    fn poll(&self, f: &File) -> PollState {
        let Some(p) = self.ops().poll else { return (true, true, false) };
        let m = unsafe { p(self.file(f), core::ptr::null_mut()) };
        (m & (POLLIN | POLLRDNORM | POLLERR | POLLHUP) != 0, m & (POLLOUT | POLLWRNORM | POLLERR) != 0, m & POLLHUP != 0)
    }
    fn poll_queues(&self, f: &File) -> Vec<PollWait> {
        let Some(p) = self.ops().poll else { return Vec::new() };
        let mut v = Vec::new();
        let mut pt = PollTable { rk: &mut v };
        unsafe { p(self.file(f), &mut pt) };
        v
    }
    fn release(&self, f: &File) {
        if let Some(r) = self.ops().release { unsafe { r(self.file(f)) }; }
    }
    fn as_any(&self) -> Option<&dyn core::any::Any> { Some(self) }
}

/// A descriptor reserved by `rk_fd_reserve`: every operation fails until it is installed.
struct ReservedFile;
impl FileOps for ReservedFile {}

/// Linux's get_unused_fd_flags: the lowest free descriptor of the current process, or
/// -errno. Until rk_fd_install it names a file that does nothing (on Linux: EBADF).
#[no_mangle]
extern "C" fn rk_fd_reserve(cloexec: bool) -> c_int {
    let f = crate::vfs::eventfd::new_anon_file("[reserved]", 2, Arc::new(ReservedFile), alloc::boxed::Box::new(()));
    match crate::vfs::syscalls::install_fd(f, cloexec, 0) { Ok(fd) => fd as c_int, Err(e) => -e as c_int }
}

/// put_unused_fd.
#[no_mangle]
extern "C" fn rk_fd_unreserve(fd: c_int) { let _ = crate::vfs::syscalls::sys_close(fd as u64); }

/// fd_install: make reserved `fd` an open file without a device node, with C operations
/// and `private` as its private_data. Its release hook runs when the last descriptor goes.
#[no_mangle]
unsafe extern "C" fn rk_fd_install(fd: c_int, name: *const c_char, flags: c_uint, fops: *const CFileOps, private: *mut c_void) {
    let ops = CDevFile {
        fops,
        cf: UnsafeCell::new(CFile {
            private_data: private, f_flags: flags, major: 0, minor: 0, pad: 0, rk: core::ptr::null_mut(),
            f_mapping: core::ptr::null_mut(), f_op: fops as *const c_void,
        }),
    };
    let f = crate::vfs::eventfd::new_anon_file(unsafe { super::cstr(name) }, flags, Arc::new(ops), alloc::boxed::Box::new(()));
    crate::vfs::syscalls::replace_fd(fd as usize, f);
}

/// The C file behind descriptor `fd` of the current process, if it is a C character
/// device, with a reference held until fput(). Lets a driver accept an fd of its own
/// device as an ioctl argument (as Linux drivers do with fget()).
#[no_mangle]
extern "C" fn fget(fd: c_uint) -> *mut CFile {
    let Ok(file) = crate::vfs::syscalls::get_file(fd as u64) else { return core::ptr::null_mut() };
    let Some(cdev) = file.fops.as_any().and_then(|a| a.downcast_ref::<CDevFile>()) else { return core::ptr::null_mut() };
    let cf = cdev.file(&file);
    core::mem::forget(file); // the reference fput() drops
    cf
}

#[no_mangle]
unsafe extern "C" fn fput(cf: *mut CFile) {
    if cf.is_null() { return; }
    // Dropping the last reference closes the file (release runs here).
    unsafe { Arc::decrement_strong_count((*cf).rk as *const File) };
}

#[no_mangle]
unsafe extern "C" fn poll_wait(_f: *mut CFile, wq: *const super::sync::CWaitHead, pt: *mut PollTable) {
    if pt.is_null() || wq.is_null() { return; }
    let q = unsafe { super::sync::queue_arc(wq) };
    unsafe { (*(*pt).rk).push(PollWait::Shared(q)) };
}

#[no_mangle]
unsafe extern "C" fn register_chrdev(major: c_uint, name: *const c_char, fops: *const CFileOps) -> c_int {
    if fops.is_null() { return -EINVAL as c_int; }
    let major = if major == 0 {
        match vchr::free_major(254, 234) { Some(m) => m, None => return -EBUSY as c_int }
    } else { major };
    let name: &'static str = String::from(unsafe { super::cstr(name) }).leak();
    let fops_addr = fops as usize;
    let hook: vchr::DynOpenHook = Arc::new(move |minor| {
        Ok(Arc::new(CDevFile {
            fops: fops_addr as *const CFileOps,
            cf: UnsafeCell::new(CFile {
                private_data: core::ptr::null_mut(), f_flags: 0, major, minor, pad: 0, rk: core::ptr::null_mut(),
                f_mapping: core::ptr::null_mut(), f_op: fops_addr as *const c_void,
            }),
        }) as Arc<dyn FileOps>)
    });
    match vchr::register_dyn(major, name, hook) {
        Ok(()) => major as c_int,
        Err(e) => -e as c_int,
    }
}

#[no_mangle]
extern "C" fn unregister_chrdev(major: c_uint, _name: *const c_char) { vchr::unregister(major); }

#[no_mangle]
unsafe extern "C" fn rk_devfs_create(name: *const c_char, major: c_uint, minor: c_uint, mode: c_uint) -> c_int {
    match crate::vfs::devfs::add_char_node(unsafe { super::cstr(name) }, mode, major, minor) {
        Ok(()) => 0,
        Err(e) => -e as c_int,
    }
}

#[no_mangle]
unsafe extern "C" fn rk_devfs_remove(name: *const c_char) { crate::vfs::devfs::remove_node(unsafe { super::cstr(name) }); }

// ---------------- mmap ----------------

/// The VMA a driver's mmap hook is setting up (these calls are only for that).
unsafe fn vma_of<'a>(cv: *mut CVma) -> &'a mut Vma {
    let v = unsafe { (*cv).rk };
    assert!(!v.is_null(), "remap_pfn_range/dma_mmap_coherent outside a driver's mmap hook");
    unsafe { &mut *v }
}

#[no_mangle]
unsafe extern "C" fn remap_pfn_range(cv: *mut CVma, addr: c_ulong, pfn: c_ulong, size: c_ulong, prot: c_ulong) -> c_int {
    let vma = unsafe { vma_of(cv) };
    if addr != vma.start { return -EINVAL as c_int; }
    let prot = prot & super::mm::PGPROT_CACHE_MASK; // the write bit: VM_WRITE decides
    let Some(cache) = super::mem::cache_type(prot as u32) else { return -EINVAL as c_int };
    let Some(phys) = pfn.checked_mul(4096) else { return -EINVAL as c_int };
    // Same policy as /dev/mem: kernel-managed RAM only under a hypervisor... unless it's
    // the driver's own allocation, which it may map: so RAM is allowed, cached only.
    if crate::frame::overlaps_ram(phys, phys.saturating_add(size)) && prot != 0 {
        return -EINVAL as c_int; // RAM must be mapped write-back (no cache-type aliases)
    }
    match mm::remap_pfn_range(vma, phys, size, cache) {
        Ok(()) => { unsafe { (*cv).vm_flags = vma.flags as c_ulong | ((*cv).vm_flags & super::mm::VM_C_ONLY); (*cv).vm_page_prot = prot }; 0 }
        Err(e) => -e as c_int,
    }
}

#[no_mangle]
unsafe extern "C" fn io_remap_pfn_range(cv: *mut CVma, addr: c_ulong, pfn: c_ulong, size: c_ulong, prot: c_ulong) -> c_int {
    unsafe { remap_pfn_range(cv, addr, pfn, size, prot) }
}

#[no_mangle]
unsafe extern "C" fn dma_mmap_coherent(_d: *mut c_void, cv: *mut CVma, cpu: *mut c_void, _handle: u64, size: usize) -> c_int {
    let vma = unsafe { vma_of(cv) };
    let off = unsafe { (*cv).vm_pgoff } * 4096; // as the driver left it (an offset into the buffer)
    match crate::dma::dma_mmap_coherent(vma, cpu as u64, size, off) {
        Ok(()) => { unsafe { (*cv).vm_flags = vma.flags as c_ulong | ((*cv).vm_flags & super::mm::VM_C_ONLY) }; 0 }
        Err(e) => -e as c_int,
    }
}
