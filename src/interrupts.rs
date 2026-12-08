//! IDT: CPU exceptions + hardware interrupts (timer, keyboard) via the 8259 PIC.
//!
//! Exceptions raised by user code terminate the process with the matching signal
//! (like Linux) instead of panicking the kernel. The timer preempts user code.
use crate::{gdt, hlt_loop, println, process, serial_println, tty};
use lazy_static::lazy_static;
use pic8259::ChainedPics;
use spin::Mutex;
use x86_64::instructions::port::Port;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

pub const PIC_1_OFFSET: u8 = 32;
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;

pub static PICS: Mutex<ChainedPics> = Mutex::new(unsafe { ChainedPics::new(PIC_1_OFFSET, PIC_2_OFFSET) });

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum InterruptIndex { Timer = PIC_1_OFFSET, Keyboard }

impl InterruptIndex {
    fn as_u8(self) -> u8 { self as u8 }
}

/// PIT input clock is 1.193182 MHz; divisor 11932 gives ~100 Hz (10 ms ticks, 10 ms time slices).
const PIT_DIVISOR: u16 = 11932;
pub const TICKS_PER_SEC_X10000: u64 = 1_193_182 * 10_000 / PIT_DIVISOR as u64;

pub fn init_pit() {
    unsafe {
        Port::<u8>::new(0x43).write(0x36); // channel 0, lo/hi byte, mode 3 (square wave)
        Port::<u8>::new(0x40).write((PIT_DIVISOR & 0xFF) as u8);
        Port::<u8>::new(0x40).write((PIT_DIVISOR >> 8) as u8);
    }
}

lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        idt.page_fault.set_handler_fn(page_fault_handler);
        idt.general_protection_fault.set_handler_fn(gpf_handler);
        idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
        idt.divide_error.set_handler_fn(divide_error_handler);
        unsafe {
            idt.double_fault.set_handler_fn(double_fault_handler).set_stack_index(gdt::DOUBLE_FAULT_IST_INDEX);
        }
        idt[InterruptIndex::Timer.as_u8()].set_handler_fn(timer_handler);
        idt[InterruptIndex::Keyboard.as_u8()].set_handler_fn(keyboard_handler);
        // PCI interrupt lines QEMU's PIIX chipset routes to (the e1000 usually gets 11).
        idt[PIC_1_OFFSET + 9].set_handler_fn(pci_irq9);
        idt[PIC_1_OFFSET + 10].set_handler_fn(pci_irq10);
        idt[PIC_1_OFFSET + 11].set_handler_fn(pci_irq11);
        idt
    };
}

pub fn init_idt() { IDT.load(); }

/// Unmask a legacy IRQ line at the PIC.
pub fn enable_irq(irq: u8) {
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        let mut pics = PICS.lock();
        let [mut m1, mut m2] = pics.read_masks();
        if irq < 8 { m1 &= !(1 << irq); } else { m2 &= !(1 << (irq - 8)); m1 &= !(1 << 2); }
        pics.write_masks(m1, m2);
    });
}

/// Shared PCI interrupt: acknowledge the NIC (reading ICR deasserts the level-triggered
/// line). Packets are processed by `net::poll`; the interrupt's job is to wake the CPU
/// from `hlt` so a process blocked on a socket gets scheduled promptly.
fn pci_irq(vector: u8, frame: &InterruptStackFrame) {
    crate::net::e1000::ack_irq();
    unsafe { PICS.lock().notify_end_of_interrupt(vector) };
    if from_user(frame) { process::schedule(); }
}
extern "x86-interrupt" fn pci_irq9(f: InterruptStackFrame) { pci_irq(PIC_1_OFFSET + 9, &f) }
extern "x86-interrupt" fn pci_irq10(f: InterruptStackFrame) { pci_irq(PIC_1_OFFSET + 10, &f) }
extern "x86-interrupt" fn pci_irq11(f: InterruptStackFrame) { pci_irq(PIC_1_OFFSET + 11, &f) }

fn from_user(frame: &InterruptStackFrame) -> bool {
    frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3
}

fn kill_user(frame: &InterruptStackFrame, sig: u8, what: core::fmt::Arguments) -> ! {
    serial_println!("[proc] pid {}: {} (rip {:#x})", process::current_pid(), what, frame.instruction_pointer.as_u64());
    process::exit_current(process::signaled(sig))
}

extern "x86-interrupt" fn breakpoint_handler(frame: InterruptStackFrame) {
    println!("EXCEPTION: BREAKPOINT at {:?} (handled, resuming)", frame.instruction_pointer);
}

extern "x86-interrupt" fn double_fault_handler(frame: InterruptStackFrame, _code: u64) -> ! {
    panic!("EXCEPTION: DOUBLE FAULT\n{:#?}", frame);
}

extern "x86-interrupt" fn invalid_opcode_handler(frame: InterruptStackFrame) {
    if from_user(&frame) { kill_user(&frame, process::SIGILL, format_args!("illegal instruction")); }
    panic!("EXCEPTION: INVALID OPCODE\n{:#?}", frame);
}

extern "x86-interrupt" fn divide_error_handler(frame: InterruptStackFrame) {
    if from_user(&frame) { kill_user(&frame, process::SIGFPE, format_args!("divide error")); }
    panic!("EXCEPTION: DIVIDE ERROR\n{:#?}", frame);
}

extern "x86-interrupt" fn gpf_handler(frame: InterruptStackFrame, code: u64) {
    if from_user(&frame) { kill_user(&frame, process::SIGSEGV, format_args!("general protection fault")); }
    panic!("EXCEPTION: GENERAL PROTECTION FAULT (code {:#x})\n{:#?}", code, frame);
}

extern "x86-interrupt" fn page_fault_handler(frame: InterruptStackFrame, code: PageFaultErrorCode) {
    use x86_64::registers::control::Cr2;
    let write_to_present = code.contains(PageFaultErrorCode::CAUSED_BY_WRITE)
        && code.contains(PageFaultErrorCode::PROTECTION_VIOLATION);
    if from_user(&frame) {
        if write_to_present && process::handle_cow_fault(Cr2::read_raw()) { return; }
        kill_user(&frame, process::SIGSEGV, format_args!("segfault {} {:#x}",
            if code.contains(PageFaultErrorCode::CAUSED_BY_WRITE) { "writing" } else { "reading" }, Cr2::read_raw()));
    }
    // Kernel writing to user memory without going through check_user (which breaks COW
    // first). Fine as long as the memory lock isn't held by the faulting code.
    if write_to_present && Cr2::read_raw() < process::USER_END {
        if let Some(mut g) = crate::memory::MEMORY.try_lock() {
            if let Some(m) = g.as_mut() {
                if process::resolve_cow(m, x86_64::registers::control::Cr3::read().0, Cr2::read_raw()) { return; }
            }
        }
    }
    println!("EXCEPTION: PAGE FAULT");
    println!("Accessed address: {:?}", Cr2::read());
    println!("Error code: {:?}", code);
    println!("{:#?}", frame);
    hlt_loop();
}

pub static TICKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

extern "x86-interrupt" fn timer_handler(frame: InterruptStackFrame) {
    let now = TICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    crate::signal::tick_alarms(now);
    process::account_tick();
    crate::task::timer::on_tick();
    unsafe { PICS.lock().notify_end_of_interrupt(InterruptIndex::Timer.as_u8()) };
    // Preemption: only user code is preempted, so kernel code never loses the CPU while
    // holding a lock.
    if from_user(&frame) {
        process::schedule();
        process::check_signals();
    }
}

extern "x86-interrupt" fn keyboard_handler(frame: InterruptStackFrame) {
    let scancode: u8 = unsafe { Port::new(0x60).read() };
    let delivered = crate::task::keyboard::ctrl_signal_byte(scancode).is_some_and(tty::interrupt);
    if !delivered { crate::task::keyboard::add_scancode(scancode); }
    unsafe { PICS.lock().notify_end_of_interrupt(InterruptIndex::Keyboard.as_u8()) };
    if delivered && from_user(&frame) { process::check_signals(); }
}

#[test_case]
fn breakpoint_exception_returns() {
    x86_64::instructions::interrupts::int3();
}
