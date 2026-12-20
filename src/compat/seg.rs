//! Segment registers and per-thread GDT entries. 32-bit code reaches its thread-local
//! storage through a segment (%gs), whose descriptor is one of three GDT slots switched
//! with the task (`Segs::tls`); a 64-bit program has a base MSR instead and needs none.
use crate::gdt;
use crate::process;
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user, SysResult};
use x86_64::registers::model_specific::{FsBase, GsBase};
use x86_64::VirtAddr;

/// The user-visible segment state of a task besides cs and ss, which every return to
/// user mode sets.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Segs {
    pub ds: u16, pub es: u16, pub fs: u16, pub gs: u16,
    pub fs_base: u64, pub gs_base: u64,
    /// GDT entries TLS_FIRST.. while the task runs.
    pub tls: [u64; gdt::TLS_ENTRIES],
}

impl Segs {
    /// A new program's.
    pub fn new_program(is32: bool) -> Segs {
        let d = if is32 { gdt::USER_DS } else { 0 };
        Segs { ds: d, es: d, ..Default::default() }
    }

    /// What the CPU has now; `tls` is the task's own copy.
    pub fn read(tls: [u64; gdt::TLS_ENTRIES]) -> Segs {
        let (ds, es, fs, gs): (u16, u16, u16, u16);
        unsafe {
            core::arch::asm!("mov {0:x}, ds", "mov {1:x}, es", "mov {2:x}, fs", "mov {3:x}, gs",
                out(reg) ds, out(reg) es, out(reg) fs, out(reg) gs, options(nomem, nostack, preserves_flags));
        }
        Segs { ds, es, fs, gs, fs_base: FsBase::read().as_u64(), gs_base: GsBase::read().as_u64(), tls }
    }

    /// Load everything, on a CPU that had `old`. Interrupts off.
    pub fn load(&self, old: &Segs) {
        if self.tls != old.tls { gdt::set_tls(&self.tls); }
        // Null stays null without a (slow) load: what nearly every switch between
        // 64-bit programs sees.
        if self.ds | old.ds != 0 { load_sel(Reg::Ds, self.check(self.ds)); }
        if self.es | old.es != 0 { load_sel(Reg::Es, self.check(self.es)); }
        if self.fs | old.fs != 0 { load_sel(Reg::Fs, self.check(self.fs)); }
        if self.gs | old.gs != 0 { load_sel(Reg::Gs, self.check(self.gs)); }
        // A real selector brought its descriptor's base; a null one has the MSR's.
        if self.check(self.fs) <= 3 { FsBase::write(VirtAddr::new(self.fs_base)); }
        if self.check(self.gs) <= 3 { GsBase::write(VirtAddr::new(self.gs_base)); }
    }

    /// `sel` if loading it can't fault, else 0. A thread can clear a descriptor whose
    /// selector it still has loaded, and sigreturn loads what user memory says: the
    /// kernel taking #GP for either would be a panic.
    fn check(&self, sel: u16) -> u16 { if loadable(sel, &self.tls) { sel } else { 0 } }
}

fn loadable(sel: u16, tls: &[u64; gdt::TLS_ENTRIES]) -> bool {
    if sel <= 3 { return true; } // null
    if sel & 7 != 3 { return false; } // the LDT, or not ring 3
    match sel >> 3 {
        i if i == gdt::USER_DS >> 3 || i == gdt::USER_CS32 >> 3 || i == gdt::USER_CS >> 3 => true,
        i if (gdt::TLS_FIRST..gdt::TLS_FIRST + gdt::TLS_ENTRIES as u16).contains(&i) => tls[(i - gdt::TLS_FIRST) as usize] & PRESENT != 0,
        _ => false,
    }
}

enum Reg { Ds, Es, Fs, Gs }

#[derive(Clone, Copy)]
pub enum Which { Fs, Gs }

/// A base is about to be set by address (arch_prctl): a selector still loaded would
/// bring its descriptor's base back at the next switch.
pub fn clear_selector(w: Which) {
    let mut s = current();
    match w { Which::Fs if s.fs != 0 => s.fs = 0, Which::Gs if s.gs != 0 => s.gs = 0, _ => return }
    set_current(&s);
}

/// `sel` must have passed `loadable`. The kernel uses none of these registers: in
/// 64-bit mode ds and es do nothing, and the fs and gs bases are the user's.
fn load_sel(r: Reg, sel: u16) {
    unsafe {
        match r {
            Reg::Ds => core::arch::asm!("mov ds, {0:x}", in(reg) sel, options(nostack, preserves_flags)),
            Reg::Es => core::arch::asm!("mov es, {0:x}", in(reg) sel, options(nostack, preserves_flags)),
            Reg::Fs => core::arch::asm!("mov fs, {0:x}", in(reg) sel, options(nostack, preserves_flags)),
            Reg::Gs => core::arch::asm!("mov gs, {0:x}", in(reg) sel, options(nostack, preserves_flags)),
        }
    }
}

/// The running task's segments, as they are now.
pub fn current() -> Segs { let tls = process::with_current(|p| p.segs.tls); Segs::read(tls) }

/// Replace the running task's segments.
pub fn set_current(new: &Segs) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let old = current();
        process::with_current(|p| p.segs.tls = new.tls);
        new.load(&old);
    });
}

// ---------------- descriptors ----------------

const PRESENT: u64 = 1 << 47;

/// A 32-bit, ring-3, read-write data descriptor for all 4 GiB from `base`.
fn flat(base: u32) -> u64 {
    UserDesc { entry: 0, base, limit: 0xf_ffff, flags: SEG_32BIT | LIMIT_IN_PAGES | USEABLE }.encode()
}

/// Linux's `struct user_desc`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct UserDesc { pub entry: u32, pub base: u32, pub limit: u32, pub flags: u32 }
const SEG_32BIT: u32 = 1;
const CONTENTS: u32 = 6;
const READ_ONLY: u32 = 8;
const LIMIT_IN_PAGES: u32 = 0x10;
const NOT_PRESENT: u32 = 0x20;
const USEABLE: u32 = 0x40;

impl UserDesc {
    /// Both ways of saying "clear this entry" (LDT_empty, LDT_zero).
    fn is_clear(&self) -> bool { self.base == 0 && self.limit == 0 && matches!(self.flags & 0x7f, 0 | 0x28) }

    /// Only 32-bit data segments (Linux's tls_desc_okay): a 16-bit stack segment would
    /// leak kernel stack bits through iret, and code segments have no business here.
    fn valid(&self) -> bool { self.flags & SEG_32BIT != 0 && self.flags & CONTENTS <= 2 && self.flags & NOT_PRESENT == 0 }

    fn encode(&self) -> u64 {
        let (b, l, f) = (self.base as u64, self.limit as u64, self.flags as u64);
        let ty = (f & READ_ONLY as u64 == 0) as u64 * 2 | (f >> 1 & 3) << 2 | 1; // | accessed
        (l & 0xffff) | (b & 0xff_ffff) << 16 | (ty | 0x10 | 3 << 5 | 0x80) << 40 | (l >> 16 & 0xf) << 48
            | (f >> 6 & 1) << 52 | 1 << 54 | (f >> 4 & 1) << 55 | (b >> 24) << 56
    }

    fn decode(entry: u32, d: u64) -> UserDesc {
        if d == 0 { return UserDesc { entry, flags: READ_ONLY | NOT_PRESENT, ..Default::default() }; }
        let bit = |n: u32| (d >> n & 1) as u32;
        UserDesc {
            entry,
            base: base_of(d),
            limit: (d & 0xffff) as u32 | ((d >> 48 & 0xf) as u32) << 16,
            flags: bit(54) | ((d >> 42 & 3) as u32) << 1 | (bit(41) ^ 1) << 3 | bit(55) << 4 | (bit(47) ^ 1) << 5 | bit(52) << 6,
        }
    }
}

fn slot(entry: u32) -> Result<usize, i64> {
    let i = entry.wrapping_sub(gdt::TLS_FIRST as u32) as usize;
    if i < gdt::TLS_ENTRIES { Ok(i) } else { Err(EINVAL) }
}

/// set_thread_area(struct user_desc *): entry -1 asks for a free one, and gets its number.
pub fn sys_set_thread_area(ptr: u64) -> SysResult {
    let mut d: UserDesc = read_user(ptr)?;
    if !d.is_clear() && !d.valid() { return Err(EINVAL); }
    let mut s = current();
    if d.entry == u32::MAX {
        let free = s.tls.iter().position(|&e| e == 0).ok_or(ESRCH)?;
        d.entry = gdt::TLS_FIRST as u32 + free as u32;
        write_user(ptr, d.entry)?;
    }
    s.tls[slot(d.entry)?] = if d.is_clear() { 0 } else { d.encode() };
    set_current(&s);
    Ok(0)
}

pub fn sys_get_thread_area(ptr: u64) -> SysResult {
    let entry: u32 = read_user(ptr)?;
    let d = current().tls[slot(entry)?];
    write_user(ptr, UserDesc::decode(entry, d))?;
    Ok(0)
}

/// clone(CLONE_SETTLS) with a `struct user_desc *`: `CloneArgs::tls_desc`.
pub fn clone_tls(ptr: u64) -> Result<(usize, u64, u16), i64> {
    let d: UserDesc = read_user(ptr)?;
    if !d.valid() { return Err(EINVAL); }
    Ok((slot(d.entry)?, d.encode(), 0))
}

/// The Kellos ABI's thread pointers are plain addresses: slot 0 is %gs's, slot 1 %fs's.
pub const KELLOS_GS: usize = 0;
pub const KELLOS_FS: usize = 1;
pub fn kellos_tls(base: u32) -> u64 { flat(base) }
/// The base a descriptor has.
pub fn base_of(d: u64) -> u32 { (d >> 16 & 0xff_ffff) as u32 | ((d >> 56) as u32) << 24 }
pub fn tls_selector(slot: usize) -> u16 { (gdt::TLS_FIRST + slot as u16) << 3 | 3 }

#[test_case]
fn user_desc_round_trip() {
    let d = UserDesc { entry: 12, base: 0xf7d1_2340, limit: 0xf_ffff, flags: 0x51 };
    assert!(d.valid() && !d.is_clear());
    // What Linux's fill_ldt makes of glibc's TLS descriptor (with the accessed bit).
    assert_eq!(d.encode(), 0xf7df_f3d1_2340_ffff);
    let r = UserDesc::decode(12, d.encode());
    assert_eq!((r.base, r.limit, r.flags), (d.base, d.limit, d.flags));
}

#[test_case]
fn only_safe_selectors_load() {
    let tls = [kellos_tls(0x1000), 0, 0];
    for ok in [0, 3, gdt::USER_DS, gdt::USER_CS32, gdt::USER_CS, tls_selector(0)] { assert!(loadable(ok, &tls), "{:#x}", ok); }
    for bad in [0x10, 0x18, 0x40 | 3, 0x50 | 3, tls_selector(1), tls_selector(0) & !3, 0x7, 0xffff, 0x78 | 3] { assert!(!loadable(bad, &tls), "{:#x}", bad); }
}
