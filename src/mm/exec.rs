//! exec: build a new address space from an ELF file (and its dynamic linker).
//!
//! PT_LOAD segments are private file mappings of the executable (its page cache), so
//! running a program reads and copies only the pages it touches, and every process
//! running the same program shares the clean ones. The bss is anonymous memory, plus
//! the zeroed tail of the last file page (which therefore gets a private copy). A
//! segment whose file offset isn't congruent to its address modulo the page size (no
//! linker makes those) is copied into anonymous memory instead.
use super::fault::poke;
use super::*;
use crate::elf::{self, PF_W, PF_X};
use crate::vfs::File;

/// A loaded program; `abi` is its personality, from the main executable's branding
/// (never the interpreter's: see `crate::abi`).
pub struct Loaded { pub mm: MmRef, pub entry: u64, pub rsp: u64, pub abi: crate::abi::Abi }

impl Loaded {
    pub fn is32(&self) -> bool { self.mm.layout.compat }

    /// The registers the program starts with.
    pub fn frame(&self) -> crate::syscall::SyscallFrame {
        crate::syscall::SyscallFrame {
            rcx: self.entry, user_rsp: self.rsp,
            r11: 0x202, // RFLAGS: interrupts enabled
            cs: if self.is32() { crate::gdt::USER_CS32 as u64 } else { 0 },
            ss: crate::gdt::USER_DS as u64,
            ..Default::default()
        }
    }
}

/// Why exec failed: the errno execve returns, and a message for the kernel log.
#[derive(Debug, Clone, Copy)]
pub struct ExecError { pub errno: i64, pub msg: &'static str }

impl From<&'static str> for ExecError {
    fn from(msg: &'static str) -> Self { ExecError { errno: ENOEXEC, msg } }
}

impl core::fmt::Display for ExecError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result { f.write_str(self.msg) }
}

/// Where position-independent executables (ET_DYN) are loaded: above the static
/// programs (linked at 0x4040_0000), leaving their heap ~40 GiB to grow into before
/// the mmap area at MMAP_BASE (where the dynamic linker goes).
pub const ET_DYN_BASE: u64 = 0x5_5555_4000;

/// One ELF file mapped into the new address space.
struct Image { elf: elf::Elf, bias: u64, end: u64 }

/// The ids the new program is told about in its auxiliary vector (AT_UID ... AT_SECURE):
/// AT_SECURE makes the dynamic linker and libc ignore LD_PRELOAD and the like in a
/// set-user-ID program.
#[derive(Clone, Copy, Default)]
pub struct AuxIds { pub uid: u32, pub euid: u32, pub gid: u32, pub egid: u32, pub secure: bool }

/// Load the program open on `file` with arguments and environment. `path` is the name
/// it was run by (AT_EXECFN). A program with a PT_INTERP header is started through
/// its interpreter (the dynamic linker), loaded in the mmap area, which then loads the
/// program's shared libraries itself.
pub fn load(file: &FileRef, path: &str, argv: &[String], envp: &[String], ids: &AuxIds) -> Result<Loaded, ExecError> {
    let e = read_headers(file)?;
    let is32 = e.is32;
    let mm = Mm::new(if is32 { &LAYOUT_32 } else { &LAYOUT_64 }).map_err(|_| "out of memory")?;
    let layout = mm.layout;
    let abi = crate::abi::brand(&e, |off, buf| read_full(file, buf, off))?;
    let interp_path = match e.interp() {
        Some(h) => {
            if h.filesz < 2 || h.filesz > 4096 { return Err("bad PT_INTERP".into()); }
            let mut b = alloc::vec![0u8; h.filesz as usize];
            read_full(file, &mut b, h.offset).map_err(|_| "cannot read the program")?;
            let len = b.iter().position(|&c| c == 0).ok_or("PT_INTERP not NUL-terminated")?;
            b.truncate(len);
            Some(String::from_utf8(b).map_err(|_| "PT_INTERP not UTF-8")?)
        }
        None => None,
    };
    let base = if e.is_dyn() { layout.dyn_base } else { 0 };
    let main = map_image(&mm, file, e, base)?;
    let interp = match &interp_path {
        Some(p) => {
            let (f, _) = crate::vfs::syscalls::open_executable(p)
                .map_err(|errno| ExecError { errno: if errno == ENOENT { ENOENT } else { ELIBBAD }, msg: "cannot open the program interpreter" })?;
            let ie = read_headers(&f).map_err(|e| ExecError { errno: ELIBBAD, msg: e.msg })?;
            if ie.is32 != is32 { return Err(ExecError { errno: ELIBBAD, msg: "the interpreter is for another word size" }); }
            if ie.interp().is_some() { return Err(ExecError { errno: ELIBBAD, msg: "the interpreter has an interpreter" }); }
            // Load it wherever there's room in the mmap area, like an mmap(NULL, ...).
            let base = if ie.is_dyn() {
                let (lo, hi) = ie.span().ok_or("interpreter has no segments")?;
                let at = layout.find(&mm.vm.lock(), hi - lo).ok_or("out of address space")?;
                at - lo
            } else { 0 };
            Some(map_image(&mm, &f, ie, base).map_err(|e| ExecError { errno: ELIBBAD, msg: e.msg })?)
        }
        None => None,
    };
    let brk = page_up(main.end);
    {
        let mut vm = mm.vm.lock();
        vm.brk_start = brk;
        vm.brk = brk;
        // Big enough for the arguments and environment (up to ARG_MAX), with room above
        // them for the program to start in.
        let size = STACK_INITIAL.max((arg_bytes(path, argv, envp, 8) as u64 + 64 * 1024).next_multiple_of(4096));
        let mut stack = Vma::new(layout.stack_top - size, layout.stack_top, VM_READ | VM_WRITE | VM_MAYALL | VM_GROWSDOWN | VM_STACK);
        stack.flags &= !VM_EXEC;
        let dead = vm.remove_range(stack.start, stack.end);
        vm.insert(stack);
        mm.update_total(&vm);
        drop(vm);
        drop(dead);
    }
    let entry = match &interp { Some(i) => i.elf.entry + i.bias, None => main.elf.entry + main.bias };
    if is32 { crate::compat::signal::map_trampoline(&mm).map_err(|_| "out of memory")?; }
    let rsp = build_stack(&mm, &main, interp.as_ref(), path, argv, envp, ids)?;
    Ok(Loaded { mm, entry, rsp, abi })
}

/// Read and check the ELF header and program headers of `file`.
fn read_headers(file: &FileRef) -> Result<elf::Elf, ExecError> {
    let size = file.inode.size();
    let mut hdr = alloc::vec![0u8; size.min(PAGE) as usize];
    read_full(file, &mut hdr, 0).map_err(|_| "cannot read the program")?;
    // Program headers past the first page (very unusual): read up to their end.
    let phend = elf::header_end(&hdr).unwrap_or(0);
    if phend > hdr.len() as u64 && phend <= size && phend <= 64 * 1024 {
        hdr.resize(phend as usize, 0);
        read_full(file, &mut hdr, 0).map_err(|_| "cannot read the program")?;
    }
    Ok(elf::parse_header(&hdr, size)?)
}

/// Map the PT_LOAD segments of `e` (the file open on `file`) at `bias` + their addresses.
fn map_image(mm: &Mm, file: &FileRef, e: elf::Elf, bias: u64) -> Result<Image, ExecError> {
    let entry = e.entry.checked_add(bias).ok_or("entry point outside user space")?;
    if !(USER_START..mm.layout.end).contains(&entry) { return Err("entry point outside user space".into()); }
    let mut top = 0u64;
    for h in e.loads() {
        if h.memsz == 0 { continue; }
        let start = h.vaddr.checked_add(bias).ok_or("segment overflows")?;
        let end = start.checked_add(h.memsz).ok_or("segment overflows")?;
        if start < USER_START || end > mm.layout.mmap_top {
            return Err("segment outside user space (link at 0x4040_0000 or build PIE)".into());
        }
        let mut h = *h;
        h.vaddr = start;
        map_segment(mm, file, &h)?;
        top = top.max(end);
    }
    Ok(Image { elf: e, bias, end: top })
}

fn read_full(f: &File, buf: &mut [u8], off: u64) -> Result<(), i64> {
    let mut done = 0;
    while done < buf.len() {
        let n = f.pread(&mut buf[done..], off + done as u64)?;
        if n == 0 { return Err(EIO); }
        done += n;
    }
    Ok(())
}

fn vm_flags(elf_flags: u32) -> u32 {
    let mut f = VM_READ | VM_MAYALL;
    if elf_flags & PF_W != 0 { f |= VM_WRITE; }
    if elf_flags & PF_X != 0 { f |= VM_EXEC; }
    f
}

fn insert(mm: &Mm, v: Vma) {
    let mut vm = mm.vm.lock();
    // Later segments win where they overlap (like Linux's MAP_FIXED).
    let dead = vm.remove_range(v.start, v.end);
    mm.zap(v.start, v.end);
    vm.insert(v);
    drop(vm);
    drop(dead);
}

fn map_segment(mm: &Mm, file: &FileRef, h: &elf::ProgramHeader) -> Result<(), &'static str> {
    // h.vaddr is the final (biased) address; h.offset the file offset.
    let flags = vm_flags(h.flags);
    let start = page_down(h.vaddr);
    let file_end = h.vaddr + h.filesz;
    let mem_end = page_up(h.vaddr + h.memsz);
    let mapping = file.inode.mapping.clone();
    let congruent = h.vaddr % PAGE == h.offset % PAGE;
    if let (true, Some(mapping)) = (congruent, mapping) {
        let fpage_end = page_up(file_end);
        if h.filesz > 0 {
            let mut v = Vma::new(start, fpage_end, flags);
            v.file = Some(file.clone());
            v.mapping = Some(mapping);
            v.pgoff = page_down(h.offset) / PAGE;
            insert(mm, v);
            // The rest of the last file page belongs to the bss: zero it (this makes a
            // private copy of that page).
            if h.memsz > h.filesz && file_end % PAGE != 0 {
                let zeros = alloc::vec![0u8; (fpage_end - file_end) as usize];
                poke(mm, file_end, &zeros).map_err(|_| "out of memory")?;
            }
        }
        let anon_start = if h.filesz > 0 { fpage_end } else { start };
        if mem_end > anon_start { insert(mm, Vma::new(anon_start, mem_end, flags)); }
    } else {
        insert(mm, Vma::new(start, mem_end, flags));
        let mut buf = alloc::vec![0u8; h.filesz.min(1 << 20) as usize];
        let mut done = 0;
        while done < h.filesz {
            let n = (h.filesz - done).min(buf.len() as u64) as usize;
            read_full(file, &mut buf[..n], h.offset + done).map_err(|_| "cannot read the program")?;
            poke(mm, h.vaddr + done, &buf[..n]).map_err(|_| "out of memory")?;
            done += n as u64;
        }
    }
    Ok(())
}

/// What the strings of argv and envp, their pointers and the path take on the stack.
fn arg_bytes(path: &str, argv: &[String], envp: &[String], ptr_size: usize) -> usize {
    argv.iter().chain(envp).map(|s| s.len() + 1 + ptr_size).sum::<usize>() + path.len() + 1
}

/// System V / Linux process entry stack:
/// (in words of the program's size)
///   rsp -> argc, argv[], NULL, envp[], NULL, auxv pairs..., AT_NULL
fn build_stack(mm: &Mm, main: &Image, interp: Option<&Image>, path: &str, argv: &[String], envp: &[String], ids: &AuxIds) -> Result<u64, ExecError> {
    let is32 = mm.layout.compat;
    // As execve counts it (syscall::read_str_array), plus the path: a script's
    // interpreter gets more arguments than its caller passed.
    if arg_bytes(path, argv, envp, if is32 { 4 } else { 8 }) > crate::syscall::ARG_MAX + path.len() + 1 {
        return Err(ExecError { errno: E2BIG, msg: "arguments too large" });
    }
    let mut sp = mm.layout.stack_top;
    let mut push = |bytes: &[u8]| -> Result<u64, &'static str> {
        sp -= bytes.len() as u64;
        poke(mm, sp, bytes).map_err(|_| "out of memory for the stack")?;
        Ok(sp)
    };
    let push_str = |s: &str, push: &mut dyn FnMut(&[u8]) -> Result<u64, &'static str>| -> Result<u64, &'static str> {
        push(&[0])?;
        push(s.as_bytes())
    };
    let execfn = push_str(path, &mut push)?;
    let mut argv_ptrs = Vec::new();
    for a in argv { argv_ptrs.push(push_str(a, &mut push)?); }
    let mut envp_ptrs = Vec::new();
    for v in envp { envp_ptrs.push(push_str(v, &mut push)?); }
    let platform = push_str(if is32 { "i686" } else { "x86_64" }, &mut push)?;
    let mut rnd = [0u8; 16];
    for c in rnd.chunks_mut(8) { c.copy_from_slice(&crate::syscall::rand_u64().to_le_bytes()); }
    let random = push(&rnd)?;

    let e = &main.elf;
    // CPUID.1:EDX, what Linux reports as AT_HWCAP on x86.
    let hwcap = core::arch::x86_64::__cpuid(1).edx as u64;
    let mut words: Vec<u64> = alloc::vec![argv.len() as u64];
    words.extend(&argv_ptrs);
    words.push(0);
    words.extend(&envp_ptrs);
    words.push(0);
    words.extend([
        3, e.phdr_vaddr().and_then(|a| a.checked_add(main.bias)).unwrap_or(0), // AT_PHDR
        4, e.phentsize as u64,          // AT_PHENT
        5, e.phnum as u64,              // AT_PHNUM
        6, 4096,                        // AT_PAGESZ
        7, interp.map_or(0, |i| i.bias), // AT_BASE: where the interpreter is
        8, 0,                           // AT_FLAGS
        9, e.entry + main.bias,         // AT_ENTRY: the program's own entry point
        16, hwcap,                      // AT_HWCAP
        17, 100,                        // AT_CLKTCK
        26, 0,                          // AT_HWCAP2
        11, ids.uid as u64, 12, ids.euid as u64, 13, ids.gid as u64, 14, ids.egid as u64, // AT_UID, AT_EUID, AT_GID, AT_EGID
        23, ids.secure as u64,          // AT_SECURE
        25, random,                     // AT_RANDOM
        31, execfn,                     // AT_EXECFN
        15, platform,                   // AT_PLATFORM
        0, 0,                           // AT_NULL
    ]);
    let bytes: Vec<u8> = if is32 { words.iter().flat_map(|&w| (w as u32).to_le_bytes()).collect() }
                         else { words.iter().flat_map(|w| w.to_le_bytes()).collect() };
    let sp = (random & !0xF) - (bytes.len() as u64).next_multiple_of(16); // argc is 16-byte aligned
    poke(mm, sp, &bytes).map_err(|_| "out of memory for the stack")?;
    Ok(sp)
}
