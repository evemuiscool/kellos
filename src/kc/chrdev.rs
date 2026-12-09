//! Character devices, user memory and mmap for C: `register_chrdev` makes a major
//! whose files call the C `file_operations`; `copy_to_user` & co. check and fault in
//! user memory like the kernel's own syscalls do.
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
    unsafe { core::ptr::copy(src as *const u8, dst as *mut u8, n as usize) };
    0
}

#[no_mangle]
unsafe extern "C" fn copy_from_user(dst: *mut c_void, src: *const c_void, n: c_ulong) -> c_ulong {
    if !prepare(src as u64, n, false) {
        unsafe { core::ptr::write_bytes(dst as *mut u8, 0, n as usize) }; // Linux zero-fills what wasn't copied
        return n;
    }
    unsafe { core::ptr::copy(src as *const u8, dst as *mut u8, n as usize) };
    0
}

#[no_mangle]
unsafe extern "C" fn clear_user(dst: *mut c_void, n: c_ulong) -> c_ulong {
    if !prepare(dst as u64, n, true) { return n; }
    unsafe { core::ptr::write_bytes(dst as *mut u8, 0, n as usize) };
    0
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
        for j in 0..chunk as c_long {
            let c = unsafe { *src.add((i + j) as usize) };
            unsafe { *dst.add((i + j) as usize) = c };
            if c == 0 { return i + j; }
        }
        i += chunk as c_long;
    }
    count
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
}

#[repr(C)]
pub struct PollTable { rk: *mut Vec<PollWait> }

#[repr(C)]
pub struct CVma {
    pub vm_start: c_ulong,
    pub vm_end: c_ulong,
    pub vm_pgoff: c_ulong,
    pub vm_flags: c_ulong,
    pub vm_page_prot: c_ulong,
    pub vm_private_data: *mut c_void,
    pub rk: *mut Vma,
}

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
    fn mmap(&self, f: &File, vma: &mut Vma) -> Result<()> {
        let Some(mm_hook) = self.ops().mmap else { return Err(ENODEV) };
        let mut cv = CVma {
            vm_start: vma.start, vm_end: vma.end, vm_pgoff: vma.pgoff, vm_flags: vma.flags as c_ulong,
            vm_page_prot: 0, vm_private_data: core::ptr::null_mut(), rk: vma,
        };
        let r = unsafe { mm_hook(self.file(f), &mut cv) };
        if r < 0 { return Err(-r as i64); }
        // The driver may add "don't copy/expand" or I/O bits and drop MAY* bits; nothing else.
        let add = (mm::VM_DONTCOPY | mm::VM_DONTEXPAND | mm::VM_IO) as c_ulong;
        let may = (mm::VM_MAYREAD | mm::VM_MAYWRITE | mm::VM_MAYEXEC | mm::VM_MAYSHARE) as c_ulong;
        vma.flags |= (cv.vm_flags & add) as u32;
        vma.flags &= !((may & !cv.vm_flags) as u32);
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
            cf: UnsafeCell::new(CFile { private_data: core::ptr::null_mut(), f_flags: 0, major, minor, pad: 0, rk: core::ptr::null_mut() }),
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

unsafe fn vma_of<'a>(cv: *mut CVma) -> &'a mut Vma { unsafe { &mut *(*cv).rk } }

#[no_mangle]
unsafe extern "C" fn remap_pfn_range(cv: *mut CVma, addr: c_ulong, pfn: c_ulong, size: c_ulong, prot: c_ulong) -> c_int {
    let vma = unsafe { vma_of(cv) };
    if addr != vma.start { return -EINVAL as c_int; }
    let Some(cache) = super::mem::cache_type(prot as u32) else { return -EINVAL as c_int };
    let Some(phys) = pfn.checked_mul(4096) else { return -EINVAL as c_int };
    // Same policy as /dev/mem: kernel-managed RAM only under a hypervisor... unless it's
    // the driver's own allocation, which it may map: so RAM is allowed, cached only.
    if crate::frame::overlaps_ram(phys, phys.saturating_add(size)) && prot != 0 {
        return -EINVAL as c_int; // RAM must be mapped write-back (no cache-type aliases)
    }
    match mm::remap_pfn_range(vma, phys, size, cache) {
        Ok(()) => { unsafe { (*cv).vm_flags = vma.flags as c_ulong; (*cv).vm_page_prot = prot }; 0 }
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
        Ok(()) => { unsafe { (*cv).vm_flags = vma.flags as c_ulong }; 0 }
        Err(e) => -e as c_int,
    }
}
