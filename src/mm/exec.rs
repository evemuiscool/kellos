//! exec: build a new address space from an ELF file.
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

pub struct Loaded { pub mm: MmRef, pub entry: u64, pub rsp: u64 }

/// Load the program open on `file` with arguments and environment.
pub fn load(file: &FileRef, argv: &[String], envp: &[String]) -> Result<Loaded, &'static str> {
    let size = file.inode.size();
    let mut hdr = alloc::vec![0u8; size.min(PAGE) as usize];
    read_full(file, &mut hdr, 0).map_err(|_| "cannot read the program")?;
    // Program headers past the first page (very unusual): read up to their end.
    let phend = elf::header_end(&hdr).unwrap_or(0);
    if phend > hdr.len() as u64 && phend <= size && phend <= 64 * 1024 {
        hdr.resize(phend as usize, 0);
        read_full(file, &mut hdr, 0).map_err(|_| "cannot read the program")?;
    }
    let e = elf::parse_header(&hdr, size)?;
    if !(USER_START..USER_END).contains(&e.entry) { return Err("entry point outside user space"); }
    let mm = Mm::new().map_err(|_| "out of memory")?;
    let mut top = 0u64;
    for h in e.loads() {
        if h.memsz == 0 { continue; }
        let end = h.vaddr.checked_add(h.memsz).ok_or("segment overflows")?;
        if h.vaddr < USER_START || end > STACK_TOP - STACK_GAP { return Err("segment outside user space (link at 0x4040_0000)"); }
        map_segment(&mm, file, h)?;
        top = top.max(end);
    }
    let brk = page_up(top);
    {
        let mut vm = mm.vm.lock();
        vm.brk_start = brk;
        vm.brk = brk;
        let mut stack = Vma::new(STACK_TOP - STACK_INITIAL, STACK_TOP, VM_READ | VM_WRITE | VM_MAYALL | VM_GROWSDOWN | VM_STACK);
        stack.flags &= !VM_EXEC;
        let dead = vm.remove_range(stack.start, stack.end);
        vm.insert(stack);
        mm.update_total(&vm);
        drop(vm);
        drop(dead);
    }
    let rsp = build_stack(&mm, &e, argv, envp)?;
    Ok(Loaded { mm, entry: e.entry, rsp })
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

/// System V / Linux process entry stack:
///   rsp -> argc, argv[], NULL, envp[], NULL, auxv pairs..., AT_NULL
fn build_stack(mm: &Mm, e: &elf::Elf, argv: &[String], envp: &[String]) -> Result<u64, &'static str> {
    if argv.len() + envp.len() > 512 { return Err("too many arguments"); }
    let total: usize = argv.iter().chain(envp).map(|s| s.len() + 1).sum();
    if total as u64 > STACK_INITIAL / 2 { return Err("arguments too large"); }
    let mut sp = STACK_TOP;
    let mut push = |bytes: &[u8]| -> Result<u64, &'static str> {
        sp -= bytes.len() as u64;
        poke(mm, sp, bytes).map_err(|_| "out of memory for the stack")?;
        Ok(sp)
    };
    let push_str = |s: &str, push: &mut dyn FnMut(&[u8]) -> Result<u64, &'static str>| -> Result<u64, &'static str> {
        push(&[0])?;
        push(s.as_bytes())
    };
    let mut argv_ptrs = Vec::new();
    for a in argv { argv_ptrs.push(push_str(a, &mut push)?); }
    let mut envp_ptrs = Vec::new();
    for v in envp { envp_ptrs.push(push_str(v, &mut push)?); }
    let platform = push_str("x86_64", &mut push)?;
    let mut rnd = [0u8; 16];
    for c in rnd.chunks_mut(8) { c.copy_from_slice(&crate::syscall::rand_u64().to_le_bytes()); }
    let random = push(&rnd)?;

    let mut words: Vec<u64> = alloc::vec![argv.len() as u64];
    words.extend(&argv_ptrs);
    words.push(0);
    words.extend(&envp_ptrs);
    words.push(0);
    words.extend([
        3, e.phdr_vaddr().unwrap_or(0), // AT_PHDR
        4, e.phentsize as u64,          // AT_PHENT
        5, e.phnum as u64,              // AT_PHNUM
        6, 4096,                        // AT_PAGESZ
        9, e.entry,                     // AT_ENTRY
        11, 0, 12, 0, 13, 0, 14, 0,     // AT_UID, AT_EUID, AT_GID, AT_EGID
        23, 0,                          // AT_SECURE
        25, random,                     // AT_RANDOM
        15, platform,                   // AT_PLATFORM
        0, 0,                           // AT_NULL
    ]);
    let mut sp = random & !0xF;
    if words.len() % 2 == 1 { sp -= 8; }
    sp -= words.len() as u64 * 8;
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    poke(mm, sp, &bytes).map_err(|_| "out of memory for the stack")?;
    Ok(sp)
}
