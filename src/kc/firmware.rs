//! Firmware files for drivers (Linux's request_firmware): `name` is relative to the
//! firmware directory, e.g. "nvidia/610.43.02/gsp_tu10x.bin". Looked up in
//! /lib/firmware, then /disk/lib/firmware (the ext2 disk, or on bare metal the RAM
//! disk the USB stick brings along). The whole file is read into vmalloc memory.
use crate::vfs::{self, namei};
use core::ffi::{c_char, c_int, CStr};

const DIRS: [&str; 2] = ["/lib/firmware/", "/disk/lib/firmware/"];

fn load(path: &str) -> Result<(*mut u8, usize), i64> {
    let root = vfs::mount::root_path();
    let f = namei::open(&root, &root, path, vfs::O_RDONLY, 0)?;
    let size = f.stat()?.size as usize;
    if size == 0 { return Err(22); }
    let buf = crate::vmm::vmalloc(size).ok_or(12i64)?;
    let mut done = 0;
    while done < size {
        let dst = unsafe { core::slice::from_raw_parts_mut(buf.add(done), size - done) };
        match f.read(dst) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) => { crate::vmm::vfree(buf); return Err(e); }
        }
    }
    if done != size { crate::vmm::vfree(buf); return Err(5); }
    Ok((buf, size))
}

/// A firmware file for a Rust driver, by its name relative to the firmware directory.
pub fn request(name: &str) -> Result<alloc::vec::Vec<u8>, i64> {
    let (buf, n) = find(name)?;
    let v = unsafe { core::slice::from_raw_parts(buf, n) }.to_vec();
    crate::vmm::vfree(buf);
    Ok(v)
}

/// 0 and the file's bytes in `*data` (free with vfree) and `*size`, or -errno.
#[no_mangle]
unsafe extern "C" fn rk_request_firmware(name: *const c_char, data: *mut *mut u8, size: *mut usize) -> c_int {
    crate::sync::percpu::might_sleep();
    let Ok(name) = CStr::from_ptr(name).to_str() else { return -22 };
    match find(name) {
        Ok((buf, n)) => { *data = buf; *size = n; 0 }
        Err(e) => -(e as c_int),
    }
}

fn find(name: &str) -> Result<(*mut u8, usize), i64> {
    if name.is_empty() || name.starts_with('/') || name.split('/').any(|c| c == "..") { return Err(22); }
    let mut err = 2i64;
    for dir in DIRS {
        let path = alloc::format!("{dir}{name}");
        let t0 = crate::time::monotonic_ns();
        match load(&path) {
            Ok((buf, n)) => {
                crate::serial_println!("[firmware] {}: {} bytes in {} ms", path, n, (crate::time::monotonic_ns() - t0) / 1_000_000);
                return Ok((buf, n));
            }
            Err(e) => err = e,
        }
    }
    crate::serial_println!("[firmware] {} not found in /lib/firmware or /disk/lib/firmware (error {})", name, err);
    Err(err)
}
