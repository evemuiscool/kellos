//! GDT + TSS.
//!
//! Segment order is dictated by SYSCALL/SYSRET, which derive selectors from STAR:
//!   0x08 kernel code, 0x10 kernel data, 0x18 user data, 0x20 user code, 0x28 TSS.
//! The TSS supplies two stacks: RSP0 (used when an interrupt arrives while running
//! user code) and IST[0] (a known-good stack for double faults).
use lazy_static::lazy_static;
use x86_64::instructions::segmentation::{Segment, CS, DS, ES, SS};
use x86_64::instructions::tables::load_tss;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;
use x86_64::VirtAddr;

pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;

#[repr(align(16))]
#[allow(dead_code)]
struct Stack<const N: usize>([u8; N]);

// UP-only: one GDT, TSS, double-fault stack and ring-0 stack, for the boot CPU. Each
// CPU needs its own (the TSS's RSP0 is per CPU and a busy TSS can't be loaded twice);
// step 4e allocates them per CPU.
static mut DOUBLE_FAULT_STACK: Stack<{ 4096 * 5 }> = Stack([0; 4096 * 5]);
static mut RING0_STACK: Stack<{ 4096 * 16 }> = Stack([0; 4096 * 16]);

fn stack_top<const N: usize>(s: *const Stack<N>) -> VirtAddr {
    VirtAddr::from_ptr(s) + N as u64 // stacks grow down
}

/// Mutable because RSP0 changes on every context switch (each process has its own
/// kernel stack). The CPU re-reads it from memory on every ring 3 -> ring 0 transition.
static mut TSS: TaskStateSegment = TaskStateSegment::new();

/// Set the stack the CPU switches to when an interrupt arrives from user mode.
pub fn set_rsp0(top: VirtAddr) {
    unsafe { (*(&raw mut TSS)).privilege_stack_table[0] = top };
}

pub struct Selectors {
    pub kernel_code: SegmentSelector,
    pub kernel_data: SegmentSelector,
    pub user_data: SegmentSelector,
    pub user_code: SegmentSelector,
    tss: SegmentSelector,
}

lazy_static! {
    static ref GDT: (GlobalDescriptorTable, Selectors) = {
        let mut gdt = GlobalDescriptorTable::new();
        let kernel_code = gdt.append(Descriptor::kernel_code_segment());
        let kernel_data = gdt.append(Descriptor::kernel_data_segment());
        let user_data = gdt.append(Descriptor::user_data_segment());
        let user_code = gdt.append(Descriptor::user_code_segment());
        let tss = gdt.append(Descriptor::tss_segment(unsafe { &*(&raw const TSS) }));
        (gdt, Selectors { kernel_code, kernel_data, user_data, user_code, tss })
    };
}

pub fn selectors() -> &'static Selectors { &GDT.1 }

pub fn init() {
    unsafe {
        let tss = &mut *(&raw mut TSS);
        tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = stack_top(&raw const DOUBLE_FAULT_STACK);
        tss.privilege_stack_table[0] = stack_top(&raw const RING0_STACK);
    }
    GDT.0.load();
    unsafe {
        CS::set_reg(GDT.1.kernel_code);
        SS::set_reg(GDT.1.kernel_data);
        DS::set_reg(SegmentSelector(0));
        ES::set_reg(SegmentSelector(0));
        load_tss(GDT.1.tss);
    }
}
