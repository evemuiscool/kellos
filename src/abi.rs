//! ABI personalities: which system call interface a process speaks.
//!
//! Like FreeBSD's ELF branding (the Linuxulator), each process has an [`Abi`], chosen
//! at execve from its main executable and inherited by fork/clone:
//!
//! - [`Abi::Linux`]: unbranded binaries, i.e. every ordinary Linux program (BusyBox,
//!   bash, musl and glibc programs, Python, Firefox). The Linux x86_64 syscall ABI.
//! - [`Abi::Kellos`]: binaries carrying a Kellos ABI note (see docs/abi.md for the
//!   format, the public contract). For now its syscall table maps every number to the
//!   same handler Linux's does; it is a separate path so it can diverge later.
//!
//! The syscall entry reads the running task's ABI from its per-CPU slot
//! (`PerCpu::abi`, set on every context switch and by execve), so the Linux path pays
//! one load and one branch.
use crate::elf;

/// A process's system call personality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Abi {
    #[default]
    Linux = 0,
    Kellos = 1,
}

impl Abi {
    /// The name /proc/<pid>/status shows (`Abi:` line).
    pub fn name(self) -> &'static str {
        match self { Abi::Linux => "linux", Abi::Kellos => "kellos" }
    }
    pub fn from_u8(v: u8) -> Abi { if v == Abi::Kellos as u8 { Abi::Kellos } else { Abi::Linux } }
}

/// The ABI of the task running on this CPU (what the syscall entry dispatches on).
#[inline]
pub fn current() -> Abi {
    Abi::from_u8(crate::sync::percpu::this_cpu().abi.load(core::sync::atomic::Ordering::Relaxed))
}

/// Note name (with its NUL, `namesz` = 7) of Kellos notes.
pub const NOTE_NAME: &[u8] = b"Kellos\0";
/// Note type: the ABI the binary was built for. `desc` is a u32, the ABI version.
pub const NT_KELLOS_ABI: u32 = 1;
/// The Kellos ABI versions this kernel runs.
pub const KELLOS_ABI_VERSION: u32 = 1;

/// Most note bytes read per PT_NOTE segment, and segments looked at.
const MAX_NOTE_BYTES: u64 = 4096;
const MAX_NOTE_SEGMENTS: usize = 8;

/// Why a branded binary was refused.
pub const ERR_VERSION: &str = "unsupported Kellos ABI version";

/// Look for a Kellos ABI note in the PT_NOTE segments of `e`, reading them with
/// `read(offset, buf)`. No note: Linux. A Kellos note with an ABI version this kernel
/// doesn't know (or a malformed one) is an error: such a program must not run with
/// the wrong system call numbers.
pub fn brand(e: &elf::Elf, mut read: impl FnMut(u64, &mut [u8]) -> Result<(), i64>) -> Result<Abi, &'static str> {
    for h in e.headers.iter().filter(|h| h.kind == elf::PT_NOTE).take(MAX_NOTE_SEGMENTS) {
        let len = h.filesz.min(MAX_NOTE_BYTES) as usize;
        if len < 12 { continue; }
        let mut buf = alloc::vec![0u8; len];
        if read(h.offset, &mut buf).is_err() { continue; } // a note outside the file: not ours
        let align = if h.align == 8 { 8 } else { 4 };
        for n in elf::notes(&buf, align) {
            if n.name != NOTE_NAME || n.kind != NT_KELLOS_ABI { continue; }
            let v = n.desc.get(..4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
            return match v {
                Some(KELLOS_ABI_VERSION) => Ok(Abi::Kellos),
                _ => Err(ERR_VERSION),
            };
        }
    }
    Ok(Abi::Linux)
}

/// The Kellos system call table.
pub mod kellos {
    /// No handler for this Kellos number.
    const NONE: u16 = u16::MAX;
    /// Kellos syscall numbers covered by the table.
    pub const NR_SYSCALLS: usize = 512;

    /// Kellos syscall number -> the (Linux-numbered) kernel handler that implements it.
    /// ABI version 1 is deliberately the identity: Kellos programs make exactly the
    /// calls Linux programs do. Later ABI versions renumber or add calls here without
    /// touching the Linux table.
    static TABLE: [u16; NR_SYSCALLS] = {
        let mut t = [NONE; NR_SYSCALLS];
        let mut i = 0;
        while i < NR_SYSCALLS { t[i] = i as u16; i += 1; }
        t
    };

    /// The handler for Kellos syscall `nr`, if it has one.
    #[inline]
    pub fn handler(nr: u64) -> Option<u64> {
        match TABLE.get(nr as usize) {
            Some(&h) if h != NONE => Some(h as u64),
            _ => None,
        }
    }
}
