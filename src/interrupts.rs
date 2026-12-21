//! IDT, exceptions, and hardware-interrupt dispatch.
//!
//! Exceptions raised by user code terminate the process with the matching signal
//! (like Linux) instead of panicking the kernel. The timer preempts user code.
//!
//! Every vector 32..=255 has a tiny stub that calls `dispatch(vector)`, which runs the
//! handlers registered for that vector (several, for shared PCI INTx lines), sends the
//! EOI to whichever controller delivered it, then preempts / delivers signals if the
//! interrupt arrived from user mode. Drivers register through `request_irq` (legacy
//! IRQ lines: the 8259 PIC or the I/O APIC, whichever is active) or `alloc_vector` +
//! `set_handler` (MSI/MSI-X) and never touch the controllers themselves.
//!
//! Vector map: 0x20..0x2F remapped 8259 (masked once the APIC is up), 0x30..0xEF
//! allocatable (I/O APIC routes, MSI) but for 0x80 (32-bit system calls), 0xF0 LAPIC timer, 0xFE LAPIC error, 0xFF spurious.
use crate::{acpi, gdt, hlt_loop, ioapic, lapic, println, process, serial_println};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use lazy_static::lazy_static;
use pic8259::ChainedPics;
use crate::sync::SpinLock;
use crate::syscall::SyscallFrame;
use x86_64::instructions::port::Port;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

pub const PIC_1_OFFSET: u8 = 32;
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;

pub static PICS: SpinLock<ChainedPics> = SpinLock::new(unsafe { ChainedPics::new(PIC_1_OFFSET, PIC_2_OFFSET) });

/// PIT input clock is 1.193182 MHz; divisor 11932 gives ~100 Hz (10 ms ticks, 10 ms time slices).
/// The LAPIC timer, once it takes over, is programmed to this same rate so every
/// tick-based conversion in the kernel stays valid.
const PIT_DIVISOR: u16 = 11932;
pub const TICKS_PER_SEC_X10000: u64 = 1_193_182 * 10_000 / PIT_DIVISOR as u64;

/// Channel 0 in mode 2 (rate generator: one short low pulse per period). Mode 3
/// (square wave) is fine through the 8259, but QEMU 10's PIT routed through the I/O
/// APIC (edge) then raises *two* interrupts per period (measured: 20 in 100 ms).
pub fn init_pit() {
    unsafe {
        Port::<u8>::new(0x43).write(0x34); // channel 0, lo/hi byte, mode 2 (rate generator)
        Port::<u8>::new(0x40).write((PIT_DIVISOR & 0xFF) as u8);
        Port::<u8>::new(0x40).write((PIT_DIVISOR >> 8) as u8);
    }
}

/// Stop PIT channel 0: mode 0 with no count loaded waits forever and its output stays low.
pub fn stop_pit() {
    unsafe { Port::<u8>::new(0x43).write(0x30) };
}

// ---------- handler table ----------

/// What the interrupted context should do after the EOI (only acted on if the
/// interrupt came from user mode: kernel code is never preempted).
pub const IRQ_NONE: u8 = 0;
pub const IRQ_RESCHEDULE: u8 = 1;
pub const IRQ_SIGNALS: u8 = 2;

pub type IrqHandler = fn() -> u8;

const MAX_SHARED: usize = 4;
static HANDLERS: [[AtomicUsize; MAX_SHARED]; 256] = [const { [const { AtomicUsize::new(0) }; MAX_SHARED] }; 256];
static UNHANDLED: AtomicU64 = AtomicU64::new(0);
/// Interrupts delivered per vector (for tests and /proc-style stats).
pub static COUNTS: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

/// True once the LAPIC + I/O APIC deliver interrupts (EOIs go to the LAPIC).
static APIC_MODE: AtomicBool = AtomicBool::new(false);
pub fn apic_mode() -> bool { APIC_MODE.load(Ordering::Relaxed) }

/// Add `h` to the handlers of `vector` (shared vectors call every handler).
pub fn set_handler(vector: u8, h: IrqHandler) -> Result<(), &'static str> {
    let slots = &HANDLERS[vector as usize];
    if slots.iter().any(|s| s.load(Ordering::Relaxed) == h as usize) { return Ok(()); }
    for s in slots {
        if s.compare_exchange(0, h as usize, Ordering::AcqRel, Ordering::Relaxed).is_ok() { return Ok(()); }
    }
    Err("too many handlers sharing one vector")
}

/// Remove `h` from `vector`.
pub fn clear_handler(vector: u8, h: IrqHandler) {
    for s in &HANDLERS[vector as usize] {
        let _ = s.compare_exchange(h as usize, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}

// ---------- vector allocator ----------

pub const ALLOC_FIRST: u8 = 0x30;
pub const ALLOC_LAST: u8 = 0xEF;
/// Taken from the start: 0x80, the 32-bit system call gate (`compat`).
static USED: SpinLock<[u64; 4]> = SpinLock::new([0, 0, 1 << (crate::compat::SYSCALL_VECTOR - 128), 0]);

/// Allocate `n` consecutive free vectors (n a power of two), aligned to `n` as
/// multi-message MSI requires. Returns the first.
pub fn alloc_vectors(n: u8) -> Option<u8> {
    if n == 0 || !n.is_power_of_two() { return None; }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut used = USED.lock();
        let free = |u: &[u64; 4], v: u8| u[v as usize / 64] & (1 << (v % 64)) == 0;
        let mut v = (ALLOC_FIRST as u32).next_multiple_of(n as u32);
        while v + n as u32 - 1 <= ALLOC_LAST as u32 {
            if (v..v + n as u32).all(|x| free(&used, x as u8)) {
                for x in v..v + n as u32 { used[x as usize / 64] |= 1 << (x % 64); }
                return Some(v as u8);
            }
            v += n as u32;
        }
        None
    })
}

pub fn alloc_vector() -> Option<u8> { alloc_vectors(1) }

pub fn free_vector(v: u8) {
    for s in &HANDLERS[v as usize] { s.store(0, Ordering::Release); }
    x86_64::instructions::interrupts::without_interrupts(|| USED.lock()[v as usize / 64] &= !(1 << (v % 64)));
}

// ---------- legacy IRQ lines (PIC or I/O APIC) ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqSource {
    /// ISA IRQ 0..15 (edge, active high), remapped by MADT source overrides.
    Isa(u8),
    /// PCI INTx: the value of the device's Interrupt Line register.
    PciIntx(u8),
}

const MAX_LINES: usize = 16;
/// Every line requested, so the switch from PIC to I/O APIC can re-route them.
static LINES: SpinLock<[Option<(IrqSource, IrqHandler)>; MAX_LINES]> = SpinLock::new([None; MAX_LINES]);

/// Route an interrupt line to `h`. Works the same before and after the APIC switch;
/// returns the vector it was given.
pub fn request_irq(src: IrqSource, h: IrqHandler) -> Result<u8, &'static str> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        {
            let mut lines = LINES.lock();
            if !lines.iter().any(|l| *l == Some((src, h))) {
                let slot = lines.iter_mut().find(|l| l.is_none()).ok_or("too many IRQ lines")?;
                *slot = Some((src, h));
            }
        }
        route(src, h)
    })
}

/// Undo `request_irq`. The line is masked once no handler is left on its vector.
pub fn free_irq(src: IrqSource, h: IrqHandler) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        for l in LINES.lock().iter_mut() { if *l == Some((src, h)) { *l = None; } }
        let Some(vector) = irq_vector(src) else { return };
        clear_handler(vector, h);
        if HANDLERS[vector as usize].iter().all(|s| s.load(Ordering::Relaxed) == 0) {
            if apic_mode() { ioapic::mask(src); } else {
                let (IrqSource::Isa(irq) | IrqSource::PciIntx(irq)) = src;
                unsafe {
                    let mut pics = PICS.lock();
                    let [mut m1, mut m2] = pics.read_masks();
                    if irq < 8 { m1 |= 1 << irq; } else if irq < 16 { m2 |= 1 << (irq - 8); }
                    pics.write_masks(m1, m2);
                }
            }
        }
    });
}

/// Vector a requested line is delivered on, if routed.
pub fn irq_vector(src: IrqSource) -> Option<u8> {
    if apic_mode() { ioapic::vector(src) } else {
        let (IrqSource::Isa(irq) | IrqSource::PciIntx(irq)) = src;
        (irq < 16).then_some(PIC_1_OFFSET + irq)
    }
}

/// 8259 interrupt masks (master, slave).
pub fn pic_masks() -> [u8; 2] { unsafe { PICS.lock().read_masks() } }

fn route(src: IrqSource, h: IrqHandler) -> Result<u8, &'static str> {
    if apic_mode() {
        let vector = ioapic::route(src)?;
        set_handler(vector, h)?;
        ioapic::unmask(src);
        Ok(vector)
    } else {
        let (IrqSource::Isa(irq) | IrqSource::PciIntx(irq)) = src;
        if irq >= 16 { return Err("PIC has only 16 lines"); }
        let vector = PIC_1_OFFSET + irq;
        set_handler(vector, h)?;
        pic_unmask(irq);
        Ok(vector)
    }
}

fn pic_unmask(irq: u8) {
    unsafe {
        let mut pics = PICS.lock();
        let [mut m1, mut m2] = pics.read_masks();
        if irq < 8 { m1 &= !(1 << irq); } else { m2 &= !(1 << (irq - 8)); m1 &= !(1 << 2); }
        pics.write_masks(m1, m2);
    }
}

// ---------- IDT ----------

/// The CPU has pushed ss, rsp, rflags, cs and rip: add rbp and the vector.
#[unsafe(naked)]
unsafe extern "C" fn stub<const V: u8>() {
    core::arch::naked_asm!("push rbp", "push {v}", "jmp {common}", v = const V as u32, common = sym irq_common);
}

/// Every device interrupt and IPI, interrupts off. From kernel mode only the registers a
/// call may change are saved. From user mode it is a whole `SyscallFrame`, like a system
/// call's, so that a signal handler can be run from here (`signal::deliver_irq`).
#[unsafe(naked)]
unsafe extern "C" fn irq_common() {
    core::arch::naked_asm!(
        "cld",
        "test byte ptr [rsp + 24], 3", // cs
        "jnz 2f",
        // The saved rbp is right below rip: a stack frame, for backtraces.
        "lea rbp, [rsp + 8]",
        "push rax", "push rcx", "push rdx", "push rsi", "push rdi",
        "push r8", "push r9", "push r10", "push r11",
        "movzx edi, byte ptr [rsp + 72]",
        "call {kernel}",
        "pop r11", "pop r10", "pop r9", "pop r8",
        "pop rdi", "pop rsi", "pop rdx", "pop rcx", "pop rax",
        "add rsp, 8",
        "pop rbp",
        "iretq",
        "2:",
        "push 0",                   // keeps the stack 16-byte aligned at the call
        "push qword ptr [rsp+56]",  // .ss
        "push r11",                 // .er11
        "push rcx",                 // .ecx
        "push qword ptr [rsp+56]",  // .cs
        "push qword ptr [rsp+80]",  // .user_rsp
        "push qword ptr [rsp+64]",  // .rcx = rip
        "push qword ptr [rsp+88]",  // .r11 = rflags
        "push rbp", "push rbx", "push r12", "push r13", "push r14", "push r15",
        "push r9", "push r8", "push r10", "push rdx", "push rsi", "push rdi", "push rax",
        "mov rdi, rsp",
        "movzx esi, byte ptr [rsp + {frame} + 8]",
        "xor ebp, ebp",
        "call {user}",
        "jmp {exit}",
        kernel = sym irq_from_kernel,
        user = sym irq_from_user,
        exit = sym crate::syscall::return_to_user,
        frame = const core::mem::size_of::<SyscallFrame>(),
    );
}

extern "C" fn irq_from_kernel(vector: u8) { dispatch(vector); }

/// Returns the user's rax.
extern "C" fn irq_from_user(f: &mut SyscallFrame, vector: u8) -> u64 {
    let action = dispatch(vector);
    // Returning to user mode: the only place the kernel preempts.
    if crate::sync::percpu::need_resched() { process::schedule(); }
    // Signals: posted by the handlers or their bottom halves (^C from the keyboard
    // tasklet, alarms from the timer softirq), by another CPU (`smp::kick_signals`), or
    // while this task wasn't running.
    if action & IRQ_SIGNALS != 0 || process::signal_pending() {
        let rax = crate::signal::deliver_irq(f);
        x86_64::instructions::interrupts::disable();
        return rax;
    }
    f.rax
}

macro_rules! stubs {
    ($($v:literal)*) => { [$(stub::<$v> as unsafe extern "C" fn()),*] };
}
static STUBS: [unsafe extern "C" fn(); 224] = stubs!(32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63 64 65 66 67 68 69 70 71 72 73 74 75 76 77 78 79 80 81 82 83 84 85 86 87 88 89 90 91 92 93 94 95 96 97 98 99 100 101 102 103 104 105 106 107 108 109 110 111 112 113 114 115 116 117 118 119 120 121 122 123 124 125 126 127 128 129 130 131 132 133 134 135 136 137 138 139 140 141 142 143 144 145 146 147 148 149 150 151 152 153 154 155 156 157 158 159 160 161 162 163 164 165 166 167 168 169 170 171 172 173 174 175 176 177 178 179 180 181 182 183 184 185 186 187 188 189 190 191 192 193 194 195 196 197 198 199 200 201 202 203 204 205 206 207 208 209 210 211 212 213 214 215 216 217 218 219 220 221 222 223 224 225 226 227 228 229 230 231 232 233 234 235 236 237 238 239 240 241 242 243 244 245 246 247 248 249 250 251 252 253 254 255);

lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        idt.page_fault.set_handler_fn(page_fault_handler);
        idt.general_protection_fault.set_handler_fn(gpf_handler);
        idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
        idt.divide_error.set_handler_fn(divide_error_handler);
        // Without these a user #SS (e.g. a non-canonical stack pointer) or #NP/#TS found
        // no gate, and the #GP for that made it a double fault.
        idt.stack_segment_fault.set_handler_fn(stack_segment_handler);
        idt.segment_not_present.set_handler_fn(segment_not_present_handler);
        idt.invalid_tss.set_handler_fn(invalid_tss_handler);
        unsafe {
            idt.double_fault.set_handler_fn(double_fault_handler).set_stack_index(gdt::DOUBLE_FAULT_IST_INDEX);
            idt.non_maskable_interrupt.set_handler_fn(nmi_handler).set_stack_index(gdt::NMI_IST_INDEX);
        }
        for (i, s) in STUBS.iter().enumerate() {
            unsafe { idt[32 + i as u8].set_handler_addr(x86_64::VirtAddr::new(*s as *const () as u64)) };
        }
        // 32-bit system calls: the one gate user code may use besides int3.
        unsafe {
            idt[crate::compat::SYSCALL_VECTOR].set_handler_addr(x86_64::VirtAddr::new(crate::compat::int80_entry as *const () as u64))
                .set_privilege_level(x86_64::PrivilegeLevel::Ring3);
        }
        idt
    };
}

pub fn init_idt() { IDT.load(); }

/// Early boot, before memory is up: 8259 remapped to 0x20, PIT on IRQ0. `init_apic`
/// replaces all of this.
pub fn init_pic() {
    set_handler(PIC_1_OFFSET, crate::timer::interrupt).unwrap();
    set_handler(lapic::TIMER_VECTOR, crate::timer::interrupt).unwrap();
    set_handler(lapic::ERROR_VECTOR, lapic_error).unwrap();
    init_pit();
    unsafe {
        let mut pics = PICS.lock();
        pics.initialize();
        pics.write_masks(0b1111_1010, 0b1111_1111); // IRQ0 (PIT) + IRQ2 (cascade)
    }
    // The keyboard (IRQ 1) is requested by ps2::init once the controller is probed.
}

/// Switch from the 8259 to the local APIC + I/O APIC: LAPIC timer as the tick, every
/// requested line re-routed through the I/O APIC, 8259 fully masked, PIT stopped.
pub fn init_apic() -> Result<(), &'static str> {
    let a = acpi::get().ok_or("no ACPI tables")?;
    let madt = a.madt.as_ref().ok_or("no MADT")?;
    x86_64::instructions::interrupts::without_interrupts(|| -> Result<(), &'static str> {
        // Mask every 8259 line (it stays remapped to 0x20..0x2F, so a stray spurious
        // IRQ7/15 can't masquerade as an exception), and stop the PIT. This must come
        // *before* the LAPIC is reprogrammed: a PIT tick that arrived while interrupts
        // are off leaves the 8259's INTR raised, and it is only withdrawn from the CPU
        // if LINT0 is still in ExtINT mode when the mask lowers INTR. Otherwise QEMU
        // later "delivers" vector -1 on `sti` (#GP, error code 0xfffffffa); seen under
        // host load.
        unsafe { PICS.lock().write_masks(0xFF, 0xFF) };
        stop_pit();
        lapic::init(Some(madt), false)?; // first: the I/O APIC needs our APIC ID
        crate::sync::percpu::cpu(0).apic_id.store(lapic::id(), Ordering::Relaxed);
        ioapic::init(madt)?;
        for v in PIC_1_OFFSET..PIC_1_OFFSET + 16 {
            for s in &HANDLERS[v as usize] { s.store(0, Ordering::Release); }
        }
        APIC_MODE.store(true, Ordering::SeqCst);
        crate::smp::init_ipis();
        let lines = *LINES.lock();
        for (src, h) in lines.iter().flatten() { route(*src, *h)?; }
        let hz = lapic::start_timer(TICKS_PER_SEC_X10000)?;
        crate::timer::init_oneshot();
        serial_println!("[apic] LAPIC id {} v{:#x} at {:#x}, timer {} kHz (count {}), {}",
            lapic::id(), lapic::version(), lapic::phys_base(), hz / 1000, lapic::timer_count(), ioapic::summary());
        Ok(())
    })
}

/// The vector each CPU's handlers are being called for (C drivers share one entry point).
static CURRENT_VECTOR: [core::sync::atomic::AtomicU8; crate::sync::MAX_CPUS] = [const { core::sync::atomic::AtomicU8::new(0) }; crate::sync::MAX_CPUS];

/// In an interrupt handler: the vector being handled.
pub fn current_vector() -> u8 { CURRENT_VECTOR[crate::sync::percpu::cpu_id()].load(Ordering::Relaxed) }

/// Run the handlers of `vector` (32..=255), then what bottom halves they raised.
/// Returns the handlers' `IRQ_*` flags.
fn dispatch(vector: u8) -> u8 {
    COUNTS[vector as usize].fetch_add(1, Ordering::Relaxed);
    if vector == lapic::SPURIOUS_VECTOR { return IRQ_NONE; } // no EOI for spurious interrupts
    crate::sync::percpu::irq_enter();
    let cur = &CURRENT_VECTOR[crate::sync::percpu::cpu_id()];
    let outer = cur.swap(vector, Ordering::Relaxed);
    crate::timer::irq_enter_hook();
    let mut action = IRQ_NONE;
    let mut handled = false;
    for s in &HANDLERS[vector as usize] {
        let h = s.load(Ordering::Acquire);
        if h != 0 {
            handled = true;
            action |= unsafe { core::mem::transmute::<usize, IrqHandler>(h) }();
        }
    }
    cur.store(outer, Ordering::Relaxed);
    if !handled && UNHANDLED.fetch_add(1, Ordering::Relaxed) < 8 {
        serial_println!("[irq] unhandled vector {:#x}", vector);
    }
    eoi(vector);
    crate::sync::percpu::irq_exit_count();
    // Bottom halves raised by the handlers run now, interrupts on, unless the
    // interrupted code holds a spinlock or is a softirq itself.
    crate::softirq::run_pending(false);
    if action & IRQ_RESCHEDULE != 0 { crate::sync::percpu::set_need_resched(); }
    action
}

fn eoi(vector: u8) {
    if (PIC_1_OFFSET..PIC_1_OFFSET + 16).contains(&vector) && !apic_mode() {
        unsafe { PICS.lock().notify_end_of_interrupt(vector) };
    } else if lapic::is_enabled() {
        lapic::eoi();
    }
}

fn from_user(frame: &InterruptStackFrame) -> bool {
    frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3
}

fn kill_user(frame: &InterruptStackFrame, sig: u8, what: core::fmt::Arguments) -> ! {
    let pid = process::current_pid();
    let rip = frame.instruction_pointer.as_u64();
    let at = crate::mm::describe_addr(pid, rip).unwrap_or_default();
    serial_println!("[proc] pid {}: {} (rip {:#x} {})", pid, what, rip, at);
    process::exit_current(process::signaled(sig))
}

extern "x86-interrupt" fn breakpoint_handler(frame: InterruptStackFrame) {
    println!("EXCEPTION: BREAKPOINT at {:?} (handled, resuming)", frame.instruction_pointer);
}

extern "x86-interrupt" fn nmi_handler(frame: InterruptStackFrame) {
    crate::smp::nmi(frame.instruction_pointer.as_u64(), frame.stack_pointer.as_u64());
}

extern "x86-interrupt" fn double_fault_handler(frame: InterruptStackFrame, _code: u64) -> ! {
    panic!("EXCEPTION: DOUBLE FAULT\n{:#?}", frame);
}

#[cfg_attr(not(kellos_amdgpu), allow(unused_mut))]
extern "x86-interrupt" fn invalid_opcode_handler(mut frame: InterruptStackFrame) {
    if from_user(&frame) { kill_user(&frame, process::SIGILL, format_args!("illegal instruction")); }
    // WARN_ON in Linux's DRM code is a ud2 with an entry in its bug table.
    #[cfg(kellos_amdgpu)]
    if let Some(next) = crate::kc::linux::warn_trap(frame.instruction_pointer.as_u64()) {
        unsafe { frame.as_mut().update(|f| f.instruction_pointer = x86_64::VirtAddr::new(next)) };
        return;
    }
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

// SIGBUS for #SS and #NP, SIGSEGV for #TS, as on Linux.
extern "x86-interrupt" fn stack_segment_handler(frame: InterruptStackFrame, code: u64) {
    if from_user(&frame) { kill_user(&frame, process::SIGBUS, format_args!("stack segment fault")); }
    panic!("EXCEPTION: STACK SEGMENT FAULT (code {:#x})\n{:#?}", code, frame);
}

extern "x86-interrupt" fn segment_not_present_handler(frame: InterruptStackFrame, code: u64) {
    if from_user(&frame) { kill_user(&frame, process::SIGBUS, format_args!("segment not present")); }
    panic!("EXCEPTION: SEGMENT NOT PRESENT (code {:#x})\n{:#?}", code, frame);
}

extern "x86-interrupt" fn invalid_tss_handler(frame: InterruptStackFrame, code: u64) {
    if from_user(&frame) { kill_user(&frame, process::SIGSEGV, format_args!("invalid TSS")); }
    panic!("EXCEPTION: INVALID TSS (code {:#x})\n{:#?}", code, frame);
}

extern "x86-interrupt" fn page_fault_handler(mut frame: InterruptStackFrame, code: PageFaultErrorCode) {
    use x86_64::registers::control::Cr2;
    let addr = Cr2::read_raw();
    let write = code.contains(PageFaultErrorCode::CAUSED_BY_WRITE);
    let exec = code.contains(PageFaultErrorCode::INSTRUCTION_FETCH);
    if from_user(&frame) {
        // Like a system call: the task's own kernel stack, nothing held, may sleep.
        x86_64::instructions::interrupts::enable();
        match crate::mm::fault::user_fault(addr, write, exec) {
            Ok(()) => {
                if crate::sync::percpu::need_resched() { process::schedule(); }
                if process::signal_pending() { process::check_signals(); }
                x86_64::instructions::interrupts::disable();
                // Still there: one with a handler, which needs all the user's registers.
                // An interrupt right after the iretq takes it.
                if process::signal_pending() { crate::smp::kick_self(); }
                return;
            }
            Err(e) => {
                use crate::mm::FaultError;
                let (sig, what) = match e {
                    FaultError::Segv(c) => (process::SIGSEGV, if c == crate::mm::SEGV_ACCERR { "segfault (access)" } else { "segfault" }),
                    FaultError::Bus(c) => (process::SIGBUS, if c == crate::mm::BUS_ADRERR { "bus error (past end of file)" } else { "bus error (I/O)" }),
                    FaultError::Oom => (process::SIGKILL, "out of memory"),
                };
                kill_user(&frame, sig, format_args!("{} {} {:#x}", what, if write { "writing" } else if exec { "executing" } else { "reading" }, addr));
            }
        }
    }
    // The kernel touching user memory that isn't present (normally `check_user` faults
    // it in first). Only from a context that may sleep.
    let irqs_were_on = frame.cpu_flags.bits() & 0x200 != 0;
    if addr < process::USER_END && irqs_were_on && !crate::sync::percpu::in_atomic() {
        x86_64::instructions::interrupts::enable();
        let r = crate::mm::fault::user_fault(addr, write, false);
        x86_64::instructions::interrupts::disable();
        if r.is_ok() { return; }
    }
    // A user access (uaccess.rs) whose memory went away, e.g. unmapped by another thread
    // after `check_user`: resume at its fixup, which returns EFAULT. (Not for kernel
    // addresses: C's copy_*_user also take kernel pointers, and a bad one is a bug.)
    let fix = if addr < process::USER_END { crate::uaccess::fixup(frame.instruction_pointer.as_u64()) } else { None };
    if let Some(fix) = fix {
        unsafe { frame.as_mut().update(|f| f.instruction_pointer = x86_64::VirtAddr::new(fix)) };
        return;
    }
    panic!("EXCEPTION: PAGE FAULT accessing {:#x} ({:?})\n{:#?}", addr, code, frame);
}

#[export_name = "jiffies"] // C: `extern volatile unsigned long jiffies` (HZ 100)
pub static TICKS: AtomicU64 = AtomicU64::new(0);

fn lapic_error() -> u8 {
    serial_println!("[apic] LAPIC error, ESR {:#x}", lapic::error_status());
    IRQ_NONE
}

#[test_case]
fn breakpoint_exception_returns() {
    x86_64::instructions::interrupts::int3();
}
