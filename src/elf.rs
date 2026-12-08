//! Minimal ELF64 parser: just enough to load static x86_64 executables.
use alloc::vec::Vec;

pub const PT_LOAD: u32 = 1;
pub const PT_PHDR: u32 = 6;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;

#[derive(Debug, Clone, Copy)]
pub struct ProgramHeader {
    pub kind: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
}

pub struct Elf {
    pub entry: u64,
    pub phoff: u64,
    pub phentsize: u16,
    pub phnum: u16,
    pub headers: Vec<ProgramHeader>,
}

fn u16_at(d: &[u8], o: usize) -> Result<u16, &'static str> {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).ok_or("truncated ELF")
}
fn u32_at(d: &[u8], o: usize) -> Result<u32, &'static str> {
    d.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).ok_or("truncated ELF")
}
fn u64_at(d: &[u8], o: usize) -> Result<u64, &'static str> {
    d.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).ok_or("truncated ELF")
}

pub fn parse(d: &[u8]) -> Result<Elf, &'static str> {
    if d.get(0..4) != Some(b"\x7fELF") { return Err("not an ELF file"); }
    if d[4] != 2 { return Err("not a 64-bit ELF"); }
    if d[5] != 1 { return Err("not little-endian"); }
    if u16_at(d, 0x10)? != 2 { return Err("not a static executable (ET_EXEC); PIE/shared not supported"); }
    if u16_at(d, 0x12)? != 0x3E { return Err("not an x86_64 binary"); }

    let entry = u64_at(d, 0x18)?;
    let phoff = u64_at(d, 0x20)?;
    let phentsize = u16_at(d, 0x36)?;
    let phnum = u16_at(d, 0x38)?;
    if phentsize != 56 { return Err("unexpected program header size"); }

    let mut headers = Vec::new();
    for i in 0..phnum as usize {
        let o = phoff as usize + i * 56;
        let h = ProgramHeader {
            kind: u32_at(d, o)?,
            flags: u32_at(d, o + 4)?,
            offset: u64_at(d, o + 8)?,
            vaddr: u64_at(d, o + 0x10)?,
            filesz: u64_at(d, o + 0x20)?,
            memsz: u64_at(d, o + 0x28)?,
        };
        if h.kind == PT_LOAD {
            if h.filesz > h.memsz { return Err("segment filesz > memsz"); }
            if h.offset.checked_add(h.filesz).is_none_or(|end| end > d.len() as u64) {
                return Err("segment data outside file");
            }
        }
        headers.push(h);
    }
    Ok(Elf { entry, phoff, phentsize, phnum, headers })
}

impl Elf {
    pub fn loads(&self) -> impl Iterator<Item = &ProgramHeader> {
        self.headers.iter().filter(|h| h.kind == PT_LOAD)
    }

    /// Where the program headers end up in memory (for the AT_PHDR aux vector entry).
    pub fn phdr_vaddr(&self) -> Option<u64> {
        if let Some(h) = self.headers.iter().find(|h| h.kind == PT_PHDR) { return Some(h.vaddr); }
        self.loads()
            .find(|h| h.offset <= self.phoff && self.phoff < h.offset + h.filesz)
            .map(|h| h.vaddr + (self.phoff - h.offset))
    }
}
