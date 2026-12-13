//! MSI and MSI-X delivered end to end, plus capability walking and BAR decoding.
//!
//! Needs QEMU's `-device edu` (PCI 1234:11e8: 64-bit MSI, one vector, raises an
//! interrupt when told to) and `-device nvme,serial=...` (PCI 1b36:0010: MSI-X; admin
//! command completions interrupt). Both are in Cargo.toml's test-args.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering};
use rust_os::interrupts::{self, IRQ_NONE};
use rust_os::pci::{self, Bar};
use rust_os::msi;

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

/// Wait (up to ~1 s) for `f`.
fn wait_for(f: impl Fn() -> bool) -> bool {
    let end = rust_os::task::timer::ticks() + 100;
    while !f() {
        if rust_os::task::timer::ticks() > end { return false; }
        x86_64::instructions::hlt();
    }
    true
}

// ---------- edu: MSI ----------

const EDU_ID: u64 = 0x00;
const EDU_LIVENESS: u64 = 0x04;
const EDU_IRQ_STATUS: u64 = 0x24;
const EDU_IRQ_RAISE: u64 = 0x60;
const EDU_IRQ_ACK: u64 = 0x64;

static EDU_MMIO: AtomicU64 = AtomicU64::new(0);
static EDU_IRQS: AtomicU64 = AtomicU64::new(0);
static EDU_LAST_STATUS: AtomicU64 = AtomicU64::new(0);

fn edu_r(r: u64) -> u32 { unsafe { read_volatile((EDU_MMIO.load(Ordering::Relaxed) + r) as *const u32) } }
fn edu_w(r: u64, v: u32) { unsafe { write_volatile((EDU_MMIO.load(Ordering::Relaxed) + r) as *mut u32, v) } }

fn edu_irq() -> u8 {
    let st = edu_r(EDU_IRQ_STATUS);
    EDU_LAST_STATUS.store(st as u64, Ordering::Relaxed);
    edu_w(EDU_IRQ_ACK, st);
    EDU_IRQS.fetch_add(1, Ordering::Relaxed);
    IRQ_NONE
}

#[test_case]
fn edu_interrupt_arrives_over_msi() {
    let dev = pci::find(0x1234, 0x11E8).expect("no edu device (QEMU -device edu)");
    dev.enable_bus_master();
    let caps = dev.capabilities();
    assert!(caps.iter().any(|&(id, _)| id == pci::CAP_MSI), "caps {:?}", caps);
    let Some(Bar::Memory { addr, size, .. }) = dev.bar_info(0) else { panic!("edu BAR0 not memory") };
    assert_eq!(size, 1 << 20, "edu BAR0 is 1 MiB");
    EDU_MMIO.store(rust_os::vmm::ioremap(addr, 4096, rust_os::pat::CacheType::Uncached).unwrap(), Ordering::Relaxed);
    assert_eq!(edu_r(EDU_ID) & 0xFF, 0xED, "edu id {:#x}", edu_r(EDU_ID));
    edu_w(EDU_LIVENESS, 0x1234_5678);
    assert_eq!(edu_r(EDU_LIVENESS), !0x1234_5678);

    let m = msi::enable_msi(&dev, 1, edu_irq).expect("enable MSI");
    assert!(m.is_enabled());
    assert!(m.layout.addr_hi.is_some(), "edu has 64-bit MSI");
    assert_ne!(dev.command() & pci::CMD_INTX_DISABLE, 0, "INTx must be off with MSI on");
    let before = interrupts::COUNTS[m.vector as usize].load(Ordering::Relaxed);
    for (i, val) in [0x5u32, 0x40, 0x123].into_iter().enumerate() {
        edu_w(EDU_IRQ_RAISE, val);
        assert!(wait_for(|| EDU_IRQS.load(Ordering::Relaxed) > i as u64), "MSI #{} never arrived", i);
        assert_eq!(EDU_LAST_STATUS.load(Ordering::Relaxed), val as u64);
    }
    assert_eq!(interrupts::COUNTS[m.vector as usize].load(Ordering::Relaxed), before + 3);
    m.disable();
}

// ---------- NVMe: MSI-X ----------

static NVME_IRQS: AtomicU64 = AtomicU64::new(0);
fn nvme_irq() -> u8 { NVME_IRQS.fetch_add(1, Ordering::Relaxed); IRQ_NONE }

struct Nvme { regs: u64, dstrd: u32, asq: u64, acq: u64, data_phys: u64, data: u64, tail: u16, head: u16, cid: u16 }

const Q: u16 = 8;

impl Nvme {
    fn r32(&self, r: u64) -> u32 { unsafe { read_volatile((self.regs + r) as *const u32) } }
    fn w32(&self, r: u64, v: u32) { unsafe { write_volatile((self.regs + r) as *mut u32, v) } }
    fn w64(&self, r: u64, v: u64) { self.w32(r, v as u32); self.w32(r + 4, (v >> 32) as u32); }
    fn cq_phase_ready(&self) -> bool {
        let dw3 = unsafe { read_volatile((self.acq + 16 * self.head as u64 + 12) as *const u32) };
        // Phase tag starts at 1 for the first pass over the queue.
        (dw3 >> 16) & 1 == 1
    }
    /// Submit Identify Controller (CNS 1) on the admin queue.
    fn identify(&mut self) {
        let e = self.asq + 64 * self.tail as u64;
        unsafe {
            core::ptr::write_bytes(e as *mut u8, 0, 64);
            write_volatile(e as *mut u32, 0x06 | (self.cid as u32) << 16);
            write_volatile((e + 24) as *mut u64, self.data_phys);
            write_volatile((e + 40) as *mut u32, 1);
        }
        self.cid += 1;
        self.tail = (self.tail + 1) % Q;
        self.w32(0x1000, self.tail as u32); // admin SQ tail doorbell
    }
    fn consume(&mut self) {
        let dw3 = unsafe { read_volatile((self.acq + 16 * self.head as u64 + 12) as *const u32) };
        assert_eq!(dw3 >> 17, 0, "NVMe command failed, status {:#x}", dw3 >> 17);
        self.head += 1;
        self.w32(0x1000 + (4 << self.dstrd), self.head as u32); // admin CQ head doorbell
    }
}

#[test_case]
fn nvme_completion_arrives_over_msix() {
    let dev = pci::find(0x1B36, 0x0010).expect("no NVMe controller (QEMU -device nvme)");
    dev.enable_bus_master();
    // BAR0 is a 64-bit memory BAR: BAR1 is its upper half, not a BAR of its own.
    let bar = dev.bar_info(0).unwrap();
    let Bar::Memory { addr, size, is64, .. } = bar else { panic!("NVMe BAR0 is {:?}", bar) };
    assert!(is64 && size >= 0x2000 && size.is_power_of_two(), "{:?}", bar);
    assert_eq!(dev.bar_info(1), None);
    assert_eq!(dev.bar_address(0), Some(addr));
    assert_eq!(dev.bar_info(0), Some(bar), "sizing must restore the BAR");
    assert!(dev.find_capability(pci::CAP_MSIX).is_some());

    let regs = rust_os::vmm::ioremap(addr, 0x2000, rust_os::pat::CacheType::Uncached).unwrap();
    // Bus addresses from the DMA API (I/O addresses when an IOMMU is on), not raw frames.
    let dma_dev = rust_os::dma::DmaDevice::new("nvme-msix", Some(dev));
    let alloc = || { let (v, b) = rust_os::dma::dma_alloc_coherent(&dma_dev, 4096, false).unwrap(); (b, v) };
    let (asq_p, asq) = alloc();
    let (acq_p, acq) = alloc();
    let (data_phys, data) = alloc();
    let cap = unsafe { read_volatile(regs as *const u64) };
    let mut n = Nvme { regs, dstrd: ((cap >> 32) & 0xF) as u32, asq, acq, data_phys, data, tail: 0, head: 0, cid: 1 };

    n.w32(0x14, 0); // CC.EN = 0
    assert!(wait_for(|| n.r32(0x1C) & 1 == 0), "controller won't reset");
    let x = msi::enable_msix(&dev, 1, nvme_irq).expect("enable MSI-X");
    assert!(x.is_enabled() && !x.is_masked(0));
    if x.size > 1 { assert!(x.is_masked(1), "unused entries stay masked"); }
    n.w32(0x24, (Q as u32 - 1) << 16 | (Q as u32 - 1)); // AQA
    n.w64(0x28, asq_p);
    n.w64(0x30, acq_p);
    n.w32(0x14, 1 | 6 << 16 | 4 << 20); // EN, 64-byte SQEs, 16-byte CQEs
    assert!(wait_for(|| n.r32(0x1C) & 1 == 1), "controller never ready");

    // 1. Unmasked: the completion interrupts on the entry-0 vector.
    let v = x.vectors[0];
    let before = interrupts::COUNTS[v as usize].load(Ordering::Relaxed);
    n.identify();
    assert!(wait_for(|| NVME_IRQS.load(Ordering::Relaxed) >= 1), "MSI-X interrupt never arrived");
    assert!(n.cq_phase_ready());
    assert_eq!(unsafe { read_volatile(n.data as *const u16) }, 0x1B36, "identify: PCI vendor");
    assert_eq!(interrupts::COUNTS[v as usize].load(Ordering::Relaxed), before + 1);
    n.consume();

    // 2. Masked: the completion lands, but the message is held as pending in the PBA...
    x.set_masked(0, true);
    n.identify();
    assert!(wait_for(|| n.cq_phase_ready()), "second identify never completed");
    for _ in 0..5 { x86_64::instructions::hlt(); }
    assert_eq!(NVME_IRQS.load(Ordering::Relaxed), 1, "masked entry still interrupted");
    assert!(x.pending(0), "PBA bit not set while masked");
    // 3. ...and delivered as soon as the entry is unmasked.
    x.set_masked(0, false);
    assert!(wait_for(|| NVME_IRQS.load(Ordering::Relaxed) >= 2), "pending MSI-X not delivered on unmask");
    n.consume();
    n.w32(0x14, 0);
    x.disable();
}

#[test_case]
fn capability_walk_matches_known_devices() {
    let nic = pci::find(0x8086, 0x100E).expect("no e1000");
    // QEMU's e1000 (82540EM) has no capability list at all (status bit 4 clear), so
    // no MSI; the NVMe controller lists PCI Express and MSI-X.
    assert_eq!(nic.status() & (1 << 4), 0);
    assert!(nic.capabilities().is_empty());
    let nvme = pci::find(0x1B36, 0x0010).unwrap();
    let ids: alloc::vec::Vec<u8> = nvme.capabilities().iter().map(|c| c.0).collect();
    assert!(ids.contains(&pci::CAP_MSIX) && ids.contains(&pci::CAP_PCIE), "{:?}", ids);
    // Its BAR0 is 32-bit MMIO (128 KiB), BAR1 an I/O BAR.
    match nic.bar_info(0) {
        Some(Bar::Memory { size, is64: false, .. }) => assert_eq!(size, 128 * 1024),
        other => panic!("e1000 BAR0 {:?}", other),
    }
    assert!(matches!(nic.bar_info(1), Some(Bar::Io { size: 64, .. })), "{:?}", nic.bar_info(1));
    // i440fx has no ECAM (256-byte config space); q35 has it, but the e1000 is a
    // conventional PCI device there and lists no extended capabilities either way.
    let q35 = pci::find(0x8086, 0x29C0).is_some();
    assert_eq!(pci::config_space_size(), if q35 { 4096 } else { 256 });
    assert!(nic.extended_capabilities().is_empty());
}
