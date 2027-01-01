//! Virtio over PCI: finding devices, and the registers to set one up with.
//!
//! A modern device (virtio 1.0 on) has vendor-specific capabilities that say where in its
//! memory BARs each register block is. A legacy one (0.9.5) has everything in the I/O
//! ports of BAR 0. "Transitional" devices offer both; the modern way is used.
//!
//! Setting one up (virtio 1.2 section 3.1.1): `Transport::open` resets it and negotiates
//! features; the driver then calls `enable_irq`, makes its queues (`queue`), and
//! `driver_ok`. If a driver gives up half way, dropping the `Transport` before
//! `driver_ok` resets the device.
//!
//! Interrupts: one MSI-X vector per device, or its INTx line if that fails. The handler
//! types have no argument, so each driver has one handler for all its devices.
//!
//! DMA: a device that offers VIRTIO_F_ACCESS_PLATFORM goes through the platform's IOMMU
//! like real hardware and gets bus addresses; one that doesn't reads guest physical
//! memory directly, whatever IOMMU the machine has.
use super::queue::Queue;
use crate::dma::DmaDevice;
use crate::interrupts::{IrqHandler, IrqSource, IRQ_NONE};
use crate::pat::CacheType::Uncached;
use crate::pci::{Bar, Device};
use crate::sync::SpinLock;
use crate::vmm::ioremap;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::AtomicU64;
use x86_64::instructions::port::Port;

pub const VENDOR: u16 = 0x1AF4;

pub const F_ANY_LAYOUT: u64 = 1 << 27;
pub const F_VERSION_1: u64 = 1 << 32;
pub const F_ACCESS_PLATFORM: u64 = 1 << 33;

// Device status bits.
const ACKNOWLEDGE: u8 = 1;
const DRIVER: u8 = 2;
const DRIVER_OK: u8 = 4;
const FEATURES_OK: u8 = 8;
const NEEDS_RESET: u8 = 64;

// Capability types (cfg_type).
const CAP_COMMON: u8 = 1;
const CAP_NOTIFY: u8 = 2;
const CAP_ISR: u8 = 3;
const CAP_DEVICE: u8 = 4;

// The common configuration block.
const C_DEVICE_FEATURE_SELECT: u64 = 0;
const C_DEVICE_FEATURE: u64 = 4;
const C_DRIVER_FEATURE_SELECT: u64 = 8;
const C_DRIVER_FEATURE: u64 = 12;
const C_MSIX_CONFIG: u64 = 16;
const C_NUM_QUEUES: u64 = 18;
const C_STATUS: u64 = 20;
const C_GENERATION: u64 = 21;
const C_QUEUE_SELECT: u64 = 22;
const C_QUEUE_SIZE: u64 = 24;
const C_QUEUE_MSIX: u64 = 26;
const C_QUEUE_ENABLE: u64 = 28;
const C_QUEUE_NOTIFY_OFF: u64 = 30;
const C_QUEUE_DESC: u64 = 32;
const C_QUEUE_DRIVER: u64 = 40;
const C_QUEUE_DEVICE: u64 = 48;
const COMMON_LEN: u32 = 56;

// The legacy I/O ports.
const L_DEVICE_FEATURES: u16 = 0;
const L_DRIVER_FEATURES: u16 = 4;
const L_QUEUE_PFN: u16 = 8;
const L_QUEUE_SIZE: u16 = 12;
const L_QUEUE_SELECT: u16 = 14;
const L_QUEUE_NOTIFY: u16 = 16;
const L_STATUS: u16 = 18;
const L_ISR: u16 = 19;
const L_MSIX_CONFIG: u16 = 20;
const L_QUEUE_MSIX: u16 = 22;

const NO_VECTOR: u16 = 0xFFFF;

/// Interrupts from virtio devices (tests).
pub static IRQS: AtomicU64 = AtomicU64::new(0);

/// One vendor capability: where a register block is.
#[derive(Clone, Copy, Debug)]
pub struct Cap {
    cfg_type: u8,
    bar: u8,
    offset: u32,
    length: u32,
    /// CAP_NOTIFY only: bytes between two queues' notify addresses.
    notify_mult: u32,
}

/// The mapped register blocks of a modern device.
#[derive(Clone, Copy)]
struct Modern { common: u64, notify: u64, notify_len: u32, notify_mult: u32, isr: u64, device_cfg: u64, device_len: u32 }

#[derive(Clone, Copy)]
enum Regs { Modern(Modern), Legacy { io: u16 } }

/// How to ring a queue's doorbell.
#[derive(Clone, Copy)]
pub enum Doorbell { Mmio(u64), Port(u16), None }

impl Doorbell {
    pub fn ring(&self, queue: u16) {
        match *self {
            Doorbell::Mmio(a) => unsafe { write_volatile(a as *mut u16, queue) },
            Doorbell::Port(p) => unsafe { Port::<u16>::new(p).write(queue) },
            Doorbell::None => {}
        }
    }
}

/// Every virtio device of type `ty` (`super::NET`, ...) on the PCI bus, in bus order.
pub fn find_all(ty: u16) -> Vec<Device> {
    crate::pci::scan().into_iter().filter(|d| d.vendor == VENDOR && device_type(d) == Some(ty)).collect()
}

/// The virtio device type: modern ids are 0x1040 + type; transitional devices have
/// their own ids, and the type in the subsystem id.
fn device_type(d: &Device) -> Option<u16> {
    match d.device {
        0x1000..=0x103F => Some(d.read16(0x2E)),
        0x1040..=0x107F => Some(d.device - 0x1040),
        _ => None,
    }
}

fn read_capabilities(d: &Device) -> Vec<Cap> {
    d.capabilities().into_iter().filter(|&(id, _)| id == 0x09).map(|(_, off)| {
        let cfg_type = d.read8(off + 3);
        Cap {
            cfg_type,
            bar: d.read8(off + 4),
            offset: d.read(off + 8),
            length: d.read(off + 12),
            notify_mult: if cfg_type == CAP_NOTIFY { d.read(off + 16) } else { 0 },
        }
    }).collect()
}

/// Map the register blocks. The first usable capability of each type counts (the
/// device lists them in order of preference); others, and types not known, are skipped.
fn map(d: &Device) -> Result<Modern, &'static str> {
    let mut m = Modern { common: 0, notify: 0, notify_len: 0, notify_mult: 0, isr: 0, device_cfg: 0, device_len: 0 };
    for c in read_capabilities(d) {
        let (slot, min) = match c.cfg_type {
            CAP_COMMON => (&mut m.common, COMMON_LEN),
            CAP_NOTIFY => (&mut m.notify, 2),
            CAP_ISR => (&mut m.isr, 1),
            CAP_DEVICE => (&mut m.device_cfg, 1),
            _ => continue,
        };
        if *slot != 0 || c.length < min || c.bar > 5 { continue; }
        let Some(Bar::Memory { addr, size, .. }) = d.bar_info(c.bar) else { continue };
        if addr == 0 || c.offset as u64 + c.length as u64 > size { continue; }
        *slot = ioremap(addr + c.offset as u64, c.length as u64, Uncached)?;
        match c.cfg_type {
            CAP_NOTIFY => { m.notify_len = c.length; m.notify_mult = c.notify_mult; }
            CAP_DEVICE => m.device_len = c.length,
            _ => {}
        }
    }
    if m.common == 0 || m.notify == 0 || m.isr == 0 { return Err("no modern registers"); }
    Ok(m)
}

fn r8(a: u64) -> u8 { unsafe { read_volatile(a as *const u8) } }
fn r16(a: u64) -> u16 { unsafe { read_volatile(a as *const u16) } }
fn r32(a: u64) -> u32 { unsafe { read_volatile(a as *const u32) } }
fn w8(a: u64, v: u8) { unsafe { write_volatile(a as *mut u8, v) } }
fn w16(a: u64, v: u16) { unsafe { write_volatile(a as *mut u16, v) } }
fn w32(a: u64, v: u32) { unsafe { write_volatile(a as *mut u32, v) } }
fn in8(p: u16) -> u8 { unsafe { Port::new(p).read() } }
fn in16(p: u16) -> u16 { unsafe { Port::new(p).read() } }
fn in32(p: u16) -> u32 { unsafe { Port::new(p).read() } }
fn out8(p: u16, v: u8) { unsafe { Port::new(p).write(v) } }
fn out16(p: u16, v: u16) { unsafe { Port::new(p).write(v) } }
fn out32(p: u16, v: u32) { unsafe { Port::new(p).write(v) } }

/// A device being driven.
pub struct Transport {
    pub pdev: Device,
    pub dma: DmaDevice,
    regs: Regs,
    features: u64,
    /// MSI-X is on (it moves the legacy device configuration by 4 bytes).
    msix: bool,
    /// An interrupt reaches us at all; without one, waits poll.
    pub has_irq: bool,
    live: bool,
}

impl Transport {
    /// Reset `pdev` and agree on features: those of `wanted` it offers.
    pub fn open(pdev: Device, name: &'static str, wanted: u64) -> Result<Transport, &'static str> {
        pdev.enable_bus_master(); // and memory decoding
        let regs = match map(&pdev) {
            Ok(m) => Regs::Modern(m),
            Err(e) => match pdev.bar_info(0) {
                Some(Bar::Io { port, .. }) if port != 0 && pdev.device < 0x1040 => {
                    pdev.set_command(pdev.command() | 1); // I/O decoding
                    Regs::Legacy { io: port as u16 }
                }
                _ => return Err(e),
            },
        };
        let mut t = Transport { pdev, dma: DmaDevice::new(name, None), regs, features: 0, msix: false, has_irq: false, live: false };
        t.reset()?;
        t.set_status(ACKNOWLEDGE);
        t.set_status(ACKNOWLEDGE | DRIVER);
        let offered = t.device_features();
        match regs {
            Regs::Modern(m) => {
                if offered & F_VERSION_1 == 0 { return Err("modern registers without VIRTIO_F_VERSION_1"); }
                t.features = offered & (wanted | F_VERSION_1 | F_ACCESS_PLATFORM);
                for i in 0..2 {
                    w32(m.common + C_DRIVER_FEATURE_SELECT, i);
                    w32(m.common + C_DRIVER_FEATURE, (t.features >> (32 * i)) as u32);
                }
                t.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK);
                if t.status() & FEATURES_OK == 0 { return Err("the device refused the features"); }
            }
            Regs::Legacy { io } => {
                // Without ANY_LAYOUT a legacy device may insist on one descriptor per
                // request header: all drivers here lay requests out that way anyway.
                t.features = offered & (wanted | F_ANY_LAYOUT) & 0xFFFF_FFFF;
                out32(io + L_DRIVER_FEATURES, t.features as u32);
            }
        }
        if t.has(F_ACCESS_PLATFORM) { t.dma.pci = Some(pdev); }
        Ok(t)
    }

    pub fn has(&self, feature: u64) -> bool { self.features & feature != 0 }
    pub fn is_legacy(&self) -> bool { matches!(self.regs, Regs::Legacy { .. }) }

    /// "0000:00:04.0", with how it is driven.
    pub fn describe(&self) -> String {
        alloc::format!("{:02x}:{:02x}.{}, {}{}", self.pdev.bus, self.pdev.dev, self.pdev.func,
            if self.is_legacy() { "legacy, " } else { "" },
            if self.msix { "MSI-X" } else if self.has_irq { "INTx" } else { "polled" })
    }

    fn status(&self) -> u8 {
        match self.regs { Regs::Modern(m) => r8(m.common + C_STATUS), Regs::Legacy { io } => in8(io + L_STATUS) }
    }
    fn set_status(&self, s: u8) {
        match self.regs { Regs::Modern(m) => w8(m.common + C_STATUS, s), Regs::Legacy { io } => out8(io + L_STATUS, s) }
    }

    /// The device hit an error it can't recover from.
    pub fn needs_reset(&self) -> bool { self.status() & NEEDS_RESET != 0 }

    fn device_features(&self) -> u64 {
        match self.regs {
            Regs::Modern(m) => (0..2).fold(0, |f, i| {
                w32(m.common + C_DEVICE_FEATURE_SELECT, i);
                f | (r32(m.common + C_DEVICE_FEATURE) as u64) << (32 * i)
            }),
            Regs::Legacy { io } => in32(io + L_DEVICE_FEATURES) as u64,
        }
    }

    /// Stop the device: it forgets its queues and touches no memory of ours any more.
    pub fn reset(&self) -> Result<(), &'static str> {
        self.set_status(0);
        let end = crate::time::tsc_deadline_ms(1000);
        while self.status() != 0 {
            if crate::time::tsc_passed(end) { return Err("the device doesn't finish its reset"); }
            crate::sync::cpu_relax();
        }
        Ok(())
    }

    /// Route the device's interrupts (queues and configuration changes) to `h`. Before
    /// any queue is made and any configuration read.
    pub fn enable_irq(&mut self, h: IrqHandler) {
        match crate::msi::enable_msix(&self.pdev, 1, h) {
            Ok(x) => {
                let ok = match self.regs {
                    Regs::Modern(m) => { w16(m.common + C_MSIX_CONFIG, 0); r16(m.common + C_MSIX_CONFIG) == 0 }
                    Regs::Legacy { io } => { out16(io + L_MSIX_CONFIG, 0); in16(io + L_MSIX_CONFIG) == 0 }
                };
                if ok {
                    core::mem::forget(x); // on for as long as the device is
                    (self.msix, self.has_irq) = (true, true);
                    return;
                }
                x.disable();
                self.pdev.set_intx_disabled(false);
            }
            Err(_) => self.pdev.set_intx_disabled(false),
        }
        let line = self.pdev.irq_line();
        if line == 0 || line == 0xFF { return; }
        let isr = match self.regs { Regs::Modern(m) => Isr::Mmio(m.isr), Regs::Legacy { io } => Isr::Port(io + L_ISR) };
        INTX.lock().push((isr, h));
        self.has_irq = crate::interrupts::request_irq(IrqSource::PciIntx(line), intx).is_ok();
    }

    /// How many queues the device has (a legacy device doesn't say).
    pub fn num_queues(&self) -> u16 {
        match self.regs { Regs::Modern(m) => r16(m.common + C_NUM_QUEUES), Regs::Legacy { .. } => u16::MAX }
    }

    /// Set up queue `index` with at most `max` descriptors (a legacy device dictates the
    /// size).
    pub fn queue(&self, index: u16, max: u16) -> Result<Queue, &'static str> {
        match self.regs {
            Regs::Modern(m) => {
                if index >= self.num_queues() { return Err("the device has no such queue"); }
                let c = m.common;
                w16(c + C_QUEUE_SELECT, index);
                let size = r16(c + C_QUEUE_SIZE);
                if size == 0 { return Err("the device has no such queue"); }
                let size = size.min(max);
                let size = if size.is_power_of_two() { size } else { size.next_power_of_two() / 2 };
                let off = r16(c + C_QUEUE_NOTIFY_OFF) as u64 * m.notify_mult as u64;
                if off + 2 > m.notify_len as u64 { return Err("the queue's doorbell is outside the BAR"); }
                let q = Queue::new(index, size, &self.dma, Doorbell::Mmio(m.notify + off))?;
                w16(c + C_QUEUE_SIZE, size);
                if self.msix {
                    w16(c + C_QUEUE_MSIX, 0);
                    if r16(c + C_QUEUE_MSIX) != 0 { return Err("the device has no interrupt for the queue"); }
                }
                let (desc, avail, used) = q.addresses();
                for (reg, a) in [(C_QUEUE_DESC, desc), (C_QUEUE_DRIVER, avail), (C_QUEUE_DEVICE, used)] {
                    w32(c + reg, a as u32);
                    w32(c + reg + 4, (a >> 32) as u32);
                }
                w16(c + C_QUEUE_ENABLE, 1);
                Ok(q)
            }
            Regs::Legacy { io } => {
                out16(io + L_QUEUE_SELECT, index);
                let size = in16(io + L_QUEUE_SIZE);
                if size == 0 { return Err("the device has no such queue"); }
                if !size.is_power_of_two() { return Err("bad queue size"); }
                let q = Queue::new(index, size, &self.dma, Doorbell::Port(io + L_QUEUE_NOTIFY))?;
                if self.msix {
                    out16(io + L_QUEUE_MSIX, 0);
                    if in16(io + L_QUEUE_MSIX) == NO_VECTOR { return Err("the device has no interrupt for the queue"); }
                }
                let pfn = q.addresses().0 >> 12;
                if pfn >> 32 != 0 { return Err("queue memory out of the device's reach"); }
                out32(io + L_QUEUE_PFN, pfn as u32);
                Ok(q)
            }
        }
    }

    /// Everything is set up: let the device run.
    pub fn driver_ok(&mut self) {
        self.set_status(self.status() | DRIVER_OK);
        self.live = true;
    }

    // ---------- the device's own configuration ----------

    /// Bytes of device configuration (0: none; a legacy device doesn't say).
    fn cfg_len(&self) -> u32 { match self.regs { Regs::Modern(m) => m.device_len, Regs::Legacy { .. } => 256 } }

    fn cfg_port(&self, io: u16, off: u32) -> u16 { io + if self.msix { 24 } else { 20 } + off as u16 }

    /// Fields past the end of what the device has read as 0.
    pub fn cfg8(&self, off: u32) -> u8 {
        if off + 1 > self.cfg_len() { return 0; }
        match self.regs { Regs::Modern(m) => r8(m.device_cfg + off as u64), Regs::Legacy { io } => in8(self.cfg_port(io, off)) }
    }
    pub fn cfg16(&self, off: u32) -> u16 {
        if off + 2 > self.cfg_len() { return 0; }
        match self.regs { Regs::Modern(m) => r16(m.device_cfg + off as u64), Regs::Legacy { io } => in16(self.cfg_port(io, off)) }
    }
    pub fn cfg32(&self, off: u32) -> u32 {
        if off + 4 > self.cfg_len() { return 0; }
        match self.regs { Regs::Modern(m) => r32(m.device_cfg + off as u64), Regs::Legacy { io } => in32(self.cfg_port(io, off)) }
    }
    pub fn cfg64(&self, off: u32) -> u64 {
        // Two reads: again if the configuration changed in between.
        self.cfg_consistent(|| self.cfg32(off) as u64 | (self.cfg32(off + 4) as u64) << 32)
    }
    pub fn set_cfg8(&self, off: u32, v: u8) {
        if off + 1 > self.cfg_len() { return; }
        match self.regs { Regs::Modern(m) => w8(m.device_cfg + off as u64, v), Regs::Legacy { io } => out8(self.cfg_port(io, off), v) }
    }
    pub fn set_cfg32(&self, off: u32, v: u32) {
        if off + 4 > self.cfg_len() { return; }
        match self.regs { Regs::Modern(m) => w32(m.device_cfg + off as u64, v), Regs::Legacy { io } => out32(self.cfg_port(io, off), v) }
    }

    /// Read several fields that belong together with `f`.
    pub fn cfg_consistent<T: PartialEq>(&self, f: impl Fn() -> T) -> T {
        match self.regs {
            Regs::Modern(m) => {
                let mut v = f();
                for _ in 0..16 {
                    let g = r8(m.common + C_GENERATION);
                    v = f();
                    if r8(m.common + C_GENERATION) == g { break; }
                }
                v
            }
            Regs::Legacy { .. } => {
                let mut v = f();
                for _ in 0..16 {
                    let again = f();
                    if again == v { break; }
                    v = again;
                }
                v
            }
        }
    }
}

impl Drop for Transport {
    /// A driver gave up: the device must not go on using its queues. Their memory stays
    /// allocated all the same (queue.rs).
    fn drop(&mut self) { if !self.live { let _ = self.reset(); } }
}

#[derive(Clone, Copy)]
enum Isr { Mmio(u64), Port(u16) }

/// Devices on INTx lines, with their drivers' handlers.
static INTX: SpinLock<Vec<(Isr, IrqHandler)>> = SpinLock::new(Vec::new());

/// A PCI line one of them is on: reading a device's ISR register acknowledges its
/// interrupt and says whether it had one.
fn intx() -> u8 {
    let mut action = IRQ_NONE;
    let mut i = 0;
    loop {
        let Some(&(isr, h)) = INTX.lock().get(i) else { break };
        let v = match isr { Isr::Mmio(a) => r8(a), Isr::Port(p) => in8(p) };
        if v & 3 != 0 { action |= h(); }
        i += 1;
    }
    action
}

/// Log that a device of this kind could not be used.
pub fn failed(what: &str, d: &Device, e: &str) {
    crate::serial_println!("[virtio] {} {:02x}:{:02x}.{} ({:04x}): {}", what, d.bus, d.dev, d.func, d.device, e);
}
