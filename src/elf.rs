//! Minimal ELF parser: just enough to load x86_64 and i386 (ELF32) executables (static,
//! PIE and dynamically linked) and their program interpreter (the dynamic linker).
use alloc::vec::Vec;

pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;
pub const PT_LOAD: u32 = 1;
pub const PT_INTERP: u32 = 3;
pub const PT_NOTE: u32 = 4;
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
    pub align: u64,
}

pub struct Elf {
    /// ELFCLASS32, EM_386.
    pub is32: bool,
    /// ET_EXEC (fixed addresses) or ET_DYN (position independent: loaded at a bias).
    pub kind: u16,
    pub entry: u64,
    pub phoff: u64,
    pub phentsize: u16,
    pub phnum: u16,
    pub headers: Vec<ProgramHeader>,
}

fn u16_at(d: &[u8], o: usize) -> Result<u16, &'static str> {
    d.get(o..o.checked_add(2).ok_or("truncated ELF")?).map(|b| u16::from_le_bytes([b[0], b[1]])).ok_or("truncated ELF")
}
fn u32_at(d: &[u8], o: usize) -> Result<u32, &'static str> {
    d.get(o..o.checked_add(4).ok_or("truncated ELF")?).map(|b| u32::from_le_bytes(b.try_into().unwrap())).ok_or("truncated ELF")
}
fn u64_at(d: &[u8], o: usize) -> Result<u64, &'static str> {
    d.get(o..o.checked_add(8).ok_or("truncated ELF")?).map(|b| u64::from_le_bytes(b.try_into().unwrap())).ok_or("truncated ELF")
}

/// Parse a whole ELF image.
pub fn parse(d: &[u8]) -> Result<Elf, &'static str> { parse_header(d, d.len() as u64) }

/// The class's header layout: (header size, e_phoff, e_phentsize's offset, the size a
/// program header must have). e_phnum follows e_phentsize.
fn class(d: &[u8]) -> Option<(bool, usize, u64, usize, u64)> {
    match d.get(4)? {
        1 => Some((true, 52, u32_at(d, 0x1c).ok()? as u64, 0x2a, 32)),
        2 => Some((false, 64, u64_at(d, 0x20).ok()?, 0x36, 56)),
        _ => None,
    }
}

/// Where the program header table ends (to know how much of the file `parse_header`
/// needs), if `d` starts with an ELF header.
pub fn header_end(d: &[u8]) -> Option<u64> {
    if d.get(0..4) != Some(b"\x7fELF") { return None; }
    let (_, _, phoff, at, size) = class(d)?;
    let n = u16_at(d, at + 2).ok()? as u64;
    phoff.checked_add(n * size)
}

/// Parse the ELF header and program headers in `d` (the start of a file of
/// `file_size` bytes: segments are checked against that).
pub fn parse_header(d: &[u8], file_size: u64) -> Result<Elf, &'static str> {
    if d.get(0..4) != Some(b"\x7fELF") { return Err("not an ELF file"); }
    if d.len() < 52 { return Err("truncated ELF"); }
    if d[4] != 1 && d[4] != 2 { return Err("neither a 32-bit nor a 64-bit ELF"); }
    let (is32, hdr_size, phoff, ph_at, ph_size) = class(d).ok_or("truncated ELF")?;
    if d.len() < hdr_size { return Err("truncated ELF"); }
    if d[5] != 1 { return Err("not little-endian"); }
    let kind = u16_at(d, 0x10)?;
    if kind != ET_EXEC && kind != ET_DYN { return Err("not an executable or shared object"); }
    if u16_at(d, 0x12)? != if is32 { 3 } else { 0x3E } { return Err("not an x86 binary"); }

    let entry = if is32 { u32_at(d, 0x18)? as u64 } else { u64_at(d, 0x18)? };
    let phentsize = u16_at(d, ph_at)?;
    let phnum = u16_at(d, ph_at + 2)?;
    if phentsize as u64 != ph_size { return Err("unexpected program header size"); }

    // The whole table must be in `d`: then every offset below is in range (a huge
    // e_phoff from the file must not overflow the arithmetic).
    let table_end = phoff.checked_add(phnum as u64 * ph_size).ok_or("truncated ELF")?;
    if table_end > d.len() as u64 { return Err("truncated ELF"); }
    let mut headers = Vec::new();
    for i in 0..phnum as usize {
        let o = phoff as usize + i * ph_size as usize;
        let h = if is32 {
            let w = |n: usize| u32_at(d, o + 4 * n);
            ProgramHeader {
                kind: w(0)?, offset: w(1)? as u64, vaddr: w(2)? as u64, filesz: w(4)? as u64, memsz: w(5)? as u64,
                flags: w(6)?, align: w(7)? as u64,
            }
        } else {
            ProgramHeader {
                kind: u32_at(d, o)?,
                flags: u32_at(d, o + 4)?,
                offset: u64_at(d, o + 8)?,
                vaddr: u64_at(d, o + 0x10)?,
                filesz: u64_at(d, o + 0x20)?,
                memsz: u64_at(d, o + 0x28)?,
                align: u64_at(d, o + 0x30)?,
            }
        };
        if h.kind == PT_LOAD || h.kind == PT_INTERP {
            if h.filesz > h.memsz { return Err("segment filesz > memsz"); }
            if h.offset.checked_add(h.filesz).is_none_or(|end| end > file_size) {
                return Err("segment data outside file");
            }
        }
        headers.push(h);
    }
    Ok(Elf { is32, kind, entry, phoff, phentsize, phnum, headers })
}

impl Elf {
    pub fn loads(&self) -> impl Iterator<Item = &ProgramHeader> {
        self.headers.iter().filter(|h| h.kind == PT_LOAD)
    }

    pub fn is_dyn(&self) -> bool { self.kind == ET_DYN }

    /// The PT_INTERP header (file offset and size of the interpreter's path), if any.
    pub fn interp(&self) -> Option<&ProgramHeader> {
        self.headers.iter().find(|h| h.kind == PT_INTERP)
    }

    /// The page-aligned address range the PT_LOAD segments span (before any bias).
    pub fn span(&self) -> Option<(u64, u64)> {
        let lo = self.loads().filter(|h| h.memsz > 0).map(|h| h.vaddr & !0xFFF).min()?;
        let hi = self.loads().filter(|h| h.memsz > 0).map(|h| h.vaddr.saturating_add(h.memsz)).max()?;
        Some((lo, hi.checked_add(0xFFF)? & !0xFFF))
    }

    /// Where the program headers end up in memory (for the AT_PHDR aux vector entry).
    pub fn phdr_vaddr(&self) -> Option<u64> {
        if let Some(h) = self.headers.iter().find(|h| h.kind == PT_PHDR) { return Some(h.vaddr); }
        self.loads()
            .find(|h| h.offset <= self.phoff && h.offset.checked_add(h.filesz).is_some_and(|end| self.phoff < end))
            .and_then(|h| h.vaddr.checked_add(self.phoff - h.offset))
    }
}

/// One ELF note (`Elf64_Nhdr` and what follows it).
pub struct Note<'a> {
    /// The name, with its NUL (`namesz` bytes).
    pub name: &'a [u8],
    pub kind: u32,
    pub desc: &'a [u8],
}

/// The notes in `d`, the contents of a PT_NOTE segment whose name and descriptor
/// fields are padded to `align` (4, or 8 for some GNU notes). Stops at the first
/// malformed one.
pub fn notes(d: &[u8], align: usize) -> impl Iterator<Item = Note<'_>> {
    let up = move |x: usize| x.checked_add(align - 1).map(|v| v & !(align - 1));
    let mut off = 0usize;
    core::iter::from_fn(move || {
        let namesz = u32_at(d, off).ok()? as usize;
        let descsz = u32_at(d, off + 4).ok()? as usize;
        let kind = u32_at(d, off + 8).ok()?;
        let name_at = off + 12;
        let desc_at = up(name_at.checked_add(namesz)?)?;
        let end = up(desc_at.checked_add(descsz)?)?;
        let name = d.get(name_at..name_at + namesz)?;
        let desc = d.get(desc_at..desc_at + descsz)?;
        off = end;
        Some(Note { name, kind, desc })
    })
}
