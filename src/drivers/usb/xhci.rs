//! xHCI (USB 3.x host controller, PCI class 0C:03:30) driver: enough to find USB
//! keyboards, mice and sticks, directly on a root port or behind one level of USB 2 hub.
//!
//! Bring-up (xHCI 1.2 section 4.2):
//! 1. BIOS/OS handoff through the USB Legacy Support extended capability (7.1): set
//!    "OS owned", wait for the firmware to drop "BIOS owned" (1 s, then take it anyway),
//!    turn off its SMIs. Done early for every controller (`handoff`), because firmware
//!    keyboard emulation stops only then.
//! 2. Stop (USBCMD.RS = 0, wait HCHalted), reset (HCRST, wait for it and CNR to clear).
//! 3. Device context base address array (+ scratchpad buffers if the controller asks),
//!    command ring, event ring (one segment) on interrupter 0, MaxSlotsEn.
//! 4. MSI-X / MSI (one vector), else INTx; USBCMD.INTE + RS.
//! 5. Root ports: power, then for each connected port a reset (USB 2: PORTSC.PR; USB 3
//!    links train by themselves, a warm reset if they don't), then enumeration.
//!
//! Enumeration of a device: Enable Slot, Address Device (input context: slot + EP0),
//! GET_DESCRIPTOR(device) (the first 8 bytes on full speed to learn EP0's max packet,
//! fixed with Evaluate Context), GET_DESCRIPTOR(configuration), SET_CONFIGURATION.
//! - HID boot keyboards (class 3/1/1) and mice (3/1/2), every such interface of a
//!   device (a wireless receiver often has both): SET_PROTOCOL (boot for keyboards;
//!   report for mice whose report descriptor parses, for the wheel and the side
//!   buttons, see hid.rs), SET_IDLE(0),
//!   Configure Endpoint for its interrupt-IN endpoint, then one Normal TRB at a time on
//!   it; each completed report goes to hid.rs (keyboards: scancodes; mice: the input
//!   layer, /dev/input/eventN, registered as the mouse is configured and unregistered
//!   when it goes away).
//! - Mass storage (class 8, SCSI over bulk-only transport): Configure Endpoint for the
//!   bulk IN and OUT endpoints, then SCSI INQUIRY / TEST UNIT READY / READ CAPACITY
//!   (storage.rs). The disk is registered with the block layer by usb/mod.rs once the
//!   controller lock is released (`new_disks`).
//! - USB 2 hubs (class 9), on root ports only: hub descriptor, slot context marked as a
//!   hub (with TT info for high-speed hubs), each port powered, reset and enumerated
//!   with a route string (and transaction translator for low/full-speed devices behind
//!   a high-speed hub). Hubs behind hubs are not followed; SuperSpeed hub ports aren't
//!   handled (their USB 2 half is, which is where keyboards appear).
//!
//! Events are consumed by whoever holds the controller lock: the enumeration code while
//! it waits for a completion, otherwise the `xhci-events` work item that the interrupt
//! handler queues after acknowledging (usb/mod.rs). Root-port connects/disconnects after
//! boot are handled there too, and by the 250 ms `usb-poll` delayed work.
mod storage;
pub use storage::UsbDisk;

use super::hid;
use crate::dma::{self, BusAddr, DmaDevice};
use crate::pci::Device;
use crate::serial_println;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering};

// Capability registers
const CAPLENGTH: u64 = 0x00;
const HCSPARAMS1: u64 = 0x04;
const HCSPARAMS2: u64 = 0x08;
const HCCPARAMS1: u64 = 0x10;
const DBOFF: u64 = 0x14;
const RTSOFF: u64 = 0x18;
// Operational registers
const USBCMD: u64 = 0x00;
const USBSTS: u64 = 0x04;
const PAGESIZE: u64 = 0x08;
const CRCR: u64 = 0x18;
const DCBAAP: u64 = 0x30;
const CONFIG: u64 = 0x38;
const PORTSC: u64 = 0x400;
const CMD_RS: u32 = 1 << 0;
const CMD_HCRST: u32 = 1 << 1;
const CMD_INTE: u32 = 1 << 2;
const STS_HCH: u32 = 1 << 0;
const STS_EINT: u32 = 1 << 3;
const STS_CNR: u32 = 1 << 11;
// PORTSC
const PS_CCS: u32 = 1 << 0;
const PS_PED: u32 = 1 << 1;
const PS_PR: u32 = 1 << 4;
const PS_PP: u32 = 1 << 9;
const PS_CSC: u32 = 1 << 17;
const PS_PRC: u32 = 1 << 21;
const PS_WRC: u32 = 1 << 19;
const PS_CHANGES: u32 = 0x00FE_0000;
const PS_WPR: u32 = 1 << 31;
const PS_RO: u32 = 1 << 0 | 1 << 3 | 0xF << 10 | 1 << 30;
const PS_RWS: u32 = 0xF << 5 | 1 << 9 | 0x3 << 14 | 0x7 << 25;
// Interrupter 0 (runtime base + 0x20)
const IMAN: u64 = 0x20;
const IMOD: u64 = 0x24;
const ERSTSZ: u64 = 0x28;
const ERSTBA: u64 = 0x30;
const ERDP: u64 = 0x38;

// TRB types
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_EP: u32 = 12;
const TRB_EVALUATE_CTX: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_STOP_EP: u32 = 15;
const TRB_SET_TR_DEQUEUE: u32 = 16;
const EV_TRANSFER: u32 = 32;
const EV_COMMAND: u32 = 33;
const EV_PORT_STATUS: u32 = 34;
// Completion codes
const CC_SUCCESS: u32 = 1;
const CC_STALL: u32 = 6;
const CC_SHORT_PACKET: u32 = 13;

// PORTSC speed IDs (default protocol speed IDs)
pub const SPEED_FULL: u8 = 1;
pub const SPEED_LOW: u8 = 2;
pub const SPEED_HIGH: u8 = 3;
pub const SPEED_SUPER: u8 = 4;

const RING_TRBS: usize = 256;

pub static IRQS: AtomicU64 = AtomicU64::new(0);
pub static REPORTS: AtomicU64 = AtomicU64::new(0);

fn speed_name(s: u8) -> &'static str {
    match s { SPEED_FULL => "full", SPEED_LOW => "low", SPEED_HIGH => "high", SPEED_SUPER => "super", 5 => "super+", _ => "?" }
}

fn wait(mut f: impl FnMut() -> bool, ms: u64) -> bool {
    let end = crate::time::tsc_deadline_ms(ms);
    loop {
        if f() { return true; }
        if crate::time::tsc_passed(end) { return f(); }
        crate::sync::cpu_relax();
    }
}

fn rd(a: u64) -> u32 { unsafe { read_volatile(a as *const u32) } }
fn wr(a: u64, v: u32) { unsafe { write_volatile(a as *mut u32, v) } }

// ---------- BIOS handoff ----------

/// Walk the extended capability list: (offset from MMIO base, capability ID).
fn ext_caps(base: u64) -> Vec<(u64, u8)> {
    let mut v = Vec::new();
    let mut off = ((rd(base + HCCPARAMS1) >> 16) as u64) << 2;
    let mut n = 0;
    while off != 0 && n < 64 {
        let d = rd(base + off);
        if d == 0xFFFF_FFFF { break; }
        v.push((off, d as u8));
        let next = ((d >> 8) & 0xFF) as u64;
        if next == 0 { break; }
        off += next << 2;
        n += 1;
    }
    v
}

/// Take the controller from the firmware (USB Legacy Support capability). Returns what
/// happened, for the log.
pub fn handoff(base: u64) -> &'static str {
    let Some((off, _)) = ext_caps(base).into_iter().find(|c| c.1 == 1) else { return "no legacy-support capability" };
    let leg = base + off;
    const BIOS_OWNED: u32 = 1 << 16;
    const OS_OWNED: u32 = 1 << 24;
    let mut r = "firmware didn't own it";
    if rd(leg) & BIOS_OWNED != 0 {
        wr(leg, rd(leg) | OS_OWNED);
        if wait(|| rd(leg) & BIOS_OWNED == 0, 1000) {
            r = "taken from the firmware";
        } else {
            // Linux does the same: firmware that never lets go is overruled.
            wr(leg, rd(leg) & !BIOS_OWNED);
            r = "firmware didn't let go in 1 s: taken anyway";
        }
    } else {
        wr(leg, rd(leg) | OS_OWNED);
    }
    // USBLEGCTLSTS: disable every SMI source, clear the RW1C status bits.
    let ctl = leg + 4;
    wr(ctl, (rd(ctl) & !(1 << 0 | 1 << 4 | 0x7 << 13)) | 0x7 << 29);
    r
}

// ---------- rings ----------

struct Ring { virt: u64, bus: BusAddr, enq: usize, cycle: bool }

impl Ring {
    fn new(dev: &DmaDevice) -> Result<Ring, &'static str> {
        let (virt, bus) = dma::dma_alloc_coherent(dev, RING_TRBS * 16, false).map_err(|_| "out of DMA memory")?;
        unsafe { core::ptr::write_bytes(virt as *mut u8, 0, RING_TRBS * 16) };
        Ok(Ring { virt, bus, enq: 0, cycle: true })
    }

    /// Queue a TRB (the cycle bit is filled in); returns its bus address. The last slot
    /// is a link TRB back to the start that toggles the cycle state.
    fn push(&mut self, t: [u32; 4]) -> u64 {
        let addr = self.bus + self.enq as u64 * 16;
        let p = (self.virt + self.enq as u64 * 16) as *mut u32;
        unsafe {
            write_volatile(p, t[0]);
            write_volatile(p.add(1), t[1]);
            write_volatile(p.add(2), t[2]);
            core::sync::atomic::fence(Ordering::SeqCst);
            write_volatile(p.add(3), (t[3] & !1) | self.cycle as u32);
        }
        self.enq += 1;
        if self.enq == RING_TRBS - 1 {
            let l = (self.virt + self.enq as u64 * 16) as *mut u32;
            unsafe {
                write_volatile(l, self.bus as u32);
                write_volatile(l.add(1), (self.bus >> 32) as u32);
                write_volatile(l.add(2), 0);
                core::sync::atomic::fence(Ordering::SeqCst);
                write_volatile(l.add(3), TRB_LINK << 10 | 1 << 1 | self.cycle as u32); // toggle cycle
            }
            self.enq = 0;
            self.cycle = !self.cycle;
        }
        addr
    }

    /// The dequeue pointer to hand the controller (bus address | cycle state).
    fn dequeue_ptr(&self) -> u64 { self.bus + self.enq as u64 * 16 | self.cycle as u64 }
}

// ---------- devices ----------

/// What a HID boot interface is.
enum HidKind {
    /// The previous report (key changes are found by comparing); its set-1 decoder and
    /// input-layer device (None if there was no room) for /dev/input/eventN.
    Keyboard { prev: [u8; 8], dec: crate::drivers::input::kbd::Set1, input: Option<crate::drivers::input::Handle> },
    /// None if the input layer had no room for it. `layout`: the report-protocol layout
    /// from its report descriptor (wheel, side buttons); None: boot protocol.
    Mouse { input: Option<crate::drivers::input::Handle>, layout: Option<hid::MouseLayout> },
}

/// A HID boot interface's interrupt-IN endpoint.
struct HidIn { dci: u8, ring: Ring, buf: (u64, BusAddr), len: u16, kind: HidKind }

impl HidIn {
    fn is_keyboard(&self) -> bool { matches!(self.kind, HidKind::Keyboard { .. }) }
    fn is_mouse(&self) -> bool { matches!(self.kind, HidKind::Mouse { .. }) }
}

/// A HID boot interface found in the configuration descriptor.
#[derive(Clone, Copy)]
struct HidDesc { iface: u8, protocol: u8, ep: u8, mps: u16, interval: u8, rdesc_len: u16 }

struct UsbDev {
    slot: u8,
    speed: u8,
    root_port: u8,
    route: u32,
    /// Input and output (device) contexts.
    input: (u64, BusAddr),
    output: (u64, BusAddr),
    ep0: Ring,
    /// HID boot keyboards and mice (interfaces of this device).
    hid: Vec<HidIn>,
    msc: Option<storage::Msc>,
    hub_ports: u8,
    desc: String,
}

pub struct Xhci {
    pub index: usize,
    pub pci: Device,
    /// MMIO base (capability registers).
    pub base: u64,
    op: u64,
    rt: u64,
    db: u64,
    ctx: u64, // context size: 32 or 64 bytes
    max_slots: u8,
    pub max_ports: u8,
    /// USB major version per root port (index port-1), from the Supported Protocol caps.
    port_major: Vec<u8>,
    dev: DmaDevice,
    dcbaa: (u64, BusAddr),
    cmd: Ring,
    evt: (u64, BusAddr),
    evt_deq: usize,
    evt_cycle: bool,
    /// 4 KiB bounce page for control transfers.
    scratch: (u64, BusAddr),
    devices: Vec<UsbDev>,
    pub irq: String,
    /// An interrupt is routed (MSI-X, MSI or INTx): waits may sleep.
    has_irq: bool,
    /// Root ports with a connect/disconnect to look at (bit n-1 = port n).
    pub port_events: u64,
    /// Mass-storage devices ready to become block devices (slot ids): usb/mod.rs takes
    /// them after releasing the controller lock (registering reads the partition table).
    pub new_disks: Vec<u8>,
}

/// What a finished event looked like.
#[derive(Clone, Copy, Debug)]
struct Event { ty: u32, code: u32, slot: u8, ep: u8, ptr: u64, len: u32, port: u8 }

impl Event {
    fn parse(t: [u32; 4]) -> Event {
        Event {
            ty: (t[3] >> 10) & 0x3F, code: t[2] >> 24, slot: (t[3] >> 24) as u8, ep: ((t[3] >> 16) & 0x1F) as u8,
            ptr: t[0] as u64 | (t[1] as u64) << 32, len: t[2] & 0xFF_FFFF, port: (t[0] >> 24) as u8,
        }
    }
}

pub struct UsbInfo { pub slot: u8, pub speed: &'static str, pub port: u8, pub route: u32, pub keyboard: bool, pub mouse: bool, pub hub_ports: u8, pub desc: String }

impl Xhci {
    /// (IMAN of interrupter 0, USBSTS): what the interrupt handler acknowledges.
    pub fn ack_regs(&self) -> (u64, u64) { (self.rt + IMAN, self.op + USBSTS) }

    fn op_r(&self, o: u64) -> u32 { rd(self.op + o) }
    fn op_w(&self, o: u64, v: u32) { wr(self.op + o, v) }
    fn portsc(&self, port: u8) -> u32 { self.op_r(PORTSC + 0x10 * (port as u64 - 1)) }
    /// Write PORTSC without disturbing anything (RW1C change bits and PED stay as they
    /// are unless named in `set`).
    fn portsc_set(&self, port: u8, set: u32) {
        let v = self.portsc(port);
        self.op_w(PORTSC + 0x10 * (port as u64 - 1), (v & (PS_RO | PS_RWS)) | set);
    }
    fn ring_doorbell(&self, slot: u8, target: u32) { wr(self.db + 4 * slot as u64, target) }

    pub fn devices(&self) -> Vec<UsbInfo> {
        self.devices.iter().map(|d| UsbInfo {
            slot: d.slot, speed: speed_name(d.speed), port: d.root_port, route: d.route,
            keyboard: d.hid.iter().any(|h| h.is_keyboard()), mouse: d.hid.iter().any(|h| h.is_mouse()),
            hub_ports: d.hub_ports, desc: d.desc.clone(),
        }).collect()
    }

    pub fn init(pdev: Device, index: usize, base: u64) -> Result<Xhci, &'static str> {
        let caplen = rd(base + CAPLENGTH) & 0xFF;
        let hcs1 = rd(base + HCSPARAMS1);
        let hcs2 = rd(base + HCSPARAMS2);
        let hcc1 = rd(base + HCCPARAMS1);
        let op = base + caplen as u64;
        let mut x = Xhci {
            index, pci: pdev, base, op, rt: base + (rd(base + RTSOFF) & !0x1F) as u64, db: base + (rd(base + DBOFF) & !3) as u64,
            ctx: if hcc1 & 1 << 2 != 0 { 64 } else { 32 },
            max_slots: (hcs1 & 0xFF).min(32) as u8, max_ports: (hcs1 >> 24) as u8, port_major: Vec::new(),
            dev: DmaDevice::new("xhci", Some(pdev)).with_mask_bits(if hcc1 & 1 != 0 { 64 } else { 32 }),
            dcbaa: (0, 0), cmd: Ring { virt: 0, bus: 0, enq: 0, cycle: true }, evt: (0, 0), evt_deq: 0, evt_cycle: true,
            scratch: (0, 0), devices: Vec::new(), irq: String::new(), has_irq: false, port_events: 0, new_disks: Vec::new(),
        };
        // Which ports are USB 2 and which USB 3 (Supported Protocol capabilities).
        x.port_major = alloc::vec![0; x.max_ports as usize];
        for (off, id) in ext_caps(base) {
            if id != 2 { continue; }
            let major = (rd(base + off) >> 24) as u8;
            let d2 = rd(base + off + 8);
            let (first, count) = ((d2 & 0xFF) as usize, ((d2 >> 8) & 0xFF) as usize);
            for p in first..first + count { if (1..=x.max_ports as usize).contains(&p) { x.port_major[p - 1] = major; } }
        }
        // 2. Stop and reset.
        x.op_w(USBCMD, x.op_r(USBCMD) & !(CMD_RS | CMD_INTE));
        if !wait(|| x.op_r(USBSTS) & STS_HCH != 0, 50) { return Err("controller won't halt"); }
        x.op_w(USBCMD, CMD_HCRST);
        crate::time::delay_ms(1); // some Intel controllers hang if read right after HCRST
        if !wait(|| x.op_r(USBCMD) & CMD_HCRST == 0 && x.op_r(USBSTS) & STS_CNR == 0, 1000) { return Err("controller reset timed out"); }
        if x.op_r(PAGESIZE) & 1 == 0 { return Err("controller doesn't do 4 KiB pages"); }
        // 3. Data structures.
        let alloc = |dev: &DmaDevice, n: usize| -> Result<(u64, BusAddr), &'static str> {
            let m = dma::dma_alloc_coherent(dev, n, false).map_err(|_| "out of DMA memory")?;
            unsafe { core::ptr::write_bytes(m.0 as *mut u8, 0, n) };
            Ok(m)
        };
        x.dcbaa = alloc(&x.dev, 4096)?;
        let scratchpads = ((hcs2 >> 21) & 0x1F) << 5 | (hcs2 >> 27);
        if scratchpads > 0 {
            let arr = alloc(&x.dev, 4096)?;
            for i in 0..scratchpads.min(512) as u64 {
                let page = alloc(&x.dev, 4096)?;
                unsafe { write_volatile((arr.0 + 8 * i) as *mut u64, page.1) };
            }
            unsafe { write_volatile(x.dcbaa.0 as *mut u64, arr.1) };
        }
        x.cmd = Ring::new(&x.dev)?;
        x.evt = alloc(&x.dev, RING_TRBS * 16)?;
        let erst = alloc(&x.dev, 64)?;
        unsafe {
            write_volatile(erst.0 as *mut u64, x.evt.1);
            write_volatile((erst.0 + 8) as *mut u32, RING_TRBS as u32);
        }
        x.scratch = alloc(&x.dev, 4096)?;
        x.op_w(CONFIG, (x.op_r(CONFIG) & !0xFF) | x.max_slots as u32);
        let dcbaap = x.dcbaa.1;
        x.op_w(DCBAAP, dcbaap as u32);
        x.op_w(DCBAAP + 4, (dcbaap >> 32) as u32);
        let crcr = x.cmd.bus | 1;
        x.op_w(CRCR, crcr as u32);
        x.op_w(CRCR + 4, (crcr >> 32) as u32);
        wr(x.rt + ERSTSZ, 1);
        wr(x.rt + ERDP, x.evt.1 as u32);
        wr(x.rt + ERDP + 4, (x.evt.1 >> 32) as u32);
        wr(x.rt + ERSTBA, erst.1 as u32);
        wr(x.rt + ERSTBA + 4, (erst.1 >> 32) as u32);
        wr(x.rt + IMOD, 1000); // at most one interrupt per 250 us (250 ns units)
        // 4. Interrupts, then run.
        x.irq = super::setup_irq(&pdev);
        x.has_irq = !x.irq.starts_with("no interrupt");
        wr(x.rt + IMAN, 1 << 1 | 1); // IE, clear IP
        x.op_w(USBSTS, STS_EINT);
        x.op_w(USBCMD, CMD_RS | CMD_INTE);
        if !wait(|| x.op_r(USBSTS) & STS_HCH == 0, 100) { return Err("controller won't start"); }
        let ver = rd(base) >> 16;
        serial_println!("[xhci] {}: {:04x}:{:04x} xHCI {:x}.{:02x}, {} slots, {} ports ({}), {}-byte contexts, {} scratchpads, {}",
            index, pdev.vendor, pdev.device, ver >> 8, ver & 0xFF, x.max_slots, x.max_ports,
            x.port_major.iter().map(|m| if *m >= 3 { '3' } else if *m == 2 { '2' } else { '?' }).collect::<String>(),
            x.ctx, scratchpads, x.irq);
        Ok(x)
    }

    // ---------- events ----------

    fn next_event(&mut self) -> Option<[u32; 4]> {
        let p = (self.evt.0 + self.evt_deq as u64 * 16) as *const u32;
        let d3 = unsafe { read_volatile(p.add(3)) };
        if d3 & 1 != self.evt_cycle as u32 { return None; }
        core::sync::atomic::fence(Ordering::SeqCst);
        let t = unsafe { [read_volatile(p), read_volatile(p.add(1)), read_volatile(p.add(2)), d3] };
        self.evt_deq += 1;
        if self.evt_deq == RING_TRBS { self.evt_deq = 0; self.evt_cycle = !self.evt_cycle; }
        Some(t)
    }

    /// Tell the controller how far we've read, clearing Event Handler Busy.
    fn ack_events(&self) {
        let p = self.evt.1 + self.evt_deq as u64 * 16 | 1 << 3;
        wr(self.rt + ERDP, p as u32);
        wr(self.rt + ERDP + 4, (p >> 32) as u32);
    }

    /// Handle an event nobody is waiting for: keyboard and mouse reports, port changes.
    fn dispatch(&mut self, e: Event) -> u8 {
        match e.ty {
            EV_TRANSFER => {
                let now = crate::interrupts::TICKS.load(Ordering::Relaxed);
                let Some(d) = self.devices.iter_mut().find(|d| d.slot == e.slot) else { return 0 };
                let slot = d.slot;
                let Some(k) = d.hid.iter_mut().find(|h| h.dci == e.ep) else { return 0 };
                let mut action = 0;
                if e.code == CC_SUCCESS || e.code == CC_SHORT_PACKET {
                    let n = (k.len as u32).saturating_sub(e.len) as usize;
                    // Report-protocol mice can send more than a boot report's 8 bytes.
                    let mut rep = [0u8; 64];
                    let n = n.min(64);
                    unsafe { core::ptr::copy_nonoverlapping(k.buf.0 as *const u8, rep.as_mut_ptr(), n) };
                    REPORTS.fetch_add(1, Ordering::Relaxed);
                    match &mut k.kind {
                        HidKind::Keyboard { prev, dec, input } => {
                            let input = *input;
                            action = hid::process_report(prev, &rep[..n], now, input, &mut |b| {
                                let mut a = 0;
                                for &b in dec.feed(b, input).bytes() { a |= crate::task::keyboard::feed_scancode(b); }
                                a
                            });
                        }
                        HidKind::Mouse { input, layout } => {
                            let r = match layout { Some(l) => l.decode(&rep[..n]), None => hid::mouse_report(&rep[..n]) };
                            if let (Some(h), Some(r)) = (input, r) { h.report_mouse(r); }
                        }
                    }
                } else {
                    serial_println!("[xhci] HID slot {} endpoint {}: transfer error {}", slot, e.ep, e.code);
                }
                // Next report.
                let dci = k.dci;
                k.ring.push([k.buf.1 as u32, (k.buf.1 >> 32) as u32, k.len as u32, TRB_NORMAL << 10 | 1 << 5 | 1 << 2]);
                self.ring_doorbell(slot, dci as u32);
                action
            }
            EV_PORT_STATUS => {
                if (1..=64).contains(&e.port) { self.port_events |= 1 << (e.port - 1); }
                0
            }
            _ => 0,
        }
    }

    /// Process every pending event (interrupt handler / polling task).
    pub fn poll(&mut self) -> u8 {
        let mut action = 0;
        let mut any = false;
        while let Some(t) = self.next_event() {
            any = true;
            action |= self.dispatch(Event::parse(t));
        }
        if any { self.ack_events(); }
        wr(self.rt + IMAN, rd(self.rt + IMAN) | 1); // clear IP (INTx; MSI clears it itself)
        self.op_w(USBSTS, STS_EINT);
        action
    }

    /// Wait for an event matching `want`, dispatching others meanwhile.
    ///
    /// Spins for the first ~100 us (most completions are that quick), then sleeps until
    /// the next xHCI interrupt (`usb::EVENT_WQ`), so a slow stick doesn't keep a CPU busy
    /// for the length of a transfer. It keeps spinning where it can't sleep: before the
    /// scheduler runs, with interrupts off or in atomic context (the panic log), or when
    /// the controller has no interrupt.
    fn wait_event(&mut self, ms: u64, want: impl Fn(&Event) -> bool) -> Option<Event> {
        use crate::drivers::usb::{EVENT_WQ, IRQ_SEQ};
        let end = crate::time::tsc_deadline_ms(ms);
        let spin_until = crate::time::tsc_deadline_us(100);
        let can_sleep = self.has_irq && crate::process::sched_running() && !crate::sync::percpu::in_atomic()
            && x86_64::instructions::interrupts::are_enabled();
        loop {
            let seq = IRQ_SEQ.load(Ordering::Acquire);
            while let Some(t) = self.next_event() {
                let e = Event::parse(t);
                self.ack_events();
                if want(&e) { return Some(e); }
                self.dispatch(e);
            }
            if crate::time::tsc_passed(end) { return None; }
            if can_sleep && crate::time::tsc_passed(spin_until) {
                // At most 2 ms per sleep: an interrupt lost to moderation can't stall us.
                EVENT_WQ.wait_event_timeout(|| IRQ_SEQ.load(Ordering::Acquire) != seq, 2_000_000);
            } else {
                crate::sync::cpu_relax();
            }
        }
    }

    /// Run a command; Ok(slot id from the completion) or the completion code.
    fn command(&mut self, t: [u32; 4]) -> Result<u8, u32> {
        let addr = self.cmd.push(t);
        self.ring_doorbell(0, 0);
        match self.wait_event(3000, |e| e.ty == EV_COMMAND && e.ptr == addr) {
            Some(e) if e.code == CC_SUCCESS => Ok(e.slot),
            Some(e) => Err(e.code),
            None => Err(0),
        }
    }

    // ---------- contexts ----------

    fn in_ctx(&self, d: &UsbDev, i: u64) -> *mut u32 { (d.input.0 + i * self.ctx) as *mut u32 }
    fn out_ctx(&self, d: &UsbDev, i: u64) -> *mut u32 { (d.output.0 + i * self.ctx) as *mut u32 }

    /// Clear the input context and set its add flags.
    fn input_reset(&self, d: &UsbDev, add: u32) {
        unsafe { core::ptr::write_bytes(d.input.0 as *mut u8, 0, 33 * self.ctx as usize) };
        unsafe { write_volatile(self.in_ctx(d, 0).add(1), add) };
    }

    // ---------- control transfers ----------

    /// A control transfer on `d`'s EP0. `data` is copied in (OUT) or out (IN).
    fn control(&mut self, di: usize, req_type: u8, req: u8, value: u16, index: u16, data: &mut [u8]) -> Result<usize, &'static str> {
        let len = data.len().min(4096);
        let dir_in = req_type & 0x80 != 0;
        if !dir_in && len > 0 { unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.scratch.0 as *mut u8, len) }; }
        let trt = if len == 0 { 0 } else if dir_in { 3 } else { 2 };
        let scratch = self.scratch.1;
        let d = &mut self.devices[di];
        let slot = d.slot;
        d.ep0.push([req_type as u32 | (req as u32) << 8 | (value as u32) << 16, index as u32 | (len as u32) << 16, 8,
            TRB_SETUP << 10 | 1 << 6 | trt << 16]);
        if len > 0 {
            d.ep0.push([scratch as u32, (scratch >> 32) as u32, len as u32, TRB_DATA << 10 | (dir_in as u32) << 16]);
        }
        let status_in = len == 0 || !dir_in;
        let st = d.ep0.push([0, 0, 0, TRB_STATUS << 10 | 1 << 5 | (status_in as u32) << 16]);
        self.ring_doorbell(slot, 1);
        let e = self.wait_event(1000, |e| e.ty == EV_TRANSFER && e.slot == slot && e.ep == 1).ok_or("control transfer timed out")?;
        match e.code {
            CC_SUCCESS | CC_SHORT_PACKET => {}
            CC_STALL => { self.recover_ep0(di); return Err("device stalled the request"); }
            _ => { self.recover_ep0(di); return Err("control transfer failed"); }
        }
        // A short data stage reports the residue on its own event (then status follows).
        let mut got = len;
        if e.ptr != st {
            got = len - (e.len as usize).min(len);
            let _ = self.wait_event(200, |x| x.ty == EV_TRANSFER && x.slot == slot && x.ep == 1 && x.ptr == st);
        }
        if dir_in && got > 0 { unsafe { core::ptr::copy_nonoverlapping(self.scratch.0 as *const u8, data.as_mut_ptr(), got) }; }
        Ok(got)
    }

    /// EP0 halted (STALL or error): Reset Endpoint, then move its dequeue pointer past
    /// whatever was left on the ring.
    fn recover_ep0(&mut self, di: usize) {
        let slot = self.devices[di].slot;
        let _ = self.command([0, 0, 0, TRB_RESET_EP << 10 | 1 << 16 | (slot as u32) << 24]);
        let dq = self.devices[di].ep0.dequeue_ptr();
        let _ = self.command([dq as u32, (dq >> 32) as u32, 0, TRB_SET_TR_DEQUEUE << 10 | 1 << 16 | (slot as u32) << 24]);
    }

    fn get_descriptor(&mut self, di: usize, ty: u8, idx: u8, buf: &mut [u8]) -> Result<usize, &'static str> {
        self.control(di, 0x80, 6, (ty as u16) << 8 | idx as u16, 0, buf)
    }

    // ---------- enumeration ----------

    /// Reset a root port and return the speed of what's attached, if anything.
    fn reset_root_port(&self, port: u8) -> Option<u8> {
        let sc = self.portsc(port);
        if sc & PS_CCS == 0 { return None; }
        let usb3 = self.port_major.get(port as usize - 1).copied().unwrap_or(0) >= 3;
        if usb3 {
            // USB 3 links train on their own; enabled means ready.
            if !wait(|| self.portsc(port) & PS_PED != 0, 300) {
                self.portsc_set(port, PS_WPR);
                wait(|| self.portsc(port) & (PS_WRC | PS_PRC) != 0, 500);
            }
        } else {
            self.portsc_set(port, PS_PR);
            wait(|| self.portsc(port) & PS_PRC != 0 && self.portsc(port) & PS_PR == 0, 500);
        }
        self.portsc_set(port, self.portsc(port) & PS_CHANGES); // acknowledge the change bits
        let sc = self.portsc(port);
        if sc & PS_PED == 0 || sc & PS_CCS == 0 { return None; }
        crate::time::delay_ms(10); // reset recovery before the first request
        Some(((sc >> 10) & 0xF) as u8)
    }

    /// Enumerate every connected root port (boot).
    pub fn scan_ports(&mut self) {
        for p in 1..=self.max_ports {
            let sc = self.portsc(p);
            if sc & PS_PP == 0 { self.portsc_set(p, PS_PP); }
        }
        crate::time::delay_ms(20);
        for p in 1..=self.max_ports {
            self.port_events &= !(1 << (p - 1));
            self.attach_root_port(p);
        }
    }

    fn attach_root_port(&mut self, port: u8) {
        let Some(speed) = self.reset_root_port(port) else { return };
        match self.enumerate(port, 0, speed, None, true) {
            Ok(()) => {}
            Err(e) => serial_println!("[xhci] {}: port {}: {}", self.index, port, e),
        }
    }

    /// Root-port connects/disconnects noticed since boot (called by the usb task).
    pub fn handle_port_changes(&mut self) {
        let pending = core::mem::take(&mut self.port_events);
        for p in 1..=self.max_ports {
            if pending & 1 << (p - 1) == 0 { continue; }
            let sc = self.portsc(p);
            self.portsc_set(p, sc & PS_CSC);
            let have = self.devices.iter().any(|d| d.root_port == p);
            if sc & PS_CCS != 0 && !have {
                serial_println!("[xhci] {}: port {}: connect", self.index, p);
                self.attach_root_port(p);
            } else if sc & PS_CCS == 0 && have {
                serial_println!("[xhci] {}: port {}: disconnect", self.index, p);
                self.detach_root_port(p);
            }
        }
    }

    fn detach_root_port(&mut self, port: u8) {
        let gone: Vec<u8> = self.devices.iter().filter(|d| d.root_port == port).map(|d| d.slot).collect();
        for slot in gone {
            let _ = self.command([0, 0, 0, TRB_DISABLE_SLOT << 10 | (slot as u32) << 24]);
            unsafe { write_volatile((self.dcbaa.0 + 8 * slot as u64) as *mut u64, 0) };
            if let Some(di) = self.device_index(slot) { self.release_hid(di); }
            self.new_disks.retain(|&s| s != slot);
            self.devices.retain(|d| d.slot != slot);
        }
    }

    /// The device's keyboards stop repeating, its mice leave the input layer (their
    /// readers get ENODEV).
    fn release_hid(&mut self, di: usize) {
        for h in core::mem::take(&mut self.devices[di].hid) {
            match h.kind {
                HidKind::Keyboard { input, .. } => {
                    hid::cancel_repeat();
                    if let Some(i) = input { crate::drivers::input::unregister(i); }
                }
                HidKind::Mouse { input: Some(i), .. } => crate::drivers::input::unregister(i),
                HidKind::Mouse { input: None, .. } => {}
            }
        }
    }

    /// Address and configure one device. `tt`: (hub slot, hub port) when a low/full
    /// speed device sits behind a high-speed hub.
    fn enumerate(&mut self, root_port: u8, route: u32, speed: u8, tt: Option<(u8, u8)>, follow_hubs: bool) -> Result<(), &'static str> {
        let slot = self.command([0, 0, 0, TRB_ENABLE_SLOT << 10]).map_err(|_| "Enable Slot failed")?;
        if slot == 0 || slot > self.max_slots { return Err("controller returned a bad slot id"); }
        let alloc = |dev: &DmaDevice| -> Result<(u64, BusAddr), &'static str> {
            let m = dma::dma_alloc_coherent(dev, 4096, false).map_err(|_| "out of DMA memory")?;
            unsafe { core::ptr::write_bytes(m.0 as *mut u8, 0, 4096) };
            Ok(m)
        };
        let d = UsbDev {
            slot, speed, root_port, route, input: alloc(&self.dev)?, output: alloc(&self.dev)?, ep0: Ring::new(&self.dev)?,
            hid: Vec::new(), msc: None, hub_ports: 0, desc: String::new(),
        };
        unsafe { write_volatile((self.dcbaa.0 + 8 * slot as u64) as *mut u64, d.output.1) };
        let mps0: u32 = match speed { SPEED_LOW | SPEED_FULL => 8, SPEED_HIGH => 64, _ => 512 };
        // Input context: add slot (A0) and EP0 (A1).
        self.input_reset(&d, 0b11);
        let s = self.in_ctx(&d, 1);
        let e0 = self.in_ctx(&d, 2);
        unsafe {
            write_volatile(s, route & 0xF_FFFF | (speed as u32) << 20 | 1 << 27);
            write_volatile(s.add(1), (root_port as u32) << 16);
            if let Some((hs, hp)) = tt { write_volatile(s.add(2), hs as u32 | (hp as u32) << 8); }
            write_volatile(e0.add(1), 3 << 1 | 4 << 3 | mps0 << 16); // CErr 3, control, max packet
            let dq = d.ep0.dequeue_ptr();
            write_volatile(e0.add(2), dq as u32);
            write_volatile(e0.add(3), (dq >> 32) as u32);
            write_volatile(e0.add(4), 8); // average TRB length
        }
        let input = d.input.1;
        self.devices.push(d);
        let di = self.devices.len() - 1;
        if let Err(c) = self.command([input as u32, (input >> 32) as u32, 0, TRB_ADDRESS_DEVICE << 10 | (slot as u32) << 24]) {
            self.drop_device(di);
            serial_println!("[xhci] {}: Address Device failed, completion code {}", self.index, c);
            return Err("Address Device failed");
        }
        let r = self.configure(di, follow_hubs);
        if r.is_err() { self.drop_device(di); }
        r
    }

    fn drop_device(&mut self, di: usize) {
        let slot = self.devices[di].slot;
        let _ = self.command([0, 0, 0, TRB_DISABLE_SLOT << 10 | (slot as u32) << 24]);
        unsafe { write_volatile((self.dcbaa.0 + 8 * slot as u64) as *mut u64, 0) };
        self.release_hid(di);
        self.devices.remove(di);
    }

    fn configure(&mut self, di: usize, follow_hubs: bool) -> Result<(), &'static str> {
        let speed = self.devices[di].speed;
        // Full speed: learn EP0's real max packet size from the first 8 bytes.
        let mut dd = [0u8; 18];
        if speed == SPEED_FULL {
            self.get_descriptor(di, 1, 0, &mut dd[..8])?;
            let mps = dd[7] as u32;
            if mps != 8 && mps != 0 {
                let d = &self.devices[di];
                self.input_reset(d, 0b10);
                let e0 = self.in_ctx(d, 2);
                let out_e0 = self.out_ctx(d, 1);
                unsafe {
                    for i in 0..5 { write_volatile(e0.add(i), read_volatile(out_e0.add(i))); }
                    write_volatile(e0.add(1), (read_volatile(e0.add(1)) & 0xFFFF) | mps << 16);
                }
                let (input, slot) = (d.input.1, d.slot);
                self.command([input as u32, (input >> 32) as u32, 0, TRB_EVALUATE_CTX << 10 | (slot as u32) << 24])
                    .map_err(|_| "Evaluate Context (max packet) failed")?;
            }
        }
        self.get_descriptor(di, 1, 0, &mut dd)?;
        let (class, vid, pid) = (dd[4], u16::from_le_bytes([dd[8], dd[9]]), u16::from_le_bytes([dd[10], dd[11]]));
        let mut hdr = [0u8; 9];
        self.get_descriptor(di, 2, 0, &mut hdr)?;
        let total = (u16::from_le_bytes([hdr[2], hdr[3]]) as usize).clamp(9, 1024);
        let mut cfg = alloc::vec![0u8; total];
        let got = self.get_descriptor(di, 2, 0, &mut cfg)?;
        cfg.truncate(got);
        let cfg_value = cfg[5];
        let bcd_device = u16::from_le_bytes([dd[12], dd[13]]);
        // Walk interfaces/endpoints: boot keyboards and mice, mass storage, or a hub.
        let mut hids: Vec<HidDesc> = Vec::new();
        let mut hub = class == 9;
        // The current interface's boot protocol (1 keyboard, 2 mouse), if it's one.
        let (mut cur_if, mut cur_hid, mut cur_msc) = (0u8, None::<u8>, false);
        // Its report descriptor's length, from the HID descriptor (0 if none was seen).
        let mut cur_rdesc = 0u16;
        let mut msc = storage::MscDesc::default();
        let mut i = 0;
        while i + 2 <= cfg.len() {
            let (len, ty) = (cfg[i] as usize, cfg[i + 1]);
            if len < 2 || i + len > cfg.len() { break; }
            let b = &cfg[i..i + len];
            match ty {
                4 if len >= 9 => {
                    cur_if = b[2];
                    // HID (3), boot subclass (1), keyboard or mouse; alternate setting 0.
                    cur_hid = (b[3] == 0 && b[5] == 3 && b[6] == 1 && matches!(b[7], 1 | 2)).then_some(b[7]);
                    cur_rdesc = 0;
                    // SCSI transparent command set (6) over bulk-only transport (0x50).
                    cur_msc = b[3] == 0 && b[5] == 8 && b[6] == 6 && b[7] == 0x50 && msc.iface.is_none();
                    if cur_msc { msc.iface = Some(cur_if); }
                    if b[5] == 9 { hub = true; }
                }
                // HID descriptor: the class descriptors that follow; the report one (0x22).
                0x21 if len >= 9 && cur_hid.is_some() => {
                    for d in b[6..].chunks_exact(3).take(b[5] as usize) {
                        if d[0] == 0x22 { cur_rdesc = u16::from_le_bytes([d[1], d[2]]); break; }
                    }
                }
                // The interface's first interrupt-IN endpoint.
                5 if len >= 7 && b[2] & 0x80 != 0 && b[3] & 3 == 3 && cur_hid.is_some()
                    && !hids.iter().any(|h| h.iface == cur_if) => {
                    hids.push(HidDesc { iface: cur_if, protocol: cur_hid.unwrap_or(0), ep: b[2],
                        mps: u16::from_le_bytes([b[4], b[5]]) & 0x7FF, interval: b[6], rdesc_len: cur_rdesc });
                }
                5 if len >= 7 && cur_msc && b[3] & 3 == 2 => {
                    let ep = (b[2], u16::from_le_bytes([b[4], b[5]]) & 0x7FF, 0u8);
                    if b[2] & 0x80 != 0 { msc.bulk_in.get_or_insert(ep); } else { msc.bulk_out.get_or_insert(ep); }
                    msc.last_in = b[2] & 0x80 != 0;
                }
                // SuperSpeed endpoint companion: max burst of the endpoint just before it.
                0x30 if len >= 6 && cur_msc => {
                    let slot = if msc.last_in { msc.bulk_in.as_mut() } else { msc.bulk_out.as_mut() };
                    if let Some(ep) = slot { ep.2 = b[2].min(15); }
                }
                _ => {}
            }
            i += len;
        }
        self.control(di, 0x00, 9, cfg_value as u16, 0, &mut [])?; // SET_CONFIGURATION
        let slot = self.devices[di].slot;
        let is_msc = msc.iface.is_some() && msc.bulk_in.is_some() && msc.bulk_out.is_some();
        let (kbds, mice) = (hids.iter().any(|h| h.protocol == 1), hids.iter().any(|h| h.protocol == 2));
        let what = match (kbds, mice) {
            (true, true) => "keyboard + mouse",
            (true, false) => "keyboard",
            (false, true) => "mouse",
            _ => if hub { "hub" } else if is_msc { "mass storage" } else { "device" },
        };
        self.devices[di].desc = alloc::format!("{:04x}:{:04x} {}", vid, pid, what);
        serial_println!("[usb] {}: slot {} port {} route {:#x}: {} ({} speed)", self.index, slot,
            self.devices[di].root_port, self.devices[di].route, self.devices[di].desc, speed_name(speed));
        if !hids.is_empty() {
            let ids = crate::drivers::input::InputId { bustype: crate::drivers::input::BUS_USB, vendor: vid, product: pid, version: bcd_device };
            // One interface failing (say the mouse half of a receiver) doesn't cost the
            // others.
            for h in hids {
                if let Err(e) = self.setup_hid(di, h, ids) {
                    serial_println!("[usb] {}: slot {}: HID interface {}: {}", self.index, slot, h.iface, e);
                }
            }
        } else if is_msc {
            // A stick that won't answer SCSI stays enumerated, just without a disk.
            if let Err(e) = self.setup_storage(di, &msc) {
                serial_println!("[usb] {}: slot {}: mass storage not usable: {}", self.index, slot, e);
            }
        } else if hub {
            if follow_hubs && speed != SPEED_SUPER { self.setup_hub(di)?; }
            else { serial_println!("[usb] {}: slot {}: hub not followed ({})", self.index, slot,
                if speed == SPEED_SUPER { "SuperSpeed hub" } else { "only one hub level" }); }
        }
        Ok(())
    }

    /// A mouse interface's layout from its report descriptor (GET_DESCRIPTOR(report)),
    /// if it has one we understand.
    fn mouse_layout(&mut self, di: usize, h: &HidDesc) -> Option<hid::MouseLayout> {
        let len = if h.rdesc_len == 0 { 512 } else { h.rdesc_len.min(4096) } as usize;
        let mut desc = alloc::vec![0u8; len];
        let got = self.control(di, 0x81, 6, 0x22 << 8, h.iface as u16, &mut desc).ok()?;
        hid::parse_mouse_layout(&desc[..got.min(len)])
    }

    /// Start a HID boot keyboard or mouse interface: keyboards in boot protocol, mice in
    /// report protocol when their report descriptor parses (for the wheel and the side
    /// buttons), else boot protocol; its interrupt-IN endpoint, the first transfer; a
    /// mouse is registered with the input layer.
    fn setup_hid(&mut self, di: usize, h: HidDesc, ids: crate::drivers::input::InputId) -> Result<(), &'static str> {
        let HidDesc { iface, protocol, ep, mps, interval, .. } = h;
        let layout = if protocol == 2 { self.mouse_layout(di, &h) } else { None };
        // SET_PROTOCOL: 1 report, 0 boot. Report is the default after configuration, but
        // set it anyway (some firmware leaves a device in boot protocol).
        let _ = self.control(di, 0x21, 0x0B, layout.is_some() as u16, iface as u16, &mut []);
        let _ = self.control(di, 0x21, 0x0A, 0, iface as u16, &mut []); // SET_IDLE(0): reports on change only
        let speed = self.devices[di].speed;
        let dci = (ep & 0xF) * 2 + 1;
        // Endpoint interval in 2^n * 125 us.
        let ivl = match speed {
            SPEED_HIGH | SPEED_SUPER | 5 => interval.clamp(1, 16) as u32 - 1,
            _ => (31 - ((interval.max(1) as u32) * 8).leading_zeros()).clamp(3, 10),
        };
        let ring = Ring::new(&self.dev)?;
        let buf = dma::dma_alloc_coherent(&self.dev, 64, false).map_err(|_| "out of DMA memory")?;
        let d = &self.devices[di];
        self.input_reset(d, 1 | 1 << dci);
        let s = self.in_ctx(d, 1);
        let out_s = self.out_ctx(d, 0);
        let e = self.in_ctx(d, 1 + dci as u64);
        unsafe {
            for i in 0..4 { write_volatile(s.add(i), read_volatile(out_s.add(i))); }
            // Context Entries: the highest endpoint in use (another interface's may be).
            let entries = (read_volatile(s) >> 27).max(dci as u32);
            write_volatile(s, (read_volatile(s) & !(0x1F << 27)) | entries << 27);
            write_volatile(s.add(3), 0);
            write_volatile(e, ivl << 16);
            write_volatile(e.add(1), 3 << 1 | 7 << 3 | (mps as u32) << 16); // CErr 3, interrupt IN
            let dq = ring.dequeue_ptr();
            write_volatile(e.add(2), dq as u32);
            write_volatile(e.add(3), (dq >> 32) as u32);
            write_volatile(e.add(4), 8 | (mps as u32) << 16); // average TRB length, max ESIT payload
        }
        let (input, slot) = (d.input.1, d.slot);
        self.command([input as u32, (input >> 32) as u32, 0, TRB_CONFIGURE_EP << 10 | (slot as u32) << 24])
            .map_err(|_| "Configure Endpoint (HID) failed")?;
        let len = mps.clamp(8, 64);
        // Where it is: controller, root port, hub port (route string), interface.
        let d = &self.devices[di];
        let mut phys = alloc::format!("usb-xhci{}-{}", self.index, d.root_port);
        if d.route & 0xF != 0 { let _ = core::fmt::Write::write_fmt(&mut phys, format_args!(".{}", d.route & 0xF)); }
        let _ = core::fmt::Write::write_fmt(&mut phys, format_args!("/input{}", iface));
        let keyboard = protocol == 1;
        let input = crate::drivers::input::register(if keyboard { hid::keyboard_info(ids, phys) } else { hid::mouse_info(ids, phys) });
        if input.is_none() { serial_println!("[usb] {}: slot {}: no room for another input device", self.index, slot); }
        let kind = if keyboard {
            HidKind::Keyboard { prev: [0; 8], dec: crate::drivers::input::kbd::Set1::new(), input }
        } else {
            HidKind::Mouse { input, layout }
        };
        let mut k = HidIn { dci, ring, buf, len, kind };
        k.ring.push([buf.1 as u32, (buf.1 >> 32) as u32, len as u32, TRB_NORMAL << 10 | 1 << 5 | 1 << 2]);
        self.devices[di].hid.push(k);
        self.ring_doorbell(slot, dci as u32);
        serial_println!("[usb] {}: slot {}: HID {} on endpoint {:#x}, interval 2^{} x 125 us", self.index, slot,
            match (protocol, layout) {
                (1, _) => "boot keyboard",
                (_, Some(l)) if l.wheel.is_some() => "mouse (report protocol, wheel)",
                (_, Some(_)) => "mouse (report protocol)",
                _ => "boot mouse",
            }, ep, ivl);
        Ok(())
    }

    fn setup_hub(&mut self, di: usize) -> Result<(), &'static str> {
        let mut hd = [0u8; 16];
        let n = self.control(di, 0xA0, 6, 0x29 << 8, 0, &mut hd)?; // GET_DESCRIPTOR(hub)
        if n < 7 { return Err("short hub descriptor"); }
        let ports = hd[2].min(15);
        let chars = u16::from_le_bytes([hd[3], hd[4]]);
        let pwr_ms = (hd[5] as u64 * 2).max(20);
        let speed = self.devices[di].speed;
        let mtt = false; // single TT (we never select the multi-TT alternate setting)
        // Tell the controller it's a hub: Configure Endpoint with only the slot context.
        {
            let d = &self.devices[di];
            self.input_reset(d, 1);
            let s = self.in_ctx(d, 1);
            let out_s = self.out_ctx(d, 0);
            unsafe {
                for i in 0..4 { write_volatile(s.add(i), read_volatile(out_s.add(i))); }
                write_volatile(s, read_volatile(s) | 1 << 26 | (mtt as u32) << 25);
                write_volatile(s.add(1), (read_volatile(s.add(1)) & 0x00FF_FFFF) | (ports as u32) << 24);
                if speed == SPEED_HIGH { write_volatile(s.add(2), (read_volatile(s.add(2)) & !(3 << 16)) | (((chars >> 5) & 3) as u32) << 16); }
                write_volatile(s.add(3), 0);
            }
            let (input, slot) = (d.input.1, d.slot);
            self.command([input as u32, (input >> 32) as u32, 0, TRB_CONFIGURE_EP << 10 | (slot as u32) << 24])
                .map_err(|_| "Configure Endpoint (hub) failed")?;
        }
        self.devices[di].hub_ports = ports;
        let (hub_slot, root_port) = (self.devices[di].slot, self.devices[di].root_port);
        serial_println!("[usb] {}: slot {}: hub with {} ports", self.index, hub_slot, ports);
        for p in 1..=ports as u16 { let _ = self.control(di, 0x23, 3, 8, p, &mut []); } // SET_FEATURE(PORT_POWER)
        crate::time::delay_ms(pwr_ms);
        for p in 1..=ports as u16 {
            let mut st = [0u8; 4];
            // The hub's index may have moved if an earlier child failed and was dropped.
            let Some(hi) = self.devices.iter().position(|d| d.slot == hub_slot) else { break };
            if self.control(hi, 0xA3, 0, 0, p, &mut st).is_err() { continue; }
            if st[0] & 1 == 0 { continue; } // nothing connected
            let _ = self.control(hi, 0x23, 3, 4, p, &mut []); // SET_FEATURE(PORT_RESET)
            let mut ok = false;
            for _ in 0..50 {
                crate::time::delay_ms(10);
                if self.control(hi, 0xA3, 0, 0, p, &mut st).is_err() { break; }
                if st[2] & 1 << 4 != 0 || (st[0] & 1 << 4 == 0 && st[0] & 2 != 0) { ok = st[0] & 2 != 0; break; }
            }
            let _ = self.control(hi, 0x23, 1, 20, p, &mut []); // CLEAR_FEATURE(C_PORT_RESET)
            let _ = self.control(hi, 0x23, 1, 16, p, &mut []); // CLEAR_FEATURE(C_PORT_CONNECTION)
            if !ok { serial_println!("[usb] hub slot {} port {}: reset failed", hub_slot, p); continue; }
            crate::time::delay_ms(10);
            let status = u16::from_le_bytes([st[0], st[1]]);
            let child = if status & 1 << 9 != 0 { SPEED_LOW } else if status & 1 << 10 != 0 { SPEED_HIGH } else { SPEED_FULL };
            let tt = (speed == SPEED_HIGH && child != SPEED_HIGH).then_some((hub_slot, p as u8));
            if let Err(e) = self.enumerate(root_port, p as u32 & 0xF, child, tt, false) {
                serial_println!("[usb] hub slot {} port {}: {}", hub_slot, p, e);
            }
        }
        Ok(())
    }

    pub fn keyboards(&self) -> usize { self.devices.iter().flat_map(|d| &d.hid).filter(|h| h.is_keyboard()).count() }
    pub fn mice(&self) -> usize { self.devices.iter().flat_map(|d| &d.hid).filter(|h| h.is_mouse()).count() }

    /// Index of the device in `slot`, if it is still attached.
    fn device_index(&self, slot: u8) -> Option<usize> { self.devices.iter().position(|d| d.slot == slot) }
}
