//! Minimal ELF64 parser: just enough to load x86_64 executables (static, PIE and
//! dynamically linked) and their program interpreter (the dynamic linker).
use alloc::vec::Vec;

pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;
pub const PT_LOAD: u32 = 1;
pub const PT_INTERP: u32 = 3;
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

/// Where the program header table ends (to know how much of the file `parse_header`
/// needs), if `d` starts with an ELF header.
pub fn header_end(d: &[u8]) -> Option<u64> {
    if d.get(0..4) != Some(b"\x7fELF") { return None; }
    let phoff = u64_at(d, 0x20).ok()?;
    let n = u16_at(d, 0x38).ok()? as u64;
    phoff.checked_add(n * 56)
}

/// Parse the ELF header and program headers in `d` (the start of a file of
/// `file_size` bytes: segments are checked against that).
pub fn parse_header(d: &[u8], file_size: u64) -> Result<Elf, &'static str> {
    if d.get(0..4) != Some(b"\x7fELF") { return Err("not an ELF file"); }
    if d.len() < 64 { return Err("truncated ELF"); }
    if d[4] != 2 { return Err("not a 64-bit ELF"); }
    if d[5] != 1 { return Err("not little-endian"); }
    let kind = u16_at(d, 0x10)?;
    if kind != ET_EXEC && kind != ET_DYN { return Err("not an executable or shared object"); }
    if u16_at(d, 0x12)? != 0x3E { return Err("not an x86_64 binary"); }

    let entry = u64_at(d, 0x18)?;
    let phoff = u64_at(d, 0x20)?;
    let phentsize = u16_at(d, 0x36)?;
    let phnum = u16_at(d, 0x38)?;
    if phentsize != 56 { return Err("unexpected program header size"); }

    // The whole table must be in `d`: then every offset below is in range (a huge
    // e_phoff from the file must not overflow the arithmetic).
    let table_end = phoff.checked_add(phnum as u64 * 56).ok_or("truncated ELF")?;
    if table_end > d.len() as u64 { return Err("truncated ELF"); }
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
        if h.kind == PT_LOAD || h.kind == PT_INTERP {
            if h.filesz > h.memsz { return Err("segment filesz > memsz"); }
            if h.offset.checked_add(h.filesz).is_none_or(|end| end > file_size) {
                return Err("segment data outside file");
            }
        }
        headers.push(h);
    }
    Ok(Elf { kind, entry, phoff, phentsize, phnum, headers })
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
