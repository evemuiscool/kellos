//! A no_std Rust user program talking to the kernel only through Linux syscalls.
#![no_std]
#![no_main]

use core::arch::{asm, naked_asm};
use core::fmt::{self, Write};

unsafe fn syscall3(n: u64, a: u64, b: u64, c: u64) -> i64 {
    let ret: i64;
    unsafe {
        asm!("syscall", inlateout("rax") n as i64 => ret, in("rdi") a, in("rsi") b, in("rdx") c,
             lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    ret
}

fn exit(code: i32) -> ! {
    unsafe { syscall3(60, code as u64, 0, 0) };
    unreachable!()
}

struct Stdout;
impl Write for Stdout {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        unsafe { syscall3(1, 1, s.as_ptr() as u64, s.len() as u64) };
        Ok(())
    }
}

macro_rules! println {
    ($($t:tt)*) => { let _ = writeln!(Stdout, $($t)*); };
}

#[unsafe(no_mangle)]
#[unsafe(naked)]
pub extern "C" fn _start() -> ! {
    naked_asm!("mov rdi, rsp", "and rsp, -16", "call {main}", "ud2", main = sym main);
}

extern "C" fn main(sp: *const u64) -> ! {
    let argc = unsafe { *sp };
    let pid = unsafe { syscall3(39, 0, 0, 0) };
    println!("Hello from Rust in ring 3! pid {}, argc {}", pid, argc);

    let fib = (0..20).fold((0u64, 1u64), |(a, b), _| (b, a + b)).0;
    println!("  20th Fibonacci number: {}", fib);

    let mut rnd = [0u8; 8];
    unsafe { syscall3(318, rnd.as_mut_ptr() as u64, 8, 0) };
    println!("  getrandom: {:02x?}", rnd);
    println!("  exiting with status 42");
    exit(42)
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("panic: {}", info);
    exit(101)
}
