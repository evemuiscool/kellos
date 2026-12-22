//! Kernel access to user memory that survives the memory going away underneath it.
//!
//! `check_user` faults a range in before the kernel touches it, but another thread of
//! the process can munmap (or mprotect) the range between the check and the access.
//! So every kernel load or store of user memory goes through the small assembly
//! routines here, each of whose faulting instructions has an entry in an exception
//! table. When the kernel takes a page fault it can't resolve, `fixup` looks the
//! faulting instruction up in the table and resumes at its fixup, which makes the
//! routine return failure (bytes not copied, or -EFAULT) instead of the kernel dying.
//!
//! Nothing else may dereference a user pointer.

use crate::process::{USER_END, USER_START};
use crate::syscall::errno::EFAULT;

core::arch::global_asm!(
    r#"
    .section .text.uaccess, "ax"

    # u64 uaccess_copy(dst: rdi, src: rsi, n: rdx) -> bytes not copied
    .global uaccess_copy
    .balign 16
uaccess_copy:
    mov rcx, rdx
uaccess_copy_insn:
    rep movsb                       # stops at a fault with rcx = bytes left
    xor eax, eax
    ret
uaccess_copy_fix:
    mov rax, rcx
    ret

    # u64 uaccess_zero(dst: rdi, n: rsi) -> bytes not zeroed
    .global uaccess_zero
    .balign 16
uaccess_zero:
    mov rcx, rsi
    xor eax, eax
uaccess_zero_insn:
    rep stosb
    ret
uaccess_zero_fix:
    mov rax, rcx
    ret

    # i64 uaccess_load32(ptr: rdi, out: *mut u32 rsi) -> 0, or -EFAULT
    .global uaccess_load32
    .balign 16
uaccess_load32:
uaccess_load32_insn:
    mov eax, dword ptr [rdi]
    mov dword ptr [rsi], eax
    xor eax, eax
    ret
uaccess_load32_fix:
    mov rax, -14
    ret

    # i64 uaccess_cmpxchg32(ptr: rdi, expected: esi, new: edx, old: *mut u32 rcx)
    #   -> 0, or -EFAULT; *old = the value found
    .global uaccess_cmpxchg32
    .balign 16
uaccess_cmpxchg32:
    mov eax, esi
uaccess_cmpxchg32_insn:
    lock cmpxchg dword ptr [rdi], edx
    mov dword ptr [rcx], eax
    xor eax, eax
    ret
uaccess_cmpxchg32_fix:
    mov rax, -14
    ret

    .section .rodata.uaccess_extable, "a"
    .balign 8
    .global uaccess_extable_start
uaccess_extable_start:
    .quad uaccess_copy_insn, uaccess_copy_fix
    .quad uaccess_zero_insn, uaccess_zero_fix
    .quad uaccess_load32_insn, uaccess_load32_fix
    .quad uaccess_cmpxchg32_insn, uaccess_cmpxchg32_fix
    .global uaccess_extable_end
uaccess_extable_end:
    .text
"#
);

extern "C" {
    fn uaccess_copy(dst: *mut u8, src: *const u8, n: u64) -> u64;
    fn uaccess_zero(dst: *mut u8, n: u64) -> u64;
    fn uaccess_load32(ptr: *const u32, out: *mut u32) -> i64;
    fn uaccess_cmpxchg32(ptr: *mut u32, expected: u32, new: u32, old: *mut u32) -> i64;
    static uaccess_extable_start: [u64; 0];
    static uaccess_extable_end: [u64; 0];
}

/// Faults resolved by a fixup (tests check the race really happens).
pub static FIXUPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Where to resume after a kernel page fault at `rip`, if `rip` is a user access.
pub fn fixup(rip: u64) -> Option<u64> {
    let (start, end) = unsafe { (uaccess_extable_start.as_ptr(), uaccess_extable_end.as_ptr()) };
    let n = (end as usize - start as usize) / 16;
    let table = unsafe { core::slice::from_raw_parts(start as *const [u64; 2], n) };
    let fix = table.iter().find(|e| e[0] == rip).map(|e| e[1]);
    if fix.is_some() { FIXUPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed); }
    fix
}

fn in_user(ptr: u64, len: u64) -> bool {
    ptr.checked_add(len).is_some_and(|end| ptr >= USER_START && end <= USER_END)
}

/// Copy `dst.len()` bytes from user address `src`. EFAULT if any of it can't be read
/// (what was read is in `dst`, the rest is zeroed).
pub fn copy_from_user(dst: &mut [u8], src: u64) -> Result<(), i64> {
    let n = dst.len() as u64;
    if n == 0 { return Ok(()); }
    if !in_user(src, n) { dst.fill(0); return Err(EFAULT); }
    let left = unsafe { uaccess_copy(dst.as_mut_ptr(), src as *const u8, n) };
    if left == 0 { return Ok(()); }
    let done = dst.len() - left as usize;
    dst[done..].fill(0);
    Err(EFAULT)
}

/// Copy `src` to user address `dst`. EFAULT if any of it can't be written.
pub fn copy_to_user(dst: u64, src: &[u8]) -> Result<(), i64> {
    let n = src.len() as u64;
    if n == 0 { return Ok(()); }
    if !in_user(dst, n) { return Err(EFAULT); }
    match unsafe { uaccess_copy(dst as *mut u8, src.as_ptr(), n) } { 0 => Ok(()), _ => Err(EFAULT) }
}

/// Copy between kernel addresses or user addresses (the C driver API's copy_*_user,
/// which also get kernel pointers): bytes not copied.
///
/// # Safety
/// Kernel addresses in the range must be valid.
pub unsafe fn copy_raw(dst: *mut u8, src: *const u8, n: u64) -> u64 {
    unsafe { uaccess_copy(dst, src, n) }
}

/// Zero `n` bytes at user address `dst`.
pub fn clear_user(dst: u64, n: u64) -> Result<(), i64> {
    if n == 0 { return Ok(()); }
    if !in_user(dst, n) { return Err(EFAULT); }
    match unsafe { uaccess_zero(dst as *mut u8, n) } { 0 => Ok(()), _ => Err(EFAULT) }
}

/// Zero bytes at a kernel or user address: bytes not zeroed.
///
/// # Safety
/// As for `copy_raw`.
pub unsafe fn clear_raw(dst: *mut u8, n: u64) -> u64 {
    unsafe { uaccess_zero(dst, n) }
}

/// Atomically: if the user word at `ptr` is `expected`, make it `new`. Returns the
/// value found (equal to `expected` when it was swapped).
pub fn cmpxchg_u32(ptr: u64, expected: u32, new: u32) -> Result<u32, i64> {
    if ptr % 4 != 0 { return Err(crate::syscall::errno::EINVAL); }
    if !in_user(ptr, 4) { return Err(EFAULT); }
    let mut old = 0u32;
    match unsafe { uaccess_cmpxchg32(ptr as *mut u32, expected, new, &mut old) } {
        0 => Ok(old),
        e => Err(-e),
    }
}

/// Atomically replace the user word at `ptr` with `f(old)`; returns `old`.
pub fn update_u32(ptr: u64, f: impl Fn(u32) -> u32) -> Result<u32, i64> {
    let mut cur = load_u32(ptr)?;
    loop {
        let found = cmpxchg_u32(ptr, cur, f(cur))?;
        if found == cur { return Ok(cur); }
        cur = found;
    }
}

/// Read the user word at `ptr` in one access. `copy_from_user` goes byte by byte, so
/// while another CPU changes the word it can return half of each value: a futex owner
/// that never was, say.
pub fn load_u32(ptr: u64) -> Result<u32, i64> {
    if ptr % 4 != 0 { return Err(crate::syscall::errno::EINVAL); }
    if !in_user(ptr, 4) { return Err(EFAULT); }
    let mut v = 0u32;
    match unsafe { uaccess_load32(ptr as *const u32, &mut v) } {
        0 => Ok(v),
        e => Err(-e),
    }
}

