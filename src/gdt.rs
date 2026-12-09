//! GDT + TSS, one of each per CPU.
//!
//! Segment order is dictated by SYSCALL/SYSRET, which derive selectors from STAR:
//!   0x08 kernel code, 0x10 kernel data, 0x18 user data, 0x20 user code, 0x28 TSS
//!   (two slots), 0x38 the CPU-number segment.
//! Every CPU's GDT has the same layout, so the selectors (and STAR) are the same
//! everywhere. Each CPU has its own TSS (RSP0 changes on every context switch, and a busy
//! TSS can't be loaded on two CPUs) with its own double-fault stack. The CPU-number
//! segment is a data descriptor whose limit is the CPU's index: `lsl` on it is how
//! `percpu::cpu_id` tells CPUs apart (Linux's vgetcpu uses the same trick).
use crate::sync::percpu::MAX_CPUS;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicPtr, Ordering};
use x86_64::instructions::segmentation::{Segment, CS, DS, ES, SS};
use x86_64::instructions::tables::load_tss;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;
use x86_64::VirtAddr;

pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;
/// The NMI handler's own stack: an NMI can arrive on any instruction, including the
/// first instructions of the syscall entry, before it has switched stacks.
pub const NMI_IST_INDEX: u16 = 1;
/// Selector of the CPU-number descriptor (GDT index 7).
pub const CPU_SELECTOR: u16 = 0x38;

const DF_STACK: usize = 4096 * 5;
const NMI_STACK: usize = 4096 * 2;

#[repr(align(16))]
#[allow(dead_code)]
struct Stack<const N: usize>([u8; N]);

// The boot CPU's, usable before the heap exists. The APs get theirs from the heap.
static mut DOUBLE_FAULT_STACK: Stack<DF_STACK> = Stack([0; DF_STACK]);
static mut NMI_STACK0: Stack<NMI_STACK> = Stack([0; NMI_STACK]);
static mut RING0_STACK: Stack<{ 4096 * 16 }> = Stack([0; 4096 * 16]);
static mut TSS0: TaskStateSegment = TaskStateSegment::new();
static mut GDT0: GlobalDescriptorTable = GlobalDescriptorTable::new();

/// Each CPU's TSS. RSP0 is written on every context switch (only by that CPU), and the
/// CPU re-reads it from memory on every ring 3 -> ring 0 transition.
static TSS: [AtomicPtr<TaskStateSegment>; MAX_CPUS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];
static GDTS: [AtomicPtr<GlobalDescriptorTable>; MAX_CPUS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];

fn stack_top(base: *const u8, len: usize) -> VirtAddr { VirtAddr::from_ptr(base) + len as u64 }

/// Set the stack the CPU switches to when an interrupt arrives from user mode.
pub fn set_rsp0(top: VirtAddr) {
    let t = TSS[crate::sync::percpu::cpu_id()].load(Ordering::Relaxed);
    unsafe { (*t).privilege_stack_table[0] = top };
}

#[derive(Clone, Copy)]
pub struct Selectors {
    pub kernel_code: SegmentSelector,
    pub kernel_data: SegmentSelector,
    pub user_data: SegmentSelector,
    pub user_code: SegmentSelector,
    tss: SegmentSelector,
}

const SELECTORS: Selectors = Selectors {
    kernel_code: SegmentSelector(0x08),
    kernel_data: SegmentSelector(0x10),
    user_data: SegmentSelector(0x18 | 3),
    user_code: SegmentSelector(0x20 | 3),
    tss: SegmentSelector(0x28),
};

pub fn selectors() -> &'static Selectors { &SELECTORS }

/// A present, writable, ring-0 data descriptor with limit `cpu` (byte granular).
fn cpu_descriptor(cpu: usize) -> Descriptor {
    Descriptor::UserSegment((1 << 47) | (1 << 44) | (1 << 41) | cpu as u64)
}

/// Fill `gdt` with the standard layout for CPU `cpu`, its TSS at `tss`.
fn build(gdt: &mut GlobalDescriptorTable, tss: &'static TaskStateSegment, cpu: usize) {
    let k_code = gdt.append(Descriptor::kernel_code_segment());
    let k_data = gdt.append(Descriptor::kernel_data_segment());
    let u_data = gdt.append(Descriptor::user_data_segment());
    let u_code = gdt.append(Descriptor::user_code_segment());
    let t = gdt.append(Descriptor::tss_segment(tss));
    let c = gdt.append(cpu_descriptor(cpu));
    debug_assert!(k_code == SELECTORS.kernel_code && k_data == SELECTORS.kernel_data);
    debug_assert!(u_data == SELECTORS.user_data && u_code == SELECTORS.user_code && t == SELECTORS.tss);
    assert_eq!(c.0, CPU_SELECTOR, "GDT layout changed");
}

/// Load `gdt` and the TSS, reload the segment registers.
fn load(gdt: &'static GlobalDescriptorTable) {
    gdt.load();
    unsafe {
        CS::set_reg(SELECTORS.kernel_code);
        SS::set_reg(SELECTORS.kernel_data);
        DS::set_reg(SegmentSelector(0));
        ES::set_reg(SegmentSelector(0));
        load_tss(SELECTORS.tss);
    }
}

/// The boot CPU's tables (statics: no heap yet).
pub fn init() {
    unsafe {
        let tss = &mut *(&raw mut TSS0);
        tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = stack_top((&raw const DOUBLE_FAULT_STACK).cast(), DF_STACK);
        tss.interrupt_stack_table[NMI_IST_INDEX as usize] = stack_top((&raw const NMI_STACK0).cast(), NMI_STACK);
        tss.privilege_stack_table[0] = stack_top((&raw const RING0_STACK).cast(), 4096 * 16);
        let gdt = &mut *(&raw mut GDT0);
        if TSS[0].load(Ordering::Relaxed).is_null() { build(gdt, &*(&raw const TSS0), 0); }
        TSS[0].store(&raw mut TSS0, Ordering::Relaxed);
        GDTS[0].store(&raw mut GDT0, Ordering::Relaxed);
        load(&*(&raw const GDT0));
    }
}

/// Build CPU `cpu`'s GDT, TSS and exception stacks (on the boot CPU, before starting it).
/// They live forever: CPUs are never taken offline.
pub fn prepare_cpu(cpu: usize) {
    assert!(cpu > 0 && cpu < MAX_CPUS);
    if !GDTS[cpu].load(Ordering::Relaxed).is_null() { return; }
    let df: &'static mut [u128] = Box::leak(alloc::vec![0u128; DF_STACK / 16].into_boxed_slice());
    let nmi: &'static mut [u128] = Box::leak(alloc::vec![0u128; NMI_STACK / 16].into_boxed_slice());
    let tss: &'static mut TaskStateSegment = Box::leak(Box::new(TaskStateSegment::new()));
    tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = stack_top(df.as_ptr().cast(), DF_STACK);
    tss.interrupt_stack_table[NMI_IST_INDEX as usize] = stack_top(nmi.as_ptr().cast(), NMI_STACK);
    let gdt: &'static mut GlobalDescriptorTable = Box::leak(Box::new(GlobalDescriptorTable::new()));
    let tss_ptr: *mut TaskStateSegment = tss;
    build(gdt, unsafe { &*tss_ptr }, cpu);
    TSS[cpu].store(tss_ptr, Ordering::Release);
    GDTS[cpu].store(gdt, Ordering::Release);
}

/// On CPU `cpu` itself, first thing: load its GDT and TSS. From here on `cpu_id()`
/// returns `cpu`.
pub fn load_cpu(cpu: usize) {
    let gdt = GDTS[cpu].load(Ordering::Acquire);
    assert!(!gdt.is_null());
    load(unsafe { &*gdt });
}
