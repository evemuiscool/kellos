//! Starting the other CPUs (application processors), and the IPIs between CPUs.
//!
//! # Startup
//!
//! For each enabled LAPIC in the MADT, the boot CPU prepares the AP's GDT/TSS
//! (`gdt::prepare_cpu`) and its idle task (whose kernel stack the AP boots on), then
//! sends INIT, STARTUP, STARTUP (the MP spec sequence). The AP begins in real mode at the
//! trampoline page (`frame::low_page`, below 640 KiB), switches to protected mode, then
//! long mode on a temporary page table (the kernel's higher half plus an identity map of
//! the first 2 MiB, all below 4 GiB because CR3 is loaded from 32-bit code), and calls
//! `ap_entry` in the higher half on its idle stack. `ap_entry` loads the kernel's page
//! table and the boot CPU's control register settings, its own GDT (from then on
//! `cpu_id()` is right and locks may be taken), the IDT, PAT, syscall MSRs and LAPIC,
//! marks itself online and becomes its idle task. APs are started one at a time; the
//! trampoline page is reused.
//!
//! # IPIs
//!
//! - `RESCHED_VECTOR`: something was queued for this CPU, or a signal was posted to the
//!   task running on it; acted on at the interrupt's exit like a timer tick.
//! - `TLB_VECTOR`: a TLB shootdown (tlb.rs).
//! - `TIMER_VECTOR`: CPU 0 owns the kernel timer heap; another CPU that arms a timer
//!   earlier than CPU 0's next clock event asks it to reprogram.
//! - NMI: after a panic, every other CPU is stopped (works with interrupts off).
use crate::sync::percpu::{self, cpu, cpu_id, MAX_CPUS};
use crate::{acpi, frame, gdt, interrupts, lapic, memory, process, serial_println, time, tlb};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use x86_64::registers::control::{Cr0, Cr0Flags, Cr3, Cr4, Cr4Flags};
use x86_64::registers::model_specific::{Efer, EferFlags};

pub const RESCHED_VECTOR: u8 = 0xF1;
pub const TLB_VECTOR: u8 = 0xF2;
pub const TIMER_VECTOR: u8 = 0xF3;

/// Set before the panicking CPU stops the others.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// How many CPUs have stopped (NMI handler).
static STOPPED: AtomicUsize = AtomicUsize::new(0);

/// IPI handlers (vector table entries); called by `interrupts::init_apic`.
pub fn init_ipis() {
    interrupts::set_handler(RESCHED_VECTOR, resched_ipi).unwrap();
    interrupts::set_handler(TLB_VECTOR, tlb::ipi).unwrap();
    interrupts::set_handler(TIMER_VECTOR, timer_ipi).unwrap();
}

fn resched_ipi() -> u8 {
    percpu::this_cpu().ipis.fetch_add(1, Ordering::Relaxed);
    // need_resched was set by the sender if it wanted a reschedule; signals are checked
    // on the way back to user mode either way.
    interrupts::IRQ_SIGNALS
}

fn timer_ipi() -> u8 {
    percpu::this_cpu().ipis.fetch_add(1, Ordering::Relaxed);
    crate::timer::reprogram();
    interrupts::IRQ_NONE
}

fn send(target: usize, vector: u8) {
    lapic::send_ipi(cpu(target).apic_id.load(Ordering::Relaxed), vector);
}

/// Ask CPU `target` to reschedule (it has work queued, or is idle and should look).
/// Idempotent: no IPI if its flag was already set and it hasn't acted on it yet.
pub fn kick_resched(target: usize) {
    if target == cpu_id() { percpu::set_need_resched(); return; }
    if !cpu(target).need_resched.swap(true, Ordering::AcqRel) { send(target, RESCHED_VECTOR); }
}

/// Make CPU `target` look at the signals of the task it is running (on its next return
/// to user mode, which the IPI causes if it is in user mode now).
pub fn kick_signals(target: usize) {
    if target != cpu_id() && percpu::is_online(target) { send(target, RESCHED_VECTOR); }
}

/// Interrupt this CPU as soon as interrupts are on (without a LAPIC, the next tick will).
pub fn kick_self() { if lapic::is_enabled() { send(cpu_id(), RESCHED_VECTOR); } }

/// CPU 0's timer heap changed (an earlier timer was armed elsewhere).
pub fn kick_timer() { send(0, TIMER_VECTOR); }

/// Stop every other CPU (panic). They spin with interrupts off, forever.
pub fn stop_others() {
    if percpu::online_count() <= 1 || STOPPING.swap(true, Ordering::SeqCst) { return; }
    lapic::send_nmi_all_but_self();
    // Give them a moment so they stop touching the console before we print.
    let end = time::tsc_deadline_ms(50);
    while STOPPED.load(Ordering::Relaxed) + 1 < percpu::online_count() && !time::tsc_passed(end) { crate::sync::cpu_relax(); }
}

/// Is a panicking CPU stopping the others?
#[cfg(kellos_kcov)]
pub fn stopping() -> bool { STOPPING.load(Ordering::Relaxed) }

/// The NMI handler: stop if a panic asked for it, otherwise report it.
/// `rip` and `rsp` are the interrupted code's.
pub fn nmi(rip: u64, rsp: u64) {
    if STOPPING.load(Ordering::SeqCst) {
        STOPPED.fetch_add(1, Ordering::SeqCst);
        loop { x86_64::instructions::interrupts::disable(); x86_64::instructions::hlt(); }
    }
    #[cfg(kellos_kcov)]
    if crate::lockup::blamed() { return crate::lockup::nmi(rip, rsp); }
    let _ = (rip, rsp);
    // `nmi` in the QEMU monitor reaches every CPU: CPU 0 dumps the tasks (hung-task
    // debugging), every CPU says where it was.
    serial_println!("[nmi] cpu {}: NMI", cpu_id());
    crate::lapic::dump_state();
    // The timer state first: the task list takes a while to print.
    if cpu_id() == 0 { crate::timer::dump_state(); process::dump_tasks(); }
}

// ---------------- AP startup ----------------

core::arch::global_asm!(
    r#"
    .section .text.ap_trampoline, "ax"
    .balign 16
    .global ap_tramp_start
ap_tramp_start:
    .code16
    cli
    cld
    mov %cs, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    xor %ebx, %ebx
    mov %cs, %bx
    shl $4, %ebx                            # ebx = linear address of this page
    movl $1, (ap_tramp_started - ap_tramp_start)
    lgdtl (ap_tramp_gdtr - ap_tramp_start)
    mov %cr0, %eax
    or $1, %eax
    mov %eax, %cr0
    ljmpl *(ap_tramp_pm_ptr - ap_tramp_start)

    .code32
ap_tramp_pm:
    mov $0x10, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    mov %cr4, %eax
    or $0x20, %eax                          # PAE
    mov %eax, %cr4
    mov (ap_tramp_cr3 - ap_tramp_start)(%ebx), %eax
    mov %eax, %cr3
    mov $0xC0000080, %ecx                   # EFER
    rdmsr
    or $0x900, %eax                         # LME | NXE
    wrmsr
    mov %cr0, %eax
    or $0x80010001, %eax                    # PG | WP | PE
    mov %eax, %cr0
    ljmpl *(ap_tramp_lm_ptr - ap_tramp_start)(%ebx)

    .code64
ap_tramp_lm:
    mov $0x10, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    mov %ebx, %ebx
    mov (ap_tramp_stack - ap_tramp_start)(%rbx), %rsp
    mov (ap_tramp_cpu - ap_tramp_start)(%rbx), %rdi
    mov (ap_tramp_entry - ap_tramp_start)(%rbx), %rax
    xor %ebp, %ebp
    call *%rax
    ud2

    .balign 8
ap_tramp_gdt:
    .quad 0
    .quad 0x00CF9A000000FFFF                # 0x08: 32-bit code
    .quad 0x00CF92000000FFFF                # 0x10: data
    .quad 0x00AF9A000000FFFF                # 0x18: 64-bit code
ap_tramp_gdt_end:
    .global ap_tramp_gdtr
ap_tramp_gdtr:
    .word ap_tramp_gdt_end - ap_tramp_gdt - 1
    .long 0                                 # patched: linear address of ap_tramp_gdt
    .global ap_tramp_pm_ptr
ap_tramp_pm_ptr:
    .long 0                                 # patched: linear address of ap_tramp_pm
    .word 0x08
    .global ap_tramp_lm_ptr
ap_tramp_lm_ptr:
    .long 0                                 # patched: linear address of ap_tramp_lm
    .word 0x18
    .balign 8
    .global ap_tramp_cr3, ap_tramp_stack, ap_tramp_cpu, ap_tramp_entry, ap_tramp_started
    .global ap_tramp_gdt, ap_tramp_pm, ap_tramp_lm
ap_tramp_cr3: .quad 0
ap_tramp_stack: .quad 0
ap_tramp_cpu: .quad 0
ap_tramp_entry: .quad 0
ap_tramp_started: .quad 0
    .global ap_tramp_end
ap_tramp_end:
    .text
    "#,
    options(att_syntax)
);

unsafe extern "C" {
    static ap_tramp_start: u8;
    static ap_tramp_end: u8;
    static ap_tramp_gdt: u8;
    static ap_tramp_gdtr: u8;
    static ap_tramp_pm: u8;
    static ap_tramp_pm_ptr: u8;
    static ap_tramp_lm: u8;
    static ap_tramp_lm_ptr: u8;
    static ap_tramp_cr3: u8;
    static ap_tramp_stack: u8;
    static ap_tramp_cpu: u8;
    static ap_tramp_entry: u8;
    static ap_tramp_started: u8;
}

/// Offset of trampoline symbol `s` from its start.
fn off(s: &u8) -> u64 { s as *const u8 as u64 - (&raw const ap_tramp_start) as u64 }

/// The boot CPU's control registers, copied by every AP.
static BOOT_CR0: AtomicU64 = AtomicU64::new(0);
static BOOT_CR4: AtomicU64 = AtomicU64::new(0);
static BOOT_EFER: AtomicU64 = AtomicU64::new(0);
static KERNEL_CR3: AtomicU64 = AtomicU64::new(0);
static BSP_APIC: AtomicU64 = AtomicU64::new(0);
/// The AP being started has reached `ap_entry` (1) / is online (2).
static AP_STATE: AtomicU64 = AtomicU64::new(0);

/// Upper bound on CPUs used (build-time `KELLOS_MAX_CPUS`, default all).
fn max_cpus() -> usize {
    option_env!("KELLOS_MAX_CPUS").and_then(|s| s.parse().ok()).unwrap_or(MAX_CPUS).clamp(1, MAX_CPUS)
}

/// Bring up every other CPU the MADT lists. Needs the APIC, the scheduler and the
/// heap. Returns the number of CPUs online.
pub fn start_aps() -> usize {
    let me = lapic::id();
    cpu(0).apic_id.store(me, Ordering::Relaxed);
    tlb::note_cr3();
    if !interrupts::apic_mode() { return 1; }
    let Some(madt) = acpi::get().and_then(|a| a.madt.as_ref()) else { return 1 };
    let ids: Vec<u32> = madt.lapics.iter().filter(|l| (l.enabled || l.online_capable) && l.apic_id != me && l.apic_id < 0xFF)
        .map(|l| l.apic_id).take(max_cpus() - 1).collect();
    if ids.is_empty() { return 1; }
    let Some(page) = frame::low_page() else {
        serial_println!("[smp] no free page below 640 KiB for the AP trampoline: {} CPUs left off", ids.len());
        return 1;
    };
    BOOT_CR0.store(Cr0::read_raw(), Ordering::Relaxed);
    BOOT_CR4.store(Cr4::read_raw(), Ordering::Relaxed);
    BOOT_EFER.store(Efer::read_raw(), Ordering::Relaxed);
    let kernel_l4 = memory::with(|m| m.kernel_l4);
    KERNEL_CR3.store(kernel_l4.start_address().as_u64(), Ordering::Relaxed);
    BSP_APIC.store(me as u64, Ordering::Relaxed);
    let Some(tramp_l4) = trampoline_tables(kernel_l4) else {
        serial_println!("[smp] out of memory for the trampoline page tables");
        return 1;
    };

    // Copy the code and patch in its addresses.
    let base = memory::phys_offset() + page;
    let len = (&raw const ap_tramp_end) as u64 - (&raw const ap_tramp_start) as u64;
    assert!(len <= 4096, "AP trampoline larger than a page");
    unsafe {
        core::ptr::copy_nonoverlapping(&raw const ap_tramp_start, base as *mut u8, len as usize);
        let put32 = |sym: &u8, v: u64| ((base + off(sym)) as *mut u32).write_unaligned(v as u32);
        let gdtr = &*(&raw const ap_tramp_gdtr);
        ((base + off(gdtr) + 2) as *mut u32).write_unaligned((page + off(&*(&raw const ap_tramp_gdt))) as u32);
        put32(&*(&raw const ap_tramp_pm_ptr), page + off(&*(&raw const ap_tramp_pm)));
        put32(&*(&raw const ap_tramp_lm_ptr), page + off(&*(&raw const ap_tramp_lm)));
        ((base + off(&*(&raw const ap_tramp_cr3))) as *mut u64).write(tramp_l4);
        ((base + off(&*(&raw const ap_tramp_entry))) as *mut u64).write(ap_entry as *const () as u64);
    }
    let slot = |sym: &u8| (base + off(sym)) as *mut u64;

    let mut started = 0;
    for (n, &apic) in ids.iter().enumerate() {
        let id = n + 1;
        gdt::prepare_cpu(id);
        let stack = process::create_idle(id);
        cpu(id).apic_id.store(apic, Ordering::Relaxed);
        unsafe {
            slot(&*(&raw const ap_tramp_stack)).write_volatile(stack);
            slot(&*(&raw const ap_tramp_cpu)).write_volatile(id as u64);
            slot(&*(&raw const ap_tramp_started)).write_volatile(0);
        }
        AP_STATE.store(0, Ordering::SeqCst);
        // INIT, 10 ms, STARTUP, and a second STARTUP if the first didn't take.
        lapic::send_init(apic);
        time::delay_ms(10);
        lapic::send_startup(apic, (page >> 12) as u8);
        let t = time::tsc_deadline_ms(1);
        while !time::tsc_passed(t) && unsafe { slot(&*(&raw const ap_tramp_started)).read_volatile() } == 0 { crate::sync::cpu_relax(); }
        if unsafe { slot(&*(&raw const ap_tramp_started)).read_volatile() } == 0 {
            lapic::send_startup(apic, (page >> 12) as u8);
        }
        let t = time::tsc_deadline_ms(500);
        while AP_STATE.load(Ordering::SeqCst) != 2 && !time::tsc_passed(t) { crate::sync::cpu_relax(); }
        if AP_STATE.load(Ordering::SeqCst) == 2 {
            started += 1;
        } else {
            let tramp = unsafe { slot(&*(&raw const ap_tramp_started)).read_volatile() };
            serial_println!("[smp] cpu {} (APIC {}) did not come up (trampoline {}, entry {}); not using the others",
                id, apic, if tramp != 0 { "entered" } else { "not entered" }, AP_STATE.load(Ordering::SeqCst));
            hw_note(id, apic);
            break;
        }
    }
    // The trampoline's tables are not needed any more (the low page stays reserved).
    free_trampoline_tables(tramp_l4);
    let n = percpu::online_count();
    serial_println!("[smp] {} CPUs online ({} started, APIC IDs {:?})", n, started,
        percpu::online_cpus().map(|c| cpu(c).apic_id.load(Ordering::Relaxed)).collect::<Vec<_>>());
    n
}

fn hw_note(id: usize, apic: u32) {
    crate::hw::skipped("cpu", &alloc::format!("cpu {} (APIC ID {}) did not start", id, apic));
}

/// A PML4 (below 4 GiB) with the kernel's higher half and the first 2 MiB identity
/// mapped (one 2 MiB page), for the AP's switch to long mode.
fn trampoline_tables(kernel_l4: x86_64::structures::paging::PhysFrame) -> Option<u64> {
    let alloc = || -> Option<u64> {
        let f = frame::alloc_pages(0, frame::Zone::Dma32)?.as_u64();
        unsafe { core::ptr::write_bytes((memory::phys_offset() + f) as *mut u8, 0, 4096) };
        Some(f)
    };
    let (l4, l3, l2) = (alloc()?, alloc()?, alloc()?);
    let t = |pa: u64| unsafe { &mut *((memory::phys_offset() + pa) as *mut [u64; 512]) };
    let k = t(kernel_l4.start_address().as_u64());
    t(l4)[256..].copy_from_slice(&k[256..]);
    t(l4)[0] = l3 | 0x3;
    t(l3)[0] = l2 | 0x3;
    t(l2)[0] = 0x83; // 2 MiB page at 0: present, writable, huge
    Some(l4)
}

fn free_trampoline_tables(l4: u64) {
    let t = |pa: u64| unsafe { &*((memory::phys_offset() + pa) as *const [u64; 512]) };
    let l3 = t(l4)[0] & 0x000F_FFFF_FFFF_F000;
    let l2 = t(l3)[0] & 0x000F_FFFF_FFFF_F000;
    for f in [l2, l3, l4] { frame::free_pages(x86_64::PhysAddr::new(f), 0); }
}

/// First Rust code on an AP: still on the trampoline's page table and GDT, on its
/// idle task's stack, interrupts off. No locks until `gdt::load_cpu`.
extern "C" fn ap_entry(id: u64) -> ! {
    let id = id as usize;
    unsafe {
        Efer::write_raw(BOOT_EFER.load(Ordering::Relaxed));
        Cr4::write_raw(BOOT_CR4.load(Ordering::Relaxed));
        let cr3 = x86_64::structures::paging::PhysFrame::containing_address(x86_64::PhysAddr::new(KERNEL_CR3.load(Ordering::Relaxed)));
        Cr3::write(cr3, Cr3::read().1);
        Cr0::write_raw(BOOT_CR0.load(Ordering::Relaxed));
    }
    gdt::load_cpu(id);
    AP_STATE.store(1, Ordering::SeqCst);
    tlb::note_cr3();
    interrupts::init_idt();
    crate::pat::init_cpu();
    crate::enable_sse();
    crate::syscall::init();
    let madt = acpi::get().and_then(|a| a.madt.as_ref());
    if let Err(e) = lapic::init(madt, false) { panic!("cpu {}: LAPIC: {}", id, e); }
    lapic::copy_timer_calibration(BSP_APIC.load(Ordering::Relaxed) as u32);
    let c = percpu::this_cpu();
    c.apic_id.store(lapic::id(), Ordering::Relaxed);
    c.current.store(process::idle_pid(id), Ordering::Relaxed);
    c.prev.store(process::idle_pid(id), Ordering::Relaxed);
    crate::timer::init_cpu();
    // Online: shootdowns include this CPU from now on. Flush after, so a kernel mapping
    // changed before the bit was visible isn't cached from earlier.
    percpu::set_online(id);
    tlb::flush_all_local();
    AP_STATE.store(2, Ordering::SeqCst);
    serial_println!("[smp] cpu {} up (APIC ID {})", id, lapic::id());
    process::idle_loop()
}

/// Is `Cr0`/`Cr4` setup the same on every CPU (tests)?
pub fn same_control_registers() -> bool {
    let cr0 = Cr0::read();
    let cr4 = Cr4::read();
    cr0.contains(Cr0Flags::WRITE_PROTECT | Cr0Flags::PAGING) && cr4.contains(Cr4Flags::PHYSICAL_ADDRESS_EXTENSION | Cr4Flags::OSFXSR)
        && Efer::read().contains(EferFlags::SYSTEM_CALL_EXTENSIONS | EferFlags::NO_EXECUTE_ENABLE)
}
