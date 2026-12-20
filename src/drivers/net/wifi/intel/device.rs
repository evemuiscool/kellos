//! The card itself: starting its firmware, the rings shared with it, and what the WiFi
//! stack wants of it put into commands. Registers are behind a trait so that
//! tools/wifi-test can run this against a simulated card.
use super::fw::{calibration, Firmware};
use super::msg::{self, *};
use crate::dma::{dma_alloc_coherent, DmaDevice};
use crate::drivers::net::wifi::wait_us;
use crate::net::wifi::frame::{self, Channel, Mac, BROADCAST, IE_SSID};
use crate::net::wifi::station::{Link, RxFrame, TxFrame};
use crate::time::{monotonic_ns, udelay};
use crate::timer::msleep;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

// ---------------- registers ----------------

const HW_IF_CONFIG: u32 = 0x000;
const NIC_READY: u32 = 1 << 22;
const PREPARE: u32 = 1 << 27;
const WAKE_FROM_L1A: u32 = 1 << 19;
const INT_COALESCING: u32 = 0x004;
const RESET: u32 = 0x020;
const SW_RESET: u32 = 1 << 7;
const MASTER_DISABLED: u32 = 1 << 8;
const STOP_MASTER: u32 = 1 << 9;
const GP_CNTRL: u32 = 0x024;
const CLOCK_READY: u32 = 1 << 0;
const INIT_DONE: u32 = 1 << 2;
const ACCESS_REQUEST: u32 = 1 << 3;
const GOING_TO_SLEEP: u32 = 1 << 4;
const RADIO_ALLOWED: u32 = 1 << 27;
const HW_REV: u32 = 0x028;
const GIO: u32 = 0x03C;
const CONTEXT_INFO: u32 = 0x040;
const DRV_GP1_CLEAR: u32 = 0x05C;
const MBOX_SET: u32 = 0x088;
const HW_RF_ID: u32 = 0x09C;
const SHADOW_REGS: u32 = 0x0A8;
const LTR_LONG: u32 = 0x0D4;
const LTR_LAST: u32 = 0x0DC;
const GIO_CHICKEN: u32 = 0x100;
const CONTEXT_INFO_3: u32 = 0x118;
const LOADER_ADDR: u32 = 0x120;
const LOADER_SIZE: u32 = 0x128;
const HPET_MEM: u32 = 0x240;
const LINK_POWER: u32 = 0x250;
const MAC_ADDR: u32 = 0x380;
const MEM_READ_ADDR: u32 = 0x40C;
const MEM_READ_DATA: u32 = 0x41C;
const PRPH_WRITE_ADDR: u32 = 0x444;
const PRPH_READ_ADDR: u32 = 0x448;
const PRPH_WRITE_DATA: u32 = 0x44C;
const PRPH_READ_DATA: u32 = 0x450;
/// Queue and the index of its next entry to fill: there is something to send.
const WRITE_POINTER: u32 = 0x460;
const RX_WRITE_POINTER: u32 = 0x1C80;
const HW_CAUSES: u32 = 0x2808;
const CAUSE_LOADER: u32 = 1 << 1;
const CAUSE_RESET_DONE: u32 = 1 << 2;

// Internal ones ("periphery").
const SB_CPU_STATUS: [u32; 2] = [0xA0_38C0, 0xA0_38C4];
const HPM_DEBUG: u32 = 0xA0_3440;
const PERSISTENCE: u32 = 1 << 12;
const WRITE_PROTECT: u32 = 0xA0_4D00;
const CHICKEN: u32 = 0xA0_5C00;
const MSI_ENABLE: u32 = 1 << 24;
const DOORBELL: u32 = 0xA0_5C04;
const SET_NMI: u32 = 0xA0_5C10;
const CPU_RUN: u32 = 0xA0_5C44;

// Causes of interrupts.
pub const IRQ_ALIVE: u32 = 1 << 0;
const IRQ_WAKEUP: u32 = 1 << 1;
pub const IRQ_SW_RX: u32 = 1 << 3;
const IRQ_RF_KILL: u32 = 1 << 7;
const IRQ_SW_ERROR: u32 = 1 << 25;
pub const IRQ_TX: u32 = 1 << 27;
const IRQ_RX_PERIODIC: u32 = 1 << 28;
const IRQ_HW_ERROR: u32 = 1 << 29;
pub const IRQ_RX: u32 = 1 << 31;
const IRQS_LOADING: u32 = IRQ_ALIVE | IRQ_RX;
const IRQS: u32 = IRQ_ALIVE | IRQ_WAKEUP | IRQ_SW_RX | IRQ_RF_KILL | IRQ_SW_ERROR | IRQ_TX | IRQ_RX_PERIODIC | IRQ_HW_ERROR | IRQ_RX;

pub trait Regs: Send {
    fn r32(&self, r: u32) -> u32;
    fn w32(&self, r: u32, v: u32);
    fn w8(&self, r: u32, v: u8);
    /// Which interrupts to have (0: none).
    fn set_irqs(&self, mask: u32);
    /// Causes of the interrupts since the last call.
    fn causes(&self) -> u32;
}

// ---------------- memory ----------------

#[derive(Clone, Copy, Default)]
struct Mem { virt: u64, bus: u64, len: usize }
impl Mem {
    /// Below 4 GiB: none may cross a multiple of that.
    fn new(dma: &DmaDevice, len: usize) -> Result<Mem, String> {
        let (virt, bus) = dma_alloc_coherent(dma, len, true).map_err(|_| String::from("no memory for DMA"))?;
        Ok(Mem { virt, bus, len })
    }
    fn at(self, off: usize) -> Mem { assert!(off <= self.len); Mem { virt: self.virt + off as u64, bus: self.bus + off as u64, len: self.len - off } }
    fn write(self, b: &[u8]) { assert!(b.len() <= self.len); unsafe { core::ptr::copy_nonoverlapping(b.as_ptr(), self.virt as *mut u8, b.len()) } }
    fn read(self, len: usize) -> Vec<u8> { assert!(len <= self.len); unsafe { core::slice::from_raw_parts(self.virt as *const u8, len) }.to_vec() }
    fn clear(self) { unsafe { core::ptr::write_bytes(self.virt as *mut u8, 0, self.len) } }
    fn get16(self, off: usize) -> u16 { unsafe { read_volatile(self.at(off).virt as *const u16) } }
    fn get32(self, off: usize) -> u32 { unsafe { read_volatile(self.at(off).virt as *const u32) } }
    fn put16(self, off: usize, v: u16) { unsafe { write_volatile(self.at(off).virt as *mut u16, v) } }
    fn put64(self, off: usize, v: u64) { unsafe { write_volatile(self.at(off).virt as *mut u64, v) } }
}

/// A buffer allocated once: starting again reuses it.
fn kept(slot: &mut Option<Mem>, dma: &DmaDevice, len: usize) -> Result<Mem, String> {
    if let Some(m) = *slot { if m.len >= len { m.clear(); return Ok(m); } }
    let m = Mem::new(dma, len)?;
    *slot = Some(m);
    Ok(m)
}

// ---------------- rings ----------------

/// Descriptors of a transmit queue, of 256 bytes: up to 25 pieces of an entry.
const TFD: usize = 256;
/// A command or frame takes a page: its first 20 bytes by themselves (the card may write
/// there), the rest of the command, and what follows a frame's header.
const PAGE: usize = 4096;
const FIRST: usize = 20;
const COMMAND: usize = 64;
const PAYLOAD: usize = 256;
const QUEUE: usize = 256;

struct Queue {
    id: u16,
    entries: usize,
    tfds: Mem,
    /// For the scheduler: the length of each frame.
    counts: Mem,
    bufs: Vec<Mem>,
    /// Indices the card counts in; entries are these modulo `entries`.
    wrap: u16,
    write: u16,
    read: u16,
}

impl Queue {
    fn new(dma: &DmaDevice, entries: usize, bufs: usize, ax210: bool) -> Result<Queue, String> {
        Ok(Queue {
            id: 0, entries, tfds: Mem::new(dma, entries * TFD)?, counts: Mem::new(dma, 2048)?,
            bufs: (0..bufs).map(|_| Mem::new(dma, PAGE)).collect::<Result<_, _>>()?,
            wrap: if ax210 { 0xFFFF } else { 0xFF }, write: 0, read: 0,
        })
    }
    fn reset(&mut self) { self.tfds.clear(); self.counts.clear(); self.write = 0; self.read = 0; }
    fn waiting(&self) -> usize { (self.write.wrapping_sub(self.read) & self.wrap) as usize }
    fn has_room(&self) -> bool { self.waiting() < self.bufs.len() }
    fn slot(&self) -> usize { self.write as usize % self.entries }
    fn sequence(&self) -> u16 { (self.id & 0x1F) << 8 | self.slot() as u16 & 0xFF }

    /// Describe the entry that comes next and tell the card.
    fn push(&mut self, regs: &impl Regs, command: &[u8], payload: &[u8]) {
        let buf = self.bufs[self.write as usize % self.bufs.len()];
        let first = command.len().min(FIRST);
        buf.write(&command[..first]);
        buf.at(COMMAND).write(command);
        let mut pieces = vec![(buf.bus, first)];
        if command.len() > first { pieces.push((buf.bus + (COMMAND + first) as u64, command.len() - first)); }
        if !payload.is_empty() {
            assert!(COMMAND + command.len() <= PAYLOAD);
            buf.at(PAYLOAD).write(payload);
            pieces.push((buf.bus + PAYLOAD as u64, payload.len()));
        }
        let mut tfd = Msg::new().u16(pieces.len() as u16);
        for (addr, len) in pieces { tfd = tfd.u16(len as u16).u64(addr); }
        self.tfds.at(self.slot() * TFD).write(&tfd.to(TFD).0);
        fence(Ordering::SeqCst);
        self.write = self.write.wrapping_add(1) & self.wrap;
        regs.w32(WRITE_POINTER, (self.id as u32) << 16 | self.write as u32);
    }

    /// The length of the frame that comes next, and how much of its descriptor (of three
    /// pieces at most) to fetch, in 64-byte units less one: none more.
    fn count(&self, len: usize, ax210: bool) { self.counts.put16(self.slot() * 2, if ax210 { len } else { len.div_ceil(4) } as u16); }

    /// The card is done with entries before `index`.
    fn done(&mut self, index: u16) {
        let index = index & self.wrap;
        if (index.wrapping_sub(self.read) & self.wrap) as usize <= self.waiting() { self.read = index; }
    }
}

const RX: usize = 512;
/// Fewer buffers than entries, so that a full ring doesn't look empty. The card takes
/// new ones by the 8.
const RX_BUFS: usize = RX - 8;

/// Received frames and messages: buffers given to the card in one ring, and returned by
/// number (from 1) in another.
struct RxRing { free: Mem, used: Mem, filled: Mem, bufs: Vec<Mem>, write: usize, read: usize, ax210: bool }

impl RxRing {
    fn new(dma: &DmaDevice, ax210: bool) -> Result<RxRing, String> {
        Ok(RxRing {
            free: Mem::new(dma, RX * 16)?, used: Mem::new(dma, RX * 32)?, filled: Mem::new(dma, 64)?,
            bufs: (0..RX_BUFS).map(|_| Mem::new(dma, PAGE)).collect::<Result<_, _>>()?, write: 0, read: 0, ax210,
        })
    }
    fn reset(&mut self) {
        for m in [self.free, self.used, self.filled] { m.clear(); }
        self.write = 0;
        self.read = 0;
        for i in 0..RX_BUFS { self.give(i); }
    }
    fn give(&mut self, buf: usize) {
        let (bus, id) = (self.bufs[buf].bus, buf as u64 + 1);
        if self.ax210 {
            self.free.put64(self.write * 16, id);
            self.free.put64(self.write * 16 + 8, bus);
        } else {
            self.free.put64(self.write * 8, bus | id); // buffers are whole pages
        }
        self.write = (self.write + 1) % RX;
    }
    fn tell(&self, regs: &impl Regs) {
        fence(Ordering::SeqCst);
        regs.w32(RX_WRITE_POINTER, self.write as u32 & !7);
    }
    /// The next filled buffer's number and whether the next one continues it. Err: the
    /// card returned one it doesn't have.
    fn next(&mut self) -> Result<Option<(usize, bool)>, ()> {
        if self.filled.get16(0) as usize % RX == self.read { return Ok(None); }
        fence(Ordering::Acquire);
        let (id, more) = if self.ax210 {
            let d = self.used.at(self.read * 32);
            (d.get16(4) as usize, d.get16(6) & 1 != 0)
        } else {
            (self.used.get32(self.read * 4) as usize & 0xFFF, false)
        };
        self.read = (self.read + 1) % RX;
        if id == 0 || id > RX_BUFS { return Err(()); }
        Ok(Some((id - 1, more)))
    }
}

/// A message or frame from the card.
struct Packet { group: u8, cmd: u8, sequence: u16, data: Vec<u8> }

/// Take a buffer apart. The AX210 puts one packet in each.
fn packets(buf: &[u8], one: bool) -> Vec<Packet> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(head) = le32(buf, at) {
        if head == 0x5555_0000 { break; } // nothing more
        let len = (head & 0x3FFF) as usize;
        let Some(p) = buf.get(at + 4..at + 4 + len).filter(|p| p.len() >= 4) else { break };
        out.push(Packet { cmd: p[0], group: if p[1] == LONG { 0 } else { p[1] }, sequence: u16::from_le_bytes([p[2], p[3]]), data: p[4..].to_vec() });
        if one { break; }
        at += (4 + len).next_multiple_of(64);
    }
    out
}

struct Rings { cmd: Queue, mgmt: Queue, data: Queue, rx: RxRing }

// ---------------- the card ----------------

/// Buffers the card starts from, and keeps paging from.
#[derive(Default)]
struct Boot { info: Option<Mem>, scratch: Option<Mem>, tails: Option<Mem>, loader: Option<Mem>, calibration: Option<Mem>, sections: Vec<Option<Mem>> }

struct Joined {
    link: Link,
    radio: u32,
    queues: bool,
    /// The firmware follows its beacons.
    settled: bool,
    /// Until when we hold the channel without that (ms); 0: we don't.
    held: u64,
}

/// How long the channel is held at a time, to join or until the first beacon.
const HOLD_MS: u64 = 900;

struct Scan { channel: Channel, names: Vec<Vec<u8>> }

#[derive(Default)]
struct Counts { rx: u32, damaged: u32, sent: u32, unanswered: u32 }

pub struct Device<R: Regs> {
    regs: R,
    ax210: bool,
    dma: DmaDevice,
    rings: Option<Rings>,
    boot: Boot,

    // What it told us.
    pub mac: Mac,
    pub nvm: Option<Nvm>,
    two_radios: bool,
    by_country: bool,
    error_logs: [u32; 2],

    // Conversation with the firmware.
    causes: u32,
    alive: Option<Alive>,
    initialised: bool,
    calibrated: bool,
    /// The command waited for, and its answer.
    asked: Option<(u8, u8, u16)>,
    answer: Option<Result<Vec<u8>, String>>,
    frames: Vec<RxFrame>,
    country: Option<(u16, u8)>,
    /// Why it has to be started again.
    pub broken: Option<String>,

    // What the WiFi stack wants.
    tuned: Channel,
    next_scan: Option<Scan>,
    scanning: bool,
    joined: Option<Joined>,
    beacon: Option<Beacon>,
    counts: Counts,
}

fn now_ms() -> u64 { monotonic_ns() / 1_000_000 }

impl<R: Regs> Device<R> {
    pub fn new(regs: R, dma: DmaDevice, ax210: bool) -> Device<R> {
        Device {
            regs, ax210, dma, rings: None, boot: Boot::default(), mac: [0; 6], nvm: None, two_radios: false, by_country: false, error_logs: [0; 2],
            causes: 0, alive: None, initialised: false, calibrated: false, asked: None, answer: None, frames: vec![], country: None, broken: None,
            tuned: Channel(1), next_scan: None, scanning: false, joined: None, beacon: None, counts: Counts::default(),
        }
    }

    fn set(&self, r: u32, bits: u32) { self.regs.w32(r, self.regs.r32(r) | bits) }
    fn clear(&self, r: u32, bits: u32) { self.regs.w32(r, self.regs.r32(r) & !bits) }
    fn w64(&self, r: u32, v: u64) { self.regs.w32(r, v as u32); self.regs.w32(r + 4, (v >> 32) as u32); }

    /// Internal registers can be reached while the card's clock is held awake.
    fn awake<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        self.set(GP_CNTRL, ACCESS_REQUEST);
        udelay(2);
        let ok = wait_us(15_000, || self.regs.r32(GP_CNTRL) & (CLOCK_READY | GOING_TO_SLEEP) == CLOCK_READY);
        let r = ok.then(f);
        self.clear(GP_CNTRL, ACCESS_REQUEST);
        r
    }
    /// The AX210 has them further up.
    fn internal(&self, r: u32) -> u32 { 3 << 24 | if self.ax210 { r + 0x30_0000 & 0xFF_FFFF } else { r & 0xF_FFFF } }
    fn read_internal(&self, r: u32) -> u32 {
        self.awake(|| { self.regs.w32(PRPH_READ_ADDR, self.internal(r)); self.regs.r32(PRPH_READ_DATA) }).unwrap_or(!0)
    }
    fn write_internal(&self, r: u32, v: u32) -> bool {
        self.awake(|| { self.regs.w32(PRPH_WRITE_ADDR, self.internal(r)); self.regs.w32(PRPH_WRITE_DATA, v); }).is_some()
    }

    // ---------------- starting ----------------

    /// Get the card from the management engine, if that has it.
    fn prepare(&self) -> Result<(), String> {
        let ready = || {
            self.set(HW_IF_CONFIG, NIC_READY);
            let ok = wait_us(50, || self.regs.r32(HW_IF_CONFIG) & NIC_READY != 0);
            if ok { self.set(MBOX_SET, 1 << 5); } // an operating system is here
            ok
        };
        if ready() { return Ok(()); }
        self.set(LINK_POWER, 1 << 31);
        msleep(2);
        for _ in 0..10 {
            self.set(HW_IF_CONFIG, PREPARE);
            for _ in 0..150 {
                if ready() { return Ok(()); }
                msleep(1);
            }
            msleep(25);
        }
        Err(String::from("the card doesn't get ready"))
    }

    fn reset(&self) { self.set(RESET, SW_RESET); msleep(6); }

    fn power_up(&self) -> Result<(), String> {
        self.set(GIO_CHICKEN, 1 << 23); // L1 without L0s
        self.set(HPET_MEM, 0xFFFF_0000);
        self.set(HW_IF_CONFIG, WAKE_FROM_L1A);
        self.set(GIO, 1 << 1); // no L0s
        if !self.ax210 { msleep(2); }
        self.set(GP_CNTRL, INIT_DONE);
        if !wait_us(25_000, || self.regs.r32(GP_CNTRL) & CLOCK_READY != 0) { return Err(String::from("the card's clock doesn't start")); }
        if !self.ax210 { udelay(200); }
        Ok(())
    }

    /// Start the firmware, from any state, and configure it. `pnvm`: the calibration file
    /// (AX210).
    pub fn start(&mut self, file: &[u8], pnvm: Option<&[u8]>) -> Result<(), String> {
        let fw = Firmware::parse(file)?;
        for &(group, cmd, ours, answer) in msg::VERSIONS {
            let v = fw.version(group, cmd).unwrap_or((0, 0));
            if ours != 0 && v.0 != ours || answer != 0 && v.1 != answer {
                return Err(format!("firmware {} has version {}/{} of command {group:x}.{cmd:02x}, not {ours}/{answer}", fw.name, v.0, v.1));
            }
        }
        if let Some((_, what)) = capa::NEEDED.iter().find(|c| !fw.has(c.0)) { return Err(format!("firmware {} lacks {what}", fw.name)); }
        self.two_radios = fw.has(capa::TWO_RADIOS);

        self.causes = 0;
        self.alive = None;
        self.initialised = false;
        self.calibrated = false;
        self.asked = None;
        self.frames.clear();
        self.country = None;
        self.broken = None;
        self.scanning = false;
        self.joined = None;
        self.beacon = None;

        self.regs.set_irqs(0);
        self.prepare()?;
        if !self.ax210 {
            // Whether the previous system's state is to survive the reset: not.
            let v = self.read_internal(HPM_DEBUG);
            if v != !0 && v & 0xFFFF_FFF0 != 0xA5A5_A5A0 && v & PERSISTENCE != 0 {
                if self.read_internal(WRITE_PROTECT) & 1 << 12 != 0 { return Err(String::from("the card's state is locked")); }
                self.write_internal(HPM_DEBUG, v & !PERSISTENCE);
            }
        }
        self.reset();
        self.prepare()?;
        self.power_up()?;
        self.write_internal(CHICKEN, MSI_ENABLE);
        if self.regs.r32(GP_CNTRL) & RADIO_ALLOWED == 0 { return Err(String::from("switched off by the computer's radio switch")); }
        let revision = self.regs.r32(HW_REV);
        let radio = self.regs.r32(HW_RF_ID);
        self.regs.w32(DRV_GP1_CLEAR, 1 << 1); // "radio off"
        self.regs.w32(DRV_GP1_CLEAR, 1 << 2); // "commands blocked"
        self.regs.causes();

        if self.rings.is_none() {
            let (d, n) = (&self.dma, self.ax210);
            self.rings = Some(Rings { cmd: Queue::new(d, if n { 128 } else { 32 }, 4, n)?, mgmt: Queue::new(d, QUEUE, 16, n)?, data: Queue::new(d, QUEUE, 64, n)?, rx: RxRing::new(d, n)? });
        }
        let rings = self.rings.as_mut().unwrap();
        for q in [&mut rings.cmd, &mut rings.mgmt, &mut rings.data] { q.reset(); }
        rings.rx.reset();
        self.regs.w8(INT_COALESCING, 0x40);
        self.set(SHADOW_REGS, 0x800F_FFFF);

        self.load(&fw, revision)?;
        self.regs.set_irqs(IRQS_LOADING);
        if self.ax210 {
            // Listed by Linux as part of a chipset: its boot ROM must be kept from
            // sleeping before the loader runs, which reading registers does.
            self.regs.w32(HW_CAUSES, CAUSE_LOADER);
        } else {
            self.regs.w32(LTR_LONG, 0x88FA_88FA); // it tolerates 250 µs of latency
        }
        if !self.write_internal(CPU_RUN, 1) { return Err(String::from("the card doesn't wake up")); }
        if self.ax210 {
            let until = monotonic_ns() + 100_000_000;
            while self.regs.r32(HW_CAUSES) & CAUSE_LOADER == 0 && monotonic_ns() < until { self.regs.r32(LTR_LAST); }
        }
        if !self.wait(2000, |d| d.alive.is_some()) {
            let s = SB_CPU_STATUS.map(|r| self.read_internal(r));
            return Err(self.broken.take().unwrap_or_else(|| format!("the firmware doesn't start (processors: {:#x}, {:#x})", s[0], s[1])));
        }
        let alive = self.alive.take().unwrap();
        self.error_logs = alive.error_logs;
        if !alive.ok { return Err(String::from("the firmware started with an error")); }
        self.regs.set_irqs(IRQS);

        if self.ax210 && alive.sku != [0; 3] { self.calibrate(pnvm, alive.sku, (revision >> 4 & 0xFFF) as u16, (radio >> 12 & 0xFFFF) as u16)?; }
        self.configure(&fw)?;
        crate::serial_println!("[{}] firmware {} runs (hardware {revision:#x}, radio {radio:#x})", self.name(), fw.name);
        Ok(())
    }

    pub fn name(&self) -> &'static str { if self.ax210 { "ax210" } else { "ax200" } }

    /// Put the firmware's sections where the card can read them, and tell it how to find
    /// them and our rings.
    fn load(&mut self, fw: &Firmware, revision: u32) -> Result<(), String> {
        let rings = self.rings.as_ref().unwrap();
        let dma = &self.dma;
        let boot = &mut self.boot;
        let all: Vec<&[u8]> = [&fw.umac[..], &fw.lmac, &fw.paging].concat();
        boot.sections.resize(all.len(), None);
        let mut addrs = vec![];
        for (slot, s) in boot.sections.iter_mut().zip(&all) {
            let m = kept(slot, dma, s.len())?;
            m.write(s);
            addrs.push(m.bus);
        }
        // Tables of 64 addresses each, in that order.
        let mut dram = Msg::new();
        let mut rest = &addrs[..];
        for (i, n) in [fw.umac.len(), fw.lmac.len(), fw.paging.len()].into_iter().enumerate() {
            let (these, others) = rest.split_at(n);
            for a in these { dram = dram.u64(*a); }
            dram = dram.to((i + 1) * 64 * 8);
            rest = others;
        }

        if !self.ax210 {
            let m = Msg::new().u16(revision as u16).u16(0).u16(1792 / 4).u16(0)
                // Long descriptors, size of the receive ring, 4 KiB buffers.
                .u32(1 << 8 | RX.ilog2() << 4 | 4 << 9).to(24)
                .u64(rings.rx.free.bus).u64(rings.rx.used.bus).u64(rings.rx.filled.bus)
                .u64(rings.cmd.tfds.bus).u8(rings.cmd.entries.ilog2() as u8 - 3).to(192).bytes(&dram.0).to(1792);
            let info = kept(&mut boot.info, dma, PAGE)?;
            info.write(&m.0);
            self.w64(CONTEXT_INFO, info.bus);
            return Ok(());
        }
        // 4 KiB buffers, command queue with descriptors of 256 bytes.
        let m = Msg::new().u16(revision as u16).u16(0).u16(1660 / 4).u16(0).u32(1 << 16 | 1 << 17 | 3 << 18).to(48)
            .u64(rings.rx.free.bus).to(124).bytes(&dram.0);
        let scratch = kept(&mut boot.scratch, dma, PAGE)?;
        scratch.write(&m.0);
        let tails = kept(&mut boot.tails, dma, PAGE)?;
        let m = Msg::new().to(8).u64(tails.bus).u64(rings.rx.filled.bus).u64(tails.bus + 2048).u64(tails.bus + 3072).to(52)
            .u64(rings.cmd.tfds.bus).u64(rings.rx.used.bus).u16(rings.cmd.entries.ilog2() as u16 - 3).u16(RX.ilog2() as u16).to(88)
            .u64(scratch.bus).u32(1660).u32(0);
        let info = kept(&mut boot.info, dma, PAGE)?;
        info.write(&m.0);
        if fw.loader.is_empty() { return Err(String::from("no loader in the firmware file")); }
        let loader = kept(&mut boot.loader, dma, fw.loader.len())?;
        loader.write(fw.loader);
        self.w64(CONTEXT_INFO_3, info.bus);
        self.w64(LOADER_ADDR, loader.bus);
        self.regs.w32(LOADER_SIZE, fw.loader.len() as u32);
        self.set(HW_IF_CONFIG, 1 << 1); // start from it
        Ok(())
    }

    /// Give the AX210 the calibration for its radio.
    fn calibrate(&mut self, pnvm: Option<&[u8]>, sku: [u32; 3], mac: u16, radio: u16) -> Result<(), String> {
        match pnvm.and_then(|f| calibration(f, sku, mac, radio)) {
            Some(c) => {
                let m = kept(&mut self.boot.calibration, &self.dma, c.len())?;
                m.write(&c);
                let s = self.boot.scratch.unwrap().at(16);
                s.put64(8, c.len() as u64);
                s.put64(0, m.bus);
                fence(Ordering::SeqCst);
            }
            None => crate::serial_println!("[ax210] no calibration for this card (SKU {sku:x?}, MAC {mac:#x}, radio {radio:#x}): going on without"),
        }
        self.write_internal(DOORBELL, 1 << 20);
        if !self.wait(500, |d| d.calibrated) { return Err(self.broken.take().unwrap_or_else(|| String::from("the firmware doesn't take the calibration"))); }
        Ok(())
    }

    fn configure(&mut self, fw: &Firmware) -> Result<(), String> {
        self.ask(SYSTEM, INIT_CONFIG, &[2, 0, 0, 0])?; // initialise, with the settings in the card
        self.ask(REGULATORY, NVM_COMPLETE, &[0; 4])?; // which we don't change
        if !self.wait(2000, |d| d.initialised) { return Err(self.broken.take().unwrap_or_else(|| String::from("the firmware doesn't finish initialising"))); }
        let nvm = msg::nvm(&self.ask(REGULATORY, NVM_INFO, &[0; 4])?).ok_or("unknown settings in the card")?;
        if nvm.tx_antennas == 0 || nvm.rx_antennas == 0 { return Err(String::from("the card says it has no antennas")); }
        self.mac = self.read_mac()?;
        self.by_country = nvm.by_country && fw.has(capa::COUNTRY);
        let (tx, rx) = (nvm.tx_antennas, nvm.rx_antennas);
        self.nvm = Some(nvm);

        self.ask(LONG, TX_ANTENNAS, &Msg::new().u32(tx as u32).0)?;
        // Share with Bluetooth by the network's rules, retry 5 GHz around it.
        self.ask(LONG, BLUETOOTH, &Msg::new().u32(1).u32(1 << 4).0)?;
        // A separate card, or (AX210, see `start`) one treated as part of the chipset.
        let soc = if self.ax210 { (1 << 2, 500) } else { (1, 0) };
        self.ask(SYSTEM, SOC_CONFIG, &Msg::new().u32(soc.0).u32(soc.1).0)?;
        self.ask(LONG, DEVICE_POWER, &[0; 4])?; // always on
        if self.by_country { self.set_country(COUNTRY_NOW.0, COUNTRY_NOW.1)?; }
        self.ask(LONG, SCAN_CONFIG, &Msg::new().u32(0).u32(tx as u32).u32(rx as u32).0)?;
        self.ask(LONG, MAC_CONTEXT, &mac_context(ADD, &self.mac, None, None))?;
        Ok(())
    }

    fn read_mac(&self) -> Result<Mac, String> {
        // The manufacturer's, if set, or else the chip's.
        for at in [MAC_ADDR + 8, MAC_ADDR] {
            let (a, b) = (self.regs.r32(at).to_le_bytes(), self.regs.r32(at + 4).to_le_bytes());
            let mac = [a[3], a[2], a[1], a[0], b[1], b[0]];
            if mac[0] & 1 == 0 && mac != [0; 6] { return Ok(mac); }
        }
        Err(String::from("the card has no MAC address"))
    }

    fn set_country(&mut self, code: u16, source: u8) -> Result<(), String> {
        let (code, channels) = country_answer(&self.ask(LONG, COUNTRY, &msg::country(code, source))?).ok_or("a short answer about the country")?;
        let letters = if code == 0 { String::from("world") } else { code.to_be_bytes().map(|c| if c.is_ascii_graphic() { c as char } else { '?' }).iter().collect() };
        crate::serial_println!("[{}] rules for: {letters}, {} channels", self.name(), channels.len());
        if let (Some(n), false) = (&mut self.nvm, channels.is_empty()) { n.channels = channels; }
        Ok(())
    }

    /// Off, and above all no more DMA. Works in any state.
    pub fn stop(&mut self) {
        if self.nvm.is_some() && self.broken.is_none() {
            // Let the firmware finish what it is writing.
            if self.ax210 { self.write_internal(DOORBELL, 3); } else { self.write_internal(SET_NMI, 3 << 24); }
            wait_us(200_000, || self.regs.r32(HW_CAUSES) & CAUSE_RESET_DONE != 0);
        }
        self.regs.set_irqs(0);
        self.set(RESET, STOP_MASTER);
        if !wait_us(100, || self.regs.r32(RESET) & MASTER_DISABLED != 0) { crate::serial_println!("[{}] DMA didn't stop in time", self.name()); }
        self.reset();
        self.clear(GP_CNTRL, INIT_DONE);
    }

    // ---------------- talking to the firmware ----------------

    /// Take in what the card has for us.
    fn take(&mut self) {
        let causes = self.regs.causes();
        self.causes |= causes;
        let Some(rings) = &mut self.rings else { return };
        // It looks at the receive ring only from here on.
        if causes & IRQ_ALIVE != 0 { rings.rx.tell(&self.regs); }
        if causes & IRQ_RF_KILL != 0 {
            crate::serial_println!("[{}] radio switch: {}", self.name(), if self.regs.r32(GP_CNTRL) & RADIO_ALLOWED != 0 { "on" } else { "off" });
        }
        if causes & (IRQ_SW_ERROR | IRQ_HW_ERROR) != 0 && self.broken.is_none() {
            let what = self.crash();
            self.fail(format!("{} error: {what}", if causes & IRQ_HW_ERROR != 0 { "hardware" } else { "firmware" }));
        }
        loop {
            let rx = &mut self.rings.as_mut().unwrap().rx;
            match rx.next() {
                Ok(None) => return,
                Ok(Some((buf, more))) => {
                    // Larger than a buffer, over several: nothing we asked for.
                    let got = if more { vec![] } else { packets(&rx.bufs[buf].read(PAGE), self.ax210) };
                    rx.give(buf);
                    if rx.write % 8 == 0 { rx.tell(&self.regs); }
                    for p in got { self.packet(p); }
                }
                Err(()) => return self.fail(String::from("it returned a buffer it doesn't have")),
            }
        }
    }

    fn packet(&mut self, p: Packet) {
        // Answers carry the sequence number of their command; bit 15: not an answer.
        let answers = p.sequence & 1 << 15 == 0 && (p.group, p.cmd) != (0, TX);
        if answers && self.asked.is_some_and(|(g, c, s)| s == p.sequence && ((g, c) == (p.group, p.cmd) || (0, ERROR) == (p.group, p.cmd))) {
            self.asked = None;
            self.answer = Some(if (p.group, p.cmd) == (0, ERROR) { Err(format!("refused ({:x?})", &p.data[..p.data.len().min(20)])) } else { Ok(p.data) });
            return;
        }
        match (p.group, p.cmd) {
            (0, FRAME) => match received(&p.data, self.ax210) {
                Some(r) => {
                    self.counts.rx += 1;
                    if let Some(j) = self.joined.as_ref().filter(|j| !j.settled && r.frame[0] == frame::BEACON as u8 && r.frame[16..22] == j.link.bssid) {
                        if j.link.aid != 0 { self.beacon = Beacon::parse(&r.frame, r.heard); }
                    }
                    self.frames.push(RxFrame { data: r.frame, channel: r.channel, signal: r.signal });
                }
                None => self.counts.damaged += 1,
            },
            (0, TX) => if let Some((queue, index, ok)) = transmitted(&p.data) {
                *if ok { &mut self.counts.sent } else { &mut self.counts.unanswered } += 1;
                self.done(queue, index);
            },
            (0, BLOCK_ACK) => for (queue, index) in block_acked(&p.data).unwrap_or_default() { self.done(queue, index); },
            (0, ALIVE) => self.alive = msg::alive(&p.data),
            (0, INIT_COMPLETE) => self.initialised = true,
            (REGULATORY, PNVM_COMPLETE) => self.calibrated = true,
            (0, SCAN_COMPLETE) => self.scanning = false,
            (0, COUNTRY_CHANGED) => if let (Some(code), Some(source)) = (frame::le16(&p.data, 0), p.data.get(2)) { self.country = Some((code, *source)); },
            (MAC_CONF, SESSION_PROTECTION_STATE) => if let (Some(j), Some(0)) = (&mut self.joined, le32(&p.data, 8)) {
                // Not if that was the previous time, which the one just asked for replaced.
                if now_ms() + HOLD_MS - 100 > j.held { j.held = 0; }
            },
            (0, ERROR) => crate::serial_println!("[{}] the firmware complains: {:x?}", self.name(), &p.data[..p.data.len().min(20)]),
            _ => {}
        }
    }

    fn done(&mut self, queue: u16, index: u16) {
        let Some(r) = &mut self.rings else { return };
        if !self.joined.as_ref().is_some_and(|j| j.queues) { return; }
        for q in [&mut r.mgmt, &mut r.data] { if q.id == queue { q.done(index); } }
    }

    fn wait(&mut self, ms: u64, done: impl Fn(&Self) -> bool) -> bool {
        let start = monotonic_ns();
        loop {
            self.take();
            if done(self) { return true; }
            let waited = monotonic_ns() - start;
            if self.broken.is_some() || waited > ms * 1_000_000 { return false; }
            if waited > 1_000_000 { msleep(1) } else { udelay(20) }
        }
    }

    /// Send a command and wait for the answer.
    fn ask(&mut self, group: u8, cmd: u8, data: &[u8]) -> Result<Vec<u8>, String> {
        let name = || format!("command {group:x}.{cmd:02x}");
        if let Some(b) = &self.broken { return Err(format!("{}: the firmware is gone ({b})", name())); }
        let Some(rings) = &mut self.rings else { return Err(String::from("not started")) };
        let q = &mut rings.cmd;
        let sequence = q.sequence();
        let m = Msg::new().u8(cmd).u8(group).u16(sequence).u16(data.len() as u16).u16(0).bytes(data);
        self.asked = Some((if group == LONG { 0 } else { group }, cmd, sequence));
        self.answer = None;
        q.push(&self.regs, &m.0, &[]);
        q.read = q.write;
        if self.wait(2000, |d| d.answer.is_some()) { return self.answer.take().unwrap().map_err(|e| format!("{}: {e}", name())); }
        self.asked = None;
        let why = match &self.broken { Some(b) => b.clone(), None => String::from("no answer") };
        let e = format!("{}: {why}", name());
        self.fail(e.clone());
        Err(e)
    }

    /// The same for commands answered with a status.
    fn ask_status(&mut self, cmd: u8, data: &[u8], good: u32) -> Result<(), String> {
        match le32(&self.ask(LONG, cmd, data)?, 0) {
            Some(s) if s & 0xFF == good => Ok(()),
            s => Err(format!("command {cmd:02x}: status {s:x?}")),
        }
    }

    fn fail(&mut self, why: String) {
        if self.broken.is_some() { return; }
        crate::serial_println!("[{}] {why}", self.name());
        self.broken = Some(why);
    }

    /// What the firmware left about its end: for each processor the kind of error, where
    /// it was, and details.
    fn crash(&self) -> String {
        let mut s = String::new();
        for (name, at) in ["lower MAC", "upper MAC"].iter().zip(self.error_logs) {
            if at == 0 { continue; }
            let words: Option<Vec<u32>> = self.awake(|| { self.regs.w32(MEM_READ_ADDR, at); (0..16).map(|_| self.regs.r32(MEM_READ_DATA)).collect() });
            s += &match words { Some(w) => format!("{name} {:#x} {:x?}; ", w[1], w), None => format!("{name} unreadable; ") };
        }
        s
    }

    // ---------------- what the WiFi stack wants ----------------

    fn allowed(&self, c: Channel) -> Option<Allowed> { self.nvm.as_ref()?.channels.iter().find(|a| a.channel == c.0).copied() }

    /// The firmware only leaves its access point to scan, and without one only listens
    /// then. The stack's scan is thus one of the firmware's for each channel. It starts
    /// with the next `poll`, when the probe requests for it are known.
    pub fn tune(&mut self, c: Channel) {
        self.tuned = c;
        let home = self.joined.as_ref().is_some_and(|j| j.link.channel == c);
        self.next_scan = (!home).then(|| Scan { channel: c, names: vec![] });
        if self.next_scan.is_some() { crate::net::wifi::irq_wake(); }
    }

    fn end_scan(&mut self) -> Result<(), String> {
        if !self.scanning || self.wait(40, |d| !d.scanning) { return Ok(()); }
        self.ask(LONG, SCAN_ABORT, &[0; 8])?;
        if !self.wait(500, |d| !d.scanning) { return Err(String::from("a scan doesn't end")); }
        Ok(())
    }

    fn start_scan(&mut self, s: Scan) -> Result<(), String> {
        self.end_scan()?;
        // Not allowed here: there is nothing to hear.
        let Some(a) = self.allowed(s.channel) else { return Ok(()) };
        let names = if a.transmit { &s.names[..] } else { &[] };
        self.scanning = true;
        let r = self.ask(LONG, SCAN_REQUEST, &msg::scan(&self.mac, s.channel, names, &self.ht(), self.joined.is_some()));
        if r.is_err() { self.scanning = false; }
        r.map(|_| ())
    }

    /// Our 802.11n capabilities: 20 MHz, LDPC, short guard interval, STBC reception (one
    /// stream), no spatial multiplexing power save.
    pub fn ht(&self) -> [u8; 26] {
        let two = self.nvm.as_ref().is_some_and(|n| n.rx_antennas == 3);
        let mut ht = [0; 26];
        ht[0] = 1 | 3 << 2 | 1 << 5;
        ht[1] = two as u8;
        ht[2] = 3;
        ht[3] = 0xFF;
        ht[4] = if two { 0xFF } else { 0 };
        ht[15] = 1;
        ht
    }

    pub fn link(&mut self, link: Option<&Link>) {
        if self.broken.is_some() {
            // Remembered for when it runs again.
            self.joined = link.map(|l| Joined { link: l.clone(), radio: 0, queues: false, settled: false, held: 0 });
            return;
        }
        let r = match (link, &self.joined) {
            (None, None) => Ok(()),
            (None, Some(_)) => self.leave(),
            (Some(l), Some(j)) if j.link.bssid == l.bssid && j.link.channel == l.channel => self.update(l),
            (Some(l), Some(_)) => self.leave().and_then(|_| self.join(l)),
            (Some(l), None) => self.join(l),
        };
        if let Err(e) = r { self.fail(e); }
    }

    fn join(&mut self, l: &Link) -> Result<(), String> {
        self.next_scan = None;
        self.end_scan()?;
        let radio = (self.two_radios && l.channel.is_5ghz()) as u32;
        let (tx, rx) = self.nvm.as_ref().map_or((1, 1), |n| (n.tx_antennas, n.rx_antennas));
        self.beacon = None;
        self.joined = Some(Joined { link: l.clone(), radio, queues: false, settled: false, held: 0 });
        self.ask(LONG, PHY_CONTEXT, &phy_context(ADD, l.channel, rx, radio))?;
        self.ask_status(BINDING, &binding(ADD, radio), 0)?;
        self.ask(LONG, MAC_CONTEXT, &mac_context(MODIFY, &self.mac, Some(l), None))?;
        self.ask_status(ADD_STATION, &station(l, false), 1)?;
        self.ask(DATA_PATH, RATE_CONTROL, &rate_control(l, tx))?;
        for tid in [TID_MGMT, TID_DATA] {
            let r = self.rings.as_mut().unwrap();
            let q = if tid == TID_MGMT { &mut r.mgmt } else { &mut r.data };
            q.reset();
            let m = msg::queue(tid, q.entries, q.counts.bus, q.tfds.bus);
            let a = self.ask(LONG, QUEUE_CONFIG, &m)?;
            let (Some(id), Some(at)) = (frame::le16(&a, 0), frame::le16(&a, 4)) else { return Err(String::from("a short answer about a queue")) };
            // Queue 0 is for commands; sequence numbers have room for 5 bits of it, but the
            // firmware reports frames by the whole number.
            if id == 0 || id >= 512 { return Err(format!("queue {id} doesn't exist")); }
            let r = self.rings.as_mut().unwrap();
            let q = if tid == TID_MGMT { &mut r.mgmt } else { &mut r.data };
            q.id = id;
            q.write = at & q.wrap;
            q.read = q.write;
        }
        self.joined.as_mut().unwrap().queues = true;
        self.hold()?;
        if l.aid != 0 { self.update(l)?; }
        Ok(())
    }

    /// Keep to the channel until the association is there.
    fn hold(&mut self) -> Result<(), String> {
        self.ask(MAC_CONF, SESSION_PROTECTION, &session_protection(ADD, HOLD_MS as u32))?;
        if let Some(j) = &mut self.joined { j.held = now_ms() + HOLD_MS; }
        Ok(())
    }

    /// Associated. The firmware wants to know when the beacons come: it is told with the
    /// first we hear from now on (`settle`).
    fn update(&mut self, l: &Link) -> Result<(), String> {
        let tx = self.nvm.as_ref().map_or(1, |n| n.tx_antennas);
        let Some(j) = &mut self.joined else { return Ok(()) };
        j.link = l.clone();
        self.ask_status(ADD_STATION, &station(l, true), 1)?;
        self.ask(DATA_PATH, RATE_CONTROL, &rate_control(l, tx))?;
        Ok(())
    }

    fn settle(&mut self, b: Beacon) -> Result<(), String> {
        let Some(j) = &mut self.joined else { return Ok(()) };
        j.settled = true;
        let (l, held) = (j.link.clone(), j.held != 0);
        self.ask(LONG, MAC_CONTEXT, &mac_context(MODIFY, &self.mac, Some(&l), Some(&b)))?;
        if held { self.release()?; }
        self.ask(LONG, MULTICAST, &multicast(&l.bssid))?;
        self.ask(LONG, MAC_POWER, &mac_power())?;
        Ok(())
    }

    fn release(&mut self) -> Result<(), String> {
        if let Some(j) = &mut self.joined { j.held = 0; }
        self.ask(MAC_CONF, SESSION_PROTECTION, &session_protection(REMOVE, 0)).map(|_| ())
    }

    fn leave(&mut self) -> Result<(), String> {
        self.next_scan = None;
        self.end_scan()?;
        // The goodbye.
        self.wait(50, |d| d.rings.as_ref().is_none_or(|r| r.mgmt.waiting() == 0));
        let Some(j) = &self.joined else { return Ok(()) };
        let (channel, radio, held) = (j.link.channel, j.radio, j.held != 0);
        let rx = self.nvm.as_ref().map_or(1, |n| n.rx_antennas);
        if held { self.release()?; }
        self.ask(LONG, FLUSH, &flush())?;
        self.ask(LONG, MAC_CONTEXT, &mac_context(MODIFY, &self.mac, None, None))?;
        self.ask(LONG, REMOVE_STATION, &[STATION, 0, 0, 0])?; // and its queues
        self.joined = None;
        self.beacon = None;
        self.ask_status(BINDING, &binding(REMOVE, radio), 0)?;
        self.ask(LONG, PHY_CONTEXT, &phy_context(REMOVE, channel, rx, radio))?;
        Ok(())
    }

    pub fn room(&mut self) -> bool {
        self.take();
        match (&self.rings, &self.joined) {
            (Some(r), Some(j)) if j.queues && self.broken.is_none() => r.mgmt.has_room() && r.data.has_room(),
            _ => true, // `send` drops it
        }
    }

    pub fn send(&mut self, f: &TxFrame) {
        let Some(h) = frame::Hdr::parse(&f.data) else { return };
        if h.kind() == frame::PROBE_REQ && h.a1 == BROADCAST {
            // The firmware asks, in its scan.
            let name = frame::ies(&f.data[h.len..]).find(|(id, _)| *id == IE_SSID).map_or(vec![], |(_, n)| n.to_vec());
            self.next_scan.get_or_insert(Scan { channel: self.tuned, names: vec![] }).names.push(name);
            crate::net::wifi::irq_wake();
            return;
        }
        let Some(j) = &self.joined else { return };
        if !j.queues || self.broken.is_some() || f.data.len() > h.len + PAGE - PAYLOAD { return; }
        let rate = (f.robust || !h.is_data()).then(|| slow_rate(&j.link.rates, j.link.channel));
        let r = self.rings.as_mut().unwrap();
        let q = if h.is_data() { &mut r.data } else { &mut r.mgmt };
        if !q.has_room() { return; }
        let command = transmit(&f.data, h.len, rate, self.ax210, q.sequence());
        q.count(f.data.len(), self.ax210);
        q.push(&self.regs, &command, &f.data[h.len..]);
    }

    pub fn poll(&mut self, rx: &mut Vec<RxFrame>) {
        self.take();
        if self.broken.is_none() {
            let r = self.chores();
            if let Err(e) = r { self.fail(e); }
        }
        rx.append(&mut self.frames);
    }

    fn chores(&mut self) -> Result<(), String> {
        if let Some((code, source)) = self.country.take() { if self.by_country { self.set_country(code, source)?; } }
        if let Some(b) = self.beacon.take() { if self.joined.as_ref().is_some_and(|j| !j.settled) { self.settle(b)?; } }
        // It may take several attempts until the access point has us.
        if self.joined.as_ref().is_some_and(|j| j.queues && !j.settled && now_ms() + 200 > j.held) { self.hold()?; }
        if let Some(s) = self.next_scan.take() { self.start_scan(s)?; }
        Ok(())
    }

    /// Start again after a failure, and take up the connection where it was: the access
    /// point hasn't noticed, and the keys are not in the card.
    pub fn restart(&mut self, file: &[u8], pnvm: Option<&[u8]>) -> Result<(), String> {
        let joined = self.joined.take();
        self.stop();
        let r = self.start(file, pnvm).and_then(|_| match &joined { Some(j) => self.join(&j.link), None => Ok(()) });
        if let Err(e) = &r {
            // For the next attempt.
            self.broken.get_or_insert_with(|| e.clone());
            self.joined = joined.map(|j| Joined { queues: false, settled: false, held: 0, ..j });
        }
        r
    }

    pub fn trace(&mut self) -> String {
        let c = core::mem::take(&mut self.counts);
        format!("received {} (damaged {}), sent {} (unanswered {})", c.rx, c.damaged, c.sent, c.unanswered)
    }
}
