//! /dev/fb0: the boot framebuffer as a Linux fbdev device (character major 29).
//!
//! FBIOGET_VSCREENINFO / FBIOGET_FSCREENINFO describe it, mmap() maps it write-combining
//! (a PFN mapping, `mm::remap_pfn_range`), read()/write() go through the kernel's mapping.
//! The console keeps drawing on the same pixels unless the program switches the tty to
//! graphics mode (KDSETMODE KD_GRAPHICS on /dev/tty0, see chrdev.rs), as X and other
//! fbdev programs do.
use crate::fbcon::{self, FbInfo};
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user};
use crate::vfs::file::{File, FileOps};
use crate::vfs::Result;
use alloc::sync::Arc;
use bootloader_api::info::PixelFormat;

pub const FB_MAJOR: u32 = 29;

const FBIOGET_VSCREENINFO: u64 = 0x4600;
const FBIOPUT_VSCREENINFO: u64 = 0x4601;
const FBIOGET_FSCREENINFO: u64 = 0x4602;
const FBIOPAN_DISPLAY: u64 = 0x4606;
const FBIOBLANK: u64 = 0x4611;

/// struct fb_bitfield
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Bitfield { offset: u32, length: u32, msb_right: u32 }

/// struct fb_var_screeninfo (160 bytes)
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VarScreenInfo {
    xres: u32, yres: u32, xres_virtual: u32, yres_virtual: u32, xoffset: u32, yoffset: u32,
    bits_per_pixel: u32, grayscale: u32,
    red: Bitfield, green: Bitfield, blue: Bitfield, transp: Bitfield,
    nonstd: u32, activate: u32, height: u32, width: u32, accel_flags: u32,
    pixclock: u32, left_margin: u32, right_margin: u32, upper_margin: u32, lower_margin: u32,
    hsync_len: u32, vsync_len: u32, sync: u32, vmode: u32, rotate: u32, colorspace: u32,
    reserved: [u32; 4],
}
const _: () = assert!(core::mem::size_of::<VarScreenInfo>() == 160);

/// struct fb_fix_screeninfo (80 bytes on x86_64)
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FixScreenInfo {
    id: [u8; 16],
    smem_start: u64,
    smem_len: u32,
    type_: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16, ypanstep: u16, ywrapstep: u16,
    line_length: u32,
    mmio_start: u64,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}
const _: () = assert!(core::mem::size_of::<FixScreenInfo>() == 80);

const FB_TYPE_PACKED_PIXELS: u32 = 0;
const FB_VISUAL_TRUECOLOR: u32 = 2;

fn smem_len(i: &FbInfo) -> u64 { (i.pitch * i.height) as u64 }

fn var_info(i: &FbInfo) -> VarScreenInfo {
    let bf = |offset, length| Bitfield { offset, length, msb_right: 0 };
    let (r, g, b) = match i.format {
        PixelFormat::Rgb => (bf(0, 8), bf(8, 8), bf(16, 8)),
        PixelFormat::Unknown { red_position, green_position, blue_position } =>
            (bf(red_position as u32, 8), bf(green_position as u32, 8), bf(blue_position as u32, 8)),
        PixelFormat::U8 => (bf(0, 8), bf(0, 8), bf(0, 8)),
        _ => (bf(16, 8), bf(8, 8), bf(0, 8)), // BGR: blue in the low byte
    };
    VarScreenInfo {
        xres: i.width as u32, yres: i.height as u32, xres_virtual: (i.pitch / i.bytes_per_pixel) as u32,
        yres_virtual: i.height as u32, bits_per_pixel: (i.bytes_per_pixel * 8) as u32,
        grayscale: matches!(i.format, PixelFormat::U8) as u32,
        red: r, green: g, blue: b, height: u32::MAX, width: u32::MAX, ..Default::default()
    }
}

fn fix_info(i: &FbInfo) -> FixScreenInfo {
    let mut id = [0u8; 16];
    id[..9].copy_from_slice(b"kellos-fb");
    FixScreenInfo {
        id, smem_start: i.phys, smem_len: smem_len(i) as u32, type_: FB_TYPE_PACKED_PIXELS,
        visual: FB_VISUAL_TRUECOLOR, line_length: i.pitch as u32, ..Default::default()
    }
}

struct FbDev;

impl FileOps for FbDev {
    fn read(&self, _f: &File, out: &mut [u8], pos: &mut u64) -> Result<usize> {
        let i = fbcon::info().ok_or(ENODEV)?;
        let len = smem_len(&i);
        if *pos >= len { return Ok(0); }
        let n = (out.len() as u64).min(len - *pos) as usize;
        for (k, b) in out[..n].iter_mut().enumerate() {
            *b = unsafe { core::ptr::read_volatile((i.virt + *pos + k as u64) as *const u8) };
        }
        *pos += n as u64;
        Ok(n)
    }
    fn write(&self, _f: &File, data: &[u8], pos: &mut u64) -> Result<usize> {
        let i = fbcon::info().ok_or(ENODEV)?;
        let len = smem_len(&i);
        if *pos >= len { return Err(ENOSPC); }
        let n = (data.len() as u64).min(len - *pos) as usize;
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), (i.virt + *pos) as *mut u8, n) };
        fbcon::drawn();
        *pos += n as u64;
        Ok(n)
    }
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        let i = fbcon::info().ok_or(ENODEV)?;
        match cmd {
            FBIOGET_VSCREENINFO => { write_user(arg, var_info(&i))?; Ok(0) }
            FBIOGET_FSCREENINFO => { write_user(arg, fix_info(&i))?; Ok(0) }
            FBIOPUT_VSCREENINFO => {
                // Only the current mode exists.
                let v: VarScreenInfo = read_user(arg)?;
                if v.xres != i.width as u32 || v.yres != i.height as u32 || v.bits_per_pixel != (i.bytes_per_pixel * 8) as u32 {
                    return Err(EINVAL);
                }
                write_user(arg, var_info(&i))?;
                Ok(0)
            }
            FBIOPAN_DISPLAY | FBIOBLANK => Ok(0),
            _ => Err(ENOTTY),
        }
    }
    fn mmap(&self, _f: &File, vma: &mut crate::mm::Vma) -> Result<()> {
        let i = fbcon::info().ok_or(ENODEV)?;
        let len = crate::mm::page_up(smem_len(&i));
        let off = vma.pgoff.checked_mul(4096).ok_or(EINVAL)?;
        if off.checked_add(vma.len()).is_none_or(|e| e > len) { return Err(EINVAL); }
        // Memory (virtio-gpu) is mapped like memory, and its driver has to watch it now.
        if fbcon::in_ram() {
            crate::drivers::virtio::gpu::mapped();
            return crate::mm::remap_pfn_range(vma, i.phys + off, len - off, crate::pat::CacheType::WriteBack);
        }
        crate::mm::remap_pfn_range(vma, i.phys + off, len - off, crate::pat::CacheType::WriteCombining)
    }
}

fn open_fb(minor: u32) -> Result<Arc<dyn FileOps>> {
    if minor != 0 || fbcon::info().is_none() { return Err(ENXIO); }
    Ok(Arc::new(FbDev))
}

/// Register the driver (the node appears in /dev when there is a framebuffer).
pub fn init() { let _ = crate::vfs::chrdev::register(FB_MAJOR, "fb", open_fb); }

/// Is there a framebuffer to offer as /dev/fb0?
pub fn present() -> bool { fbcon::info().is_some() }
