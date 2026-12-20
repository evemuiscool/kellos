//! Realtek RTL8192EE: 2.4 GHz 802.11n with two antennas, PCIe [10ec:818b].
//!
//! 1. Power on; hand the transmit queues their share of the packet memory; tell the chip
//!    where the rings are; load the firmware, then the MAC, baseband and radio tables
//!    (rtl8192ee_tables.rs); calibrate the mixers (IQ imbalance).
//! 2. Transmit: a ring of "buffer descriptors", each listing the pieces of one frame: a
//!    40-byte descriptor (rate, queue) and the frame. Receive: a ring of buffers; the
//!    chip puts a descriptor and the signal measurements in front of each frame. Each
//!    ring has one register with both sides' positions.
//! 3. The firmware picks the rate of data frames, from the rates and signal strength we
//!    tell it. We adjust the receiver's gain to the noise (`watchdog`).
//!
//! Sequences and values are as in Linux's rtlwifi/rtl8192ee (GPL-2.0, Copyright(c)
//! 2009-2014 Realtek Corporation). Not used: 40 MHz, A-MPDU, the chip's own encryption,
//! power saving, sharing the antenna with a Bluetooth part.
use super::{rate_index, rtl8192ee_tables as tables, wait_us, Chip, Path, Step, Step::*, TxPower, BIT};
use crate::dma::{dma_alloc_coherent, DmaDevice};
use crate::net::wifi::frame::Channel;
use crate::net::wifi::station::{Caps, Link, RxFrame, TxFrame};
use crate::net::wifi::Radio;
use crate::pci::{self, Device};
use crate::timer::msleep;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, AtomicU64, Ordering};

const FIRMWARE: &str = "rtlwifi/rtl8192eefw.bin";

const SYS_FUNC_EN: u16 = 0x0002;
const SYS_CLKR: u16 = 0x0008;
const RSV_CTRL: u16 = 0x001C;
const AFE_CTRL2: u16 = 0x0028;
const AFE_CTRL4: u16 = 0x0078;
const HIMR: u16 = 0x00B0;
const HISR: u16 = 0x00B4;
const HIMRE: u16 = 0x00B8;
const HISRE: u16 = 0x00BC;
const PMC_DBG_CTRL2: u16 = 0x00CC;
const SYS_CFG1: u16 = 0x00F0;
const CR: u16 = 0x0100;
const MSR: u16 = 0x0102;
const RXDMA_CONTROL: u16 = 0x0286;
const PCIE_CTRL: u16 = 0x0300;
const MGQ_IDX: u16 = 0x03B0;
const BEQ_IDX: u16 = 0x03A8;
const RXQ_IDX: u16 = 0x03B4;
const DBI_WDATA: u16 = 0x03E8;
const DBI_RDATA: u16 = 0x03EC;
const DBI_ADDR: u16 = 0x03F0;
const FWHW_TXQ_CTRL: u16 = 0x0420;
const RRSR: u16 = 0x0440;
const EDCA_VO: u16 = 0x0500;
const EDCA_VI: u16 = 0x0504;
const EDCA_BE: u16 = 0x0508;
const EDCA_BK: u16 = 0x050C;
const SIFS_CTX: u16 = 0x0514;
const SIFS_TRX: u16 = 0x0516;
const SLOT: u16 = 0x051B;
const TBTT_PROHIBIT: u16 = 0x0540;
const BCN_CTRL: u16 = 0x0550;
const BCN_INTERVAL: u16 = 0x0554;
const RCR: u16 = 0x0608;
const MACID: u16 = 0x0610;
const BSSID: u16 = 0x0618;
const SPEC_SIFS: u16 = 0x0428;
const MAC_SPEC_SIFS: u16 = 0x063A;
const RESP_SIFS_OFDM: u16 = 0x063E;
const AID: u16 = 0x06A8;

/// Frame received, no receive buffer, message from the firmware.
const IRQ_MASK: u32 = 1 << 0 | 1 << 1 | 1 << 10;
/// Receive memory overflow.
const IRQ_MASK_E: u32 = 1 << 8;

/// Keep the FCS, MIC and ICV; prepend signal measurements; take management and control
/// frames, broadcast, multicast and what is for us.
const RCR_BASE: u32 = 0xF << 28 | 1 << 14 | 1 << 13 | 1 << 12 | 1 << 3 | 1 << 2 | 1 << 1;
/// Data frames of our network only.
const RCR_CBSSID_DATA: u32 = 1 << 6;

const H2C_MEDIA_STATUS: u8 = 0x01;
const H2C_RATE_MASK: u8 = 0x40;
const H2C_SIGNAL: u8 = 0x42;

const ENABLE: &[Step] = &[
    Write(0x0005, 0x18, 0), // out of suspend
    Write(0x0005, 0x80, 0), // no hardware power-down
    Write(0x0005, 0x04, 0), // no software low power state
    Write(0x0005, 0x18, 0),
    Poll(0x0006, 0x02, 0x02), // power is good
    Write(0x0006, 0x01, 0x01), // release the WLAN reset
    Write(0x0005, 0x01, 0x01), // MAC on
    Poll(0x0005, 0x01, 0),
];
const RADIO_OFF: &[Step] = &[
    Write(0x0301, 0xFF, 0xFF), // stop DMA
    Write(0x0522, 0xFF, 0xFF), // pause transmitting
    Poll(0x05F8, 0xFF, 0), // nothing on the air
    Poll(0x05F9, 0xFF, 0),
    Poll(0x05FA, 0xFF, 0),
    Poll(0x05FB, 0xFF, 0),
    Write(0x0002, 0x01, 0), // baseband clocks off
    Write(0x0002, 0x02, 0), // baseband in reset
    Write(0x0100, 0xFF, 0x03), // reset the MAC's transmitter and receiver
    Write(0x0101, 0x02, 0),
    Write(0x0553, 0x20, 0x20),
];
const DISABLE: &[Step] = &[
    Write(0x001F, 0xFF, 0), // RF off
    Write(0x004E, 0x80, 0),
    Write(0x0005, 0x02, 0x02), // MAC off
    Poll(0x0005, 0x02, 0),
    Write(0x0005, 0x04, 0x04), // software low power state
];

// ---------------- interrupts ----------------

const MAX: usize = 4;
/// Registers of the cards whose interrupts are on (handlers have no context).
static MMIO: [AtomicU64; MAX] = [const { AtomicU64::new(0) }; MAX];

fn irq() -> u8 {
    let r = |a: u64| unsafe { read_volatile(a as *const u32) };
    let w = |a: u64, v: u32| unsafe { write_volatile(a as *mut u32, v) };
    let mut ours = false;
    for m in &MMIO {
        let m = m.load(Ordering::Relaxed);
        if m == 0 { continue; }
        // Masked while acknowledging, so that what comes in meanwhile is a new MSI.
        w(m + HIMR as u64, 0);
        w(m + HIMRE as u64, 0);
        let (a, b) = (r(m + HISR as u64), r(m + HISRE as u64));
        if a == !0 { continue; } // gone
        w(m + HISR as u64, a & IRQ_MASK);
        w(m + HISRE as u64, b & IRQ_MASK_E);
        ours |= a & IRQ_MASK != 0 || b & IRQ_MASK_E != 0;
        w(m + HIMR as u64, IRQ_MASK);
        w(m + HIMRE as u64, IRQ_MASK_E);
    }
    if ours { crate::net::wifi::irq_wake(); }
    crate::interrupts::IRQ_NONE
}

// ---------------- rings ----------------

/// Entries of each ring.
const RING: usize = 512;
/// A transmit buffer descriptor: four pieces of 16 bytes (we use two).
const TX_BD: usize = 64;
const TX_DESC: usize = 40;
const TX_BUF: usize = 2560;
const RX_BD: usize = 16;
const RX_DESC: usize = 24;
/// An A-MSDU (up to 7935 bytes) with what the chip puts in front of it.
const RX_BUF: usize = 8192;

#[derive(Clone, Copy)]
struct Mem { virt: u64, bus: u64 }
impl Mem {
    fn at(self, off: usize) -> Mem { Mem { virt: self.virt + off as u64, bus: self.bus + off as u64 } }
    fn put(self, dword: usize, v: u32) { unsafe { write_volatile((self.virt as *mut u32).add(dword), v.to_le()) } }
    fn dword(self, dword: usize) -> u32 { u32::from_le(unsafe { read_volatile((self.virt as *const u32).add(dword)) }) }
}

struct TxRing {
    bds: Mem,
    /// `slots` buffers for a descriptor and a frame; at most that many frames wait.
    bufs: Vec<Mem>,
    /// Position register: ours in the low half, the chip's in the high half.
    index: u16,
    next: usize,
}

impl TxRing {
    fn new(dma: &DmaDevice, slots: usize, index: u16) -> Result<TxRing, String> {
        // Buffers of a page each: 4 KiB never crosses one.
        Ok(TxRing { bds: alloc(dma, RING * TX_BD)?, bufs: (0..slots).map(|_| alloc(dma, TX_DESC_ROOM + TX_BUF)).collect::<Result<_, _>>()?, index, next: 0 })
    }
    fn waiting(&self, chip: &Chip) -> usize {
        let done = (chip.r32(self.index) >> 16) as usize & 0xFFF;
        (self.next + RING - done % RING) % RING
    }
    fn room(&self, chip: &Chip) -> bool { self.waiting(chip) < self.bufs.len() }
    fn send(&mut self, chip: &Chip, desc: &[u32; TX_DESC / 4], frame: &[u8]) {
        let buf = self.bufs[self.next % self.bufs.len()];
        let data = buf.at(TX_DESC_ROOM);
        unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), data.virt as *mut u8, frame.len()) };
        for (i, d) in desc.iter().enumerate() { buf.put(i, *d); }
        buf.put(10, data.bus as u32);
        let bd = self.bds.at(self.next * TX_BD);
        // The whole length in 256-byte units, then the two pieces.
        bd.put(0, ((TX_DESC + frame.len()).div_ceil(256) as u32) << 16 | TX_DESC as u32);
        bd.put(1, buf.bus as u32);
        bd.put(4, frame.len() as u32);
        bd.put(5, data.bus as u32);
        fence(Ordering::SeqCst);
        self.next = (self.next + 1) % RING;
        chip.w16(self.index, self.next as u16);
    }
}
const TX_DESC_ROOM: usize = 64;
const _: () = assert!(TX_DESC_ROOM + TX_BUF <= 4096);

struct RxRing { bds: Mem, bufs: Vec<Mem>, next: usize }

impl RxRing {
    fn new(dma: &DmaDevice) -> Result<RxRing, String> {
        const CHUNK: usize = 8;
        let mut bufs = Vec::with_capacity(RING);
        for _ in 0..RING / CHUNK {
            let m = alloc(dma, CHUNK * RX_BUF)?;
            bufs.extend((0..CHUNK).map(|i| m.at(i * RX_BUF)));
        }
        let r = RxRing { bds: alloc(dma, RING * RX_BD)?, bufs, next: 0 };
        for i in 0..RING { r.give(i); }
        Ok(r)
    }
    /// Hand buffer `i` to the chip.
    fn give(&self, i: usize) {
        for d in 0..RX_DESC / 4 { self.bufs[i].put(d, 0); }
        let bd = self.bds.at(i * RX_BD);
        bd.put(1, self.bufs[i].bus as u32);
        bd.put(2, 0);
        bd.put(0, RX_BUF as u32);
    }
    /// Has the chip filled buffer `i`? It marks the descriptor (first and last piece).
    fn is_filled(&self, i: usize) -> bool { self.bds.at(i * RX_BD).dword(0) & 1 << 15 != 0 }
    /// How many buffers the chip has started to fill. Linux leaves the newest of them for
    /// next time, so a frame waits for the one after it: up to a beacon interval.
    fn taken(&self, chip: &Chip) -> usize {
        let chip_at = (chip.r32(RXQ_IDX) >> 16) as usize & 0x7FF;
        match (chip_at + RING - self.next) % RING {
            0 if self.is_filled(self.next) => RING, // all of them
            n => n,
        }
    }
}

fn alloc(dma: &DmaDevice, size: usize) -> Result<Mem, String> {
    let (virt, bus) = dma_alloc_coherent(dma, size, true).map_err(|_| String::from("no memory for DMA"))?;
    Ok(Mem { virt, bus })
}

struct Rings { mgmt: TxRing, data: TxRing, rx: RxRing }

// ---------------- the driver ----------------

/// The access point, as far as the hardware cares.
struct Peer {
    bssid: [u8; 6],
    channel: Channel,
    joined: bool,
    /// Rates both sides can use: bits 0 to 3 CCK, 4 to 11 OFDM, 12 to 27 MCS 0 to 15.
    rates: u32,
    short_gi: bool,
    /// Smoothed signal strength, 0 to 100 (dBm + 100).
    signal: u32,
    level: Level,
}

/// The signal strength classes that decide which rates are worth trying.
#[derive(Clone, Copy, PartialEq)]
enum Level { Unknown, High, Middle, Low }

pub struct Rtl8192ee {
    pci: Device,
    // Set by `start`.
    chip: Chip,
    rings: Option<Rings>,
    mac: [u8; 6],
    power: [Option<TxPower>; 2],
    /// RF_CHNLBW without the channel.
    channel_reg: u32,
    channel: Channel,
    peer: Option<Peer>,
    bcn_ctrl: u8,
    /// Receiver gain index.
    gain: u8,
    cck_cca: u8,
    /// For `trace`: data frames for us by rate, good and damaged; other damaged frames.
    rates: [[u32; 32]; 2],
    damaged: u32,
    alarms: u32,
}

impl Rtl8192ee {
    pub fn new(pci: Device) -> Rtl8192ee {
        Rtl8192ee {
            pci, chip: Chip::new(0, 0), rings: None, mac: [0; 6], power: [None, None], channel_reg: 0, channel: Channel(1),
            peer: None, bcn_ctrl: 0, gain: 0x20, cck_cca: 0,
            rates: [[0; 32]; 2], damaged: 0, alarms: 0,
        }
    }

    // ---------------- bring-up ----------------

    /// Undo a hung DMA engine, as after a reset in the middle of a transfer.
    fn unhang_dma(&self, powered: bool) {
        let c = &self.chip;
        if c.r8(DBI_ADDR + 3) & 1 << 2 == 0 {
            c.mod8(DBI_ADDR + 3, 0, 1 << 2); // debug port on
            msleep(100);
        }
        if c.r8(DBI_ADDR + 3) & 3 == 0 { return; }
        crate::serial_println!("[rtl8192ee] DMA hangs: resetting it");
        c.mod8(RSV_CTRL, 3, 0);
        c.mod8(PMC_DBG_CTRL2, 0, 1 << 2);
        let paused = c.r8(RXDMA_CONTROL) & 1 << 2 != 0;
        c.mod8(RXDMA_CONTROL, 0, 1 << 2);
        let saved = c.r8(PCIE_CTRL + 1);
        c.w8(PCIE_CTRL + 1, 0xFF);
        if powered { c.w8(CR, 0); }
        c.mod8(SYS_FUNC_EN + 1, 1, 0);
        c.mod8(SYS_FUNC_EN + 1, 0, 1);
        if powered { c.w8(CR, 0xFF); }
        c.mod8(0x00FA, 0, 1 << 1);
        if !powered {
            if !paused { c.mod8(RXDMA_CONTROL, 1 << 2, 0); }
            c.w8(PCIE_CTRL + 1, saved);
        }
        c.mod8(PMC_DBG_CTRL2, 1 << 2, 0);
    }

    fn power_on(&self) -> Result<(), String> {
        let c = &self.chip;
        c.w8(RSV_CTRL, 0);
        if c.r32(SYS_CFG1) & 1 << 24 != 0 {
            c.w8(0x7C, 0xC3);
        } else {
            c.mod8(0x16, 0, 1 << 4 | 1 << 6);
            c.w8(0x7C, 0x83);
        }
        // 40 MHz crystal.
        c.mod8(AFE_CTRL2, 1 << 2, 0);
        c.w32(AFE_CTRL4, c.r32(AFE_CTRL4) & 0xFFFF_FC7F);
        c.mod8(AFE_CTRL2, 1 << 6, 0);
        c.w32(AFE_CTRL4, c.r32(AFE_CTRL4) & 0xFFDF_FFFF);
        if !c.run(ENABLE) { return Err(String::from("power-on failed")); }
        c.w8(CR, 0xFF);
        msleep(2);
        c.w8(0x0423, 0x7F);
        msleep(2);
        c.mod8(SYS_CLKR, 0, 1 << 3);
        c.mod8(0x0041, 1 << 4, 0);
        c.w16(CR, 0x02FF);
        Ok(())
    }

    /// Packet memory, rings, what to receive.
    fn init_mac(&self, rings: &Rings) -> Result<(), String> {
        let c = &self.chip;
        // Pages for each transmit queue, and where the receive memory starts.
        const BOUNDARY: u8 = 0xF7;
        c.w32(0x0200, 0x80E6_0808);
        c.w8(0x0114, BOUNDARY);
        c.w16(0x0116, 0x3D00 - 1);
        for r in [0x0209, 0x0229, 0x0424, 0x0457, 0x0425, 0x045D] { c.w8(r, BOUNDARY); }
        c.w8(0x0104, 0x31); // page sizes
        c.w8(0x060F, 4); // 32 bytes of signal measurements
        c.mod8(0x0226, 0, 1); // link the pages
        if !wait_us(10_000, || c.r8(0x0226) & 1 == 0) { return Err(String::from("the packet memory didn't initialise")); }

        c.w32(HISR, !0);
        c.w32(HISRE, !0);
        c.w16(0x010C, c.r16(0x010C) & 0xF | 0xF5B1); // queue priorities
        c.w8(FWHW_TXQ_CTRL + 1, 0x1F);
        c.w32(RCR, RCR_BASE);
        c.w16(0x06A4, 0xFFFF); // data frames of every subtype
        c.w32(0x0604, 1 << 9 | 1 << 15);

        // Rings. Beacon and high priority queues, voice, video and background aren't used,
        // but get a valid address too.
        for (r, ring) in [(0x0308, &rings.mgmt), (0x0310, &rings.mgmt), (0x0318, &rings.data), (0x0320, &rings.data),
                          (0x0328, &rings.data), (0x0330, &rings.data), (0x0340, &rings.data)] {
            c.w32(r, ring.bds.bus as u32);
        }
        c.w32(0x0338, rings.rx.bds.bus as u32);
        c.w32(0x039C, 0x3FFF_FFFF); // all positions to 0
        c.mod8(PCIE_CTRL + 3, 0, 0xF7);
        c.w32(0x0304, 0); // no interrupt moderation
        c.w32(0x01C0, 0);
        // Four pieces per buffer descriptor.
        for r in [0x0380, 0x0384, 0x0386, 0x0388, 0x038A, 0x038C, 0x038E, 0x0390, 0x0392, 0x0394, 0x0396, 0x0398, 0x039A] { c.w16(r, RING as u16 | 1 << 12); }
        c.w16(0x0382, RING as u16 | 1 << 13 | 0x8000);
        c.w32(0x039C, !0);
        Ok(())
    }

    fn init_baseband(&mut self, efuse: &[u8; 512]) {
        let c = &self.chip;
        c.w16(SYS_FUNC_EN, c.r16(SYS_FUNC_EN) | 1 << 13 | 3);
        c.w8(0x001F, 7); // radio on
        c.w8(SYS_FUNC_EN, 0xE3);
        c.w8(0x0025, 0x80);
        c.w32(0x004C, c.r32(0x004C) | BIT[23]);
        c.load_baseband(&tables::BASEBAND);
        c.load_baseband(&tables::AGC);
        let cap = if efuse[0xB9] == 0xFF { 0x20 } else { efuse[0xB9] as u32 & 0x3F };
        c.set(0x002C, 0xFF_F000, cap | cap << 6); // crystal trim

        c.load_radio(Path::A, &tables::RADIO_A);
        c.load_radio(Path::B, &tables::RADIO_B);
        // 20 MHz wide.
        let v = c.rf_read(Path::A, 0x18) | 0xC00;
        self.channel_reg = v & !0x3FF;
        c.rf_write(Path::A, 0x18, v);
        c.rf_write(Path::B, 0x18, v);
        c.set(0x800, BIT[24], 1); // CCK on
        c.set(0x800, BIT[25], 1); // OFDM on
        c.rf_write(Path::A, 0xB1, 0x54418);
        c.mod8(0x0603, 0, 1 << 2);
        c.set(0x800, 1, 0);
        c.set(0x900, 1, 0);
        c.set(0xCE4, 0xC000_0000, 0);
    }

    /// Timing, retries, fallback rates.
    fn configure(&mut self) {
        self.bcn_ctrl = 0x1D;
        let c = &self.chip;
        c.w32(RRSR, 0xFFF);
        c.w32(0x0444, 0x0000_0010);
        c.w32(0x0448, 0x3E0F_F000);
        c.w32(0x044C, 0x0000_0010);
        c.w32(0x0450, 0x000F_F000);
        c.w8(SLOT, 9);
        c.w16(FWHW_TXQ_CTRL, 0x1F80);
        c.w16(0x042A, 0x0707); // retries
        c.w32(0x04CC, 0x0201_FFFF);
        for r in [0x0430, 0x0438] { c.w32(r, 0x0100_0000); c.w32(r + 4, 0x0706_0504); }
        c.w8(0x055A, 2);
        c.w8(0x055D, 0xFF);
        c.w8(BCN_CTRL, self.bcn_ctrl);
        c.w8(BCN_CTRL + 1, 0);
        c.w8(TBTT_PROHIBIT + 1, 0xFF);
        c.w8(0x0512, 0);
        c.w8(0x051A, 0x16);
        c.w16(0x0546, 0x0040);
        c.w16(0x04C8, 0x08FF);
        c.w32(0x0460, 0x0308_6666);
        c.w8(0x0640, 0x40);
        for r in [SPEC_SIFS, MAC_SPEC_SIFS, SIFS_CTX, SIFS_TRX] { c.w16(r, 0x100A); }
        c.w8(0x04C7, 0x80);
        c.w8(0x060C, 0x20);
        c.w16(0x04CA, 0x1717);
        c.w32(0x0620, !0); // all multicast
        c.w32(0x0624, !0);
        c.w32(0x0670, 0xC000_0000); // forget keys
        c.w8(0x0680, 0); // the station encrypts and decrypts
        for (i, b) in self.mac.iter().enumerate() { c.w8(MACID + i as u16, *b); }
        for (r, v) in [(EDCA_BE, 0x5EA42B), (EDCA_BK, 0xA44F), (EDCA_VI, 0x5E4322), (EDCA_VO, 0x2F3222)] { c.w32(r, v); }
    }

    /// The card's own PCIe settings, through its back door.
    fn tune_pcie(&self) {
        let c = &self.chip;
        let idle = || wait_us(300, || c.r8(DBI_ADDR + 2) == 0);
        let read = |r: u16| { c.w16(DBI_ADDR, r); c.w8(DBI_ADDR + 2, 2); idle().then(|| c.r32(DBI_RDATA)) };
        let write = |r: u16, v: u32| { c.w32(DBI_WDATA, v); c.w16(DBI_ADDR, 0xF000 | r); c.w8(DBI_ADDR + 2, 1); idle(); };
        if let Some(v) = read(0x078) { if v & 0xFF00 != 0x2000 { write(0x078, v & 0xFFFF_00FF | BIT[13]); } }
        if let Some(v) = read(0x70C) { write(0x70C, v | BIT[31]); }
        if let Some(v) = read(0x718) { write(0x718, v | BIT[11] | BIT[12]); }
    }

    // ---------------- mixer calibration ----------------
    // The two halves (I and Q) of each mixer are never quite alike. The chip measures the
    // difference by sending tones to itself, and corrects for it.

    /// Transmit side of one path: its two measurements, if they make sense.
    fn iq_tx(&self, path: Path) -> Option<[i32; 2]> {
        let c = &self.chip;
        self.iq_mode(false);
        c.rf_write(path, 0xDF, 0x180);
        self.iq_mode(true);
        let a = path == Path::A;
        for (r, on) in [(0xE30, a), (0xE34, false), (0xE50, !a), (0xE54, false)] { c.w32(r, if on { 0x1800_8C1C } else { 0x3800_8C1C }); }
        c.w32(if a { 0xE38 } else { 0xE58 }, if a { 0x8214_0303 } else { 0x8214_03E2 });
        c.w32(if a { 0xE3C } else { 0xE5C }, 0x6816_0000);
        self.iq_shot(0x0046_2911, if a { 0xF900_0000 } else { 0xFA00_0000 });
        self.iq_tx_result(path)
    }

    /// Receive side, which first calibrates a transmitter to measure with.
    fn iq_rx(&self, path: Path) -> Option<[i32; 2]> {
        let c = &self.chip;
        let a = path == Path::A;
        let setup = |gain: u32| {
            self.iq_mode(false);
            for (r, v) in [(0xEF, 0x800A0), (0x30, 0x30000), (0x31, 0x0000F), (0x32, gain), (0xDF, 0x980), (0x56, 0x51000)] { c.rf_write(path, r, v); }
            self.iq_mode(true);
        };
        let done = || { self.iq_mode(false); c.rf_write(path, 0xDF, 0x180); };
        setup(0xF117B);
        c.w32(0xE40, 0x0100_7C00);
        c.w32(0xE44, 0x0100_4800);
        for (r, on) in [(0xE30, a), (0xE34, false), (0xE50, !a), (0xE54, false)] { c.w32(r, if on { 0x1800_8C1C } else { 0x3800_8C1C }); }
        let (tx_pi, rx_pi) = if a { (0xE38, 0xE3C) } else { (0xE58, 0xE5C) };
        c.w32(tx_pi, 0x8216_0C1F);
        c.w32(rx_pi, 0x6816_0C1F);
        self.iq_shot(0x0046_A911, 0xFA00_0000);
        let Some([x, y]) = self.iq_tx_result(path) else { done(); return None };
        c.w32(0xE40, 0x8000_7C00 | (x as u32) << 16 | y as u32);

        setup(0xF7FFA);
        c.w32(0xE44, 0x0100_4800);
        for (r, on) in [(0xE30, false), (0xE34, a), (0xE50, false), (0xE54, !a)] { c.w32(r, if on { 0x1800_8C1C } else { 0x3800_8C1C }); }
        c.w32(tx_pi, 0x8216_0C1F);
        c.w32(rx_pi, 0x2816_0C1F);
        self.iq_shot(0x0046_A891, 0xFA00_0000);
        let status = c.r32(0xEAC);
        let [x, y] = if a { [c.get(0xEA4, IQ), c.get(0xEAC, IQ)] } else { [c.get(0xEC4, IQ), c.get(0xECC, IQ)] };
        done();
        (status & BIT[if a { 27 } else { 30 }] == 0 && x != 0x132 && y != 0x36).then_some([x as i32, y as i32])
    }

    fn iq_mode(&self, on: bool) { self.chip.w32(0xE28, if on { 0x8080_0000 } else { 0 }); }

    fn iq_shot(&self, setting: u32, go: u32) {
        self.chip.w32(0xE4C, setting);
        self.chip.w32(0xE48, go);
        self.chip.w32(0xE48, 0xF800_0000);
        msleep(10);
    }

    fn iq_tx_result(&self, path: Path) -> Option<[i32; 2]> {
        let c = &self.chip;
        let status = c.r32(0xEAC);
        let (fail, rx, ry) = if path == Path::A { (28, 0xE94, 0xE9C) } else { (31, 0xEB4, 0xEBC) };
        let (x, y) = (c.get(rx, IQ), c.get(ry, IQ));
        (status & BIT[fail] == 0 && x != 0x142 && y != 0x42).then_some([x as i32, y as i32])
    }

    fn iq_calibrate(&self) {
        const ADDA: [u16; 16] = [0x85C, 0xE6C, 0xE70, 0xE74, 0xE78, 0xE7C, 0xE80, 0xE84, 0xE88, 0xE8C, 0xED0, 0xED4, 0xED8, 0xEDC, 0xEE0, 0xEEC];
        const BB: [u16; 9] = [0xC04, 0xC08, 0x874, 0xB68, 0xB6C, 0x870, 0x860, 0x864, 0x800];
        const MAC: [u16; 3] = [0x522, 0x550, 0x551];
        let c = &self.chip;
        let saved = [&ADDA[..], &BB[..], &[0x040]].concat().into_iter().map(|r| (r, c.r32(r))).collect::<Vec<_>>();
        let saved8 = MAC.map(|r| c.r8(r));
        let gain = [c.r8(0xC50), c.r8(0xC58)];

        // Up to three rounds: two that agree are believed.
        let mut rounds: Vec<[i32; 8]> = Vec::new();
        let mut merged = [0x100, 0, 0x100, 0, 0x100, 0, 0x100, 0];
        let mut best = None;
        for round in 0..3 {
            for r in ADDA { c.w32(r, 0x0FC0_1616); }
            c.set(0x800, BIT[24], 0);
            c.w32(0xC04, 0x03A0_5600);
            c.w32(0xC08, 0x0008_00E4);
            c.w32(0x874, 0x2220_8200);
            c.set(0x870, BIT[10], 1);
            c.set(0x870, BIT[26], 1);
            c.set(0x860, BIT[10], 1);
            c.set(0x864, BIT[10], 1);
            c.w8(0x522, 0xFF); // no transmissions
            let mut got = [0; 8];
            for (path, at) in [(Path::A, 0), (Path::B, 4)] {
                if path == Path::B { // path A to standby
                    self.iq_mode(false);
                    c.rf_write(Path::A, 0, 0x10000);
                }
                self.iq_mode(true);
                c.w32(0xE40, 0x0100_7C00);
                c.w32(0xE44, 0x0100_4800);
                if let Some(r) = (0..2).find_map(|_| self.iq_tx(path)) { got[at..at + 2].copy_from_slice(&r); }
                if let Some(r) = (0..2).find_map(|_| self.iq_rx(path)) { got[at + 2..at + 4].copy_from_slice(&r); }
            }
            self.iq_mode(false);
            rounds.push(got);
            if round > 0 {
                for (r, v) in &saved { c.w32(*r, *v); }
                for (r, v) in MAC.iter().zip(saved8) { c.w8(*r, v); }
                for (r, g) in [(0xC50, gain[0]), (0xC58, gain[1])] { c.w8(r, 0x50); c.w8(r, g); }
                c.w32(0xE30, 0x0100_8C00);
                c.w32(0xE34, 0x0100_8C00);
                best = (0..round).find(|&i| iq_agree(&rounds[i], &rounds[round], &mut merged)).map(|i| rounds[i]);
                if best.is_some() { break; }
            }
        }
        let r = best.unwrap_or(merged);
        crate::serial_println!("[rtl8192ee] mixer calibration: {:x?}{}", r, if best.is_some() { "" } else { " (rounds disagree)" });
        if r[0] != 0 { self.iq_apply(&r[..4], 0xC80, 0xC94, [31, 29], 0xC14, 0xCA0); }
        // (Linux's rtlwifi writes path B's transmit correction to path A; rtl8xxxu doesn't.)
        if r[4] != 0 { self.iq_apply(&r[4..], 0xC88, 0xC9C, [27, 25], 0xC1C, 0xC78); }
    }

    /// Transmit correction in `tx` and `tx_afe` (with two bits more in 0xC4C), receive
    /// correction in `rx` and `rx_ext`.
    fn iq_apply(&self, r: &[i32], tx: u16, tx_afe: u16, extra: [usize; 2], rx: u16, rx_ext: u16) {
        let c = &self.chip;
        let old = (c.r32(tx) >> 22 & 0x3FF) as i32;
        let (x, y) = (signed10(r[0]) * old, signed10(r[1]) * old);
        c.set(tx, 0x3FF, (x >> 8) as u32 & 0x3FF);
        c.set(0xC4C, BIT[extra[0]], (x >> 7 & 1) as u32);
        c.set(tx_afe, 0xF000_0000, (y >> 8 >> 6 & 0xF) as u32);
        c.set(tx, 0x003F_0000, (y >> 8 & 0x3F) as u32);
        c.set(0xC4C, BIT[extra[1]], (y >> 7 & 1) as u32);
        if r[2] == 0 { return; } // only the transmitter could be measured
        c.set(rx, 0x3FF, r[2] as u32);
        c.set(rx, 0xFC00, r[3] as u32 & 0x3F);
        c.set(rx_ext, 0xF000_0000, r[3] as u32 >> 6 & 0xF);
    }

    // ---------------- running ----------------

    fn set_gain(&mut self, g: u8) {
        if self.gain == g { return; }
        self.gain = g;
        self.chip.set(0xC50, 0x7F, g as u32);
        self.chip.set(0xC58, 0x7F, g as u32);
    }

    fn set_power(&self, channel: u8) {
        for (path, power) in self.power.iter().enumerate() {
            let Some(power) = power else { continue };
            for rate in 0..28 {
                let (reg, shift) = power_field(path, rate);
                self.chip.set(reg, 0xFF << shift, power.index(channel, rate, LOUDER[rate as usize]) as u32);
            }
        }
    }

    /// Tell the firmware which rates to choose from.
    fn send_rates(&mut self) {
        let Some(p) = &self.peer else { return };
        let ht = p.rates >> 12 != 0;
        let (group, mask) = match (ht, p.rates & 0xFF0 != 0, p.level) {
            (true, _, Level::High) => (2, 0x0F8F_0000),
            (true, _, Level::Middle) => (2, 0x0FFF_F000),
            (true, _, _) => (2, 0x0FFF_F005),
            (_, true, Level::High) => (6, 0xF00),
            (_, true, Level::Middle) => (6, 0xFF0),
            (_, true, _) => (6, 0xFF5),
            _ => (8, 0xF),
        };
        // An access point may offer none of the fast ones.
        let rates = if p.rates & mask != 0 { p.rates & mask } else { p.rates };
        let r = rates.to_le_bytes();
        self.chip.h2c(H2C_RATE_MASK, &[0, group | if p.short_gi { 0x80 } else { 0 }, 0, r[0], r[1], r[2], r[3]]);
    }

    /// Wait for the transmit queues to drain, before retuning.
    fn drain(&self) {
        let Some(rings) = &self.rings else { return };
        wait_us(20_000, || rings.mgmt.waiting(&self.chip) == 0 && rings.data.waiting(&self.chip) == 0);
    }

    /// Detections of frames that weren't any, since the last call: (all, CCK ones).
    fn false_alarms(&self) -> (u32, u32) {
        let c = &self.chip;
        c.set(0xC00, BIT[31], 1); // hold the counters
        c.set(0xD00, BIT[31], 1);
        let half = |r: u16| { let v = c.r32(r); (v & 0xFFFF) + (v >> 16) };
        let ofdm = half(0xCF0) + (c.r32(0xDA0) >> 16) + half(0xDA4) + (c.r32(0xDA8) & 0xFFFF);
        c.set(0xA2C, BIT[12], 1);
        c.set(0xA2C, BIT[14], 1);
        let cck = c.get(0xA5C, 0xFF) + (c.get(0xA58, 0xFF00_0000) << 8);
        // Clear them, and count again.
        for (r, b) in [(0xC0C, 31), (0xD00, 27)] { c.set(r, BIT[b], 1); c.set(r, BIT[b], 0); }
        c.set(0xC00, BIT[31], 0);
        c.set(0xD00, BIT[31], 0);
        for m in [3 << 12, 3 << 14] { c.set(0xA2C, m, 0); c.set(0xA2C, m, 2); }
        (ofdm + cck, cck)
    }

    fn bring_up(&mut self) -> Result<(), String> {
        let firmware = super::load_firmware(FIRMWARE)?;
        let (phys, size) = match self.pci.bar_info(2) {
            Some(pci::Bar::Memory { addr, size, .. }) if size >= 0x4000 => (addr, size),
            _ => return Err(String::from("no registers in BAR 2")),
        };
        let mmio = crate::vmm::ioremap(phys, size, crate::pat::CacheType::Uncached)?;
        super::disable_aspm(&self.pci);
        self.pci.enable_bus_master();
        self.chip = Chip::new(mmio, size);
        self.chip.w32(HIMR, 0);
        self.chip.w32(HIMRE, 0);

        let efuse: [u8; 512] = self.chip.efuse_map(256)?;
        if efuse[..2] != [0x29, 0x81] { return Err(alloc::format!("unknown settings in the efuse ({:02x?})", &efuse[..2])); }
        self.mac.copy_from_slice(&efuse[0xD0..0xD6]);
        if self.mac[0] & 1 != 0 || self.mac == [0; 6] { return Err(String::from("no MAC address in the efuse")); }
        self.power = [0x10, 0x3A].map(|at| TxPower::parse(&efuse[at..at + 18]));
        if self.power.iter().any(Option::is_none) { crate::serial_println!("[rtl8192ee] no transmit power calibration: using the tables' defaults"); }
        let with_bluetooth = efuse[0xC1] >> 5 == 1;

        let dma = DmaDevice::new("rtl8192ee", Some(self.pci)).with_mask_bits(32);
        let rings = Rings { mgmt: TxRing::new(&dma, 16, MGQ_IDX)?, data: TxRing::new(&dma, 64, BEQ_IDX)?, rx: RxRing::new(&dma)? };

        let on = self.chip.r8(SYS_CLKR + 1) & 1 << 3 != 0 && !matches!(self.chip.r8(CR), 0 | 0xEA);
        self.unhang_dma(on);
        self.power_on()?;
        self.init_mac(&rings)?;
        self.rings = Some(rings);
        let c = &mut self.chip;
        c.w8(0x0577, 3);
        c.w8(AFE_CTRL4, 0x2A);
        c.w8(AFE_CTRL4 + 1, 0);
        c.w8(AFE_CTRL2, 0x83);
        if with_bluetooth { // antenna B is for WiFi
            c.w8(0x64, 0);
            c.w8(0x65, 1);
        }
        c.w16(PCIE_CTRL, 0x8000);
        c.start_firmware(&firmware, 0x92E0)?;
        for &(r, v) in &tables::MAC { c.w8(r, v); }
        self.init_baseband(&efuse);
        self.configure();
        self.tune_pcie();
        self.iq_calibrate();

        let c = &self.chip;
        let bias = c.efuse_byte(0x1FA).unwrap_or(0xFF);
        if bias & 1 == 0 { c.rf_set(Path::A, 0x15, 0xF, 5); }
        if bias & 2 == 0 { c.rf_set(Path::B, 0x15, 0xF, 5); }
        c.w8(0x0652, 235); // longest NAV believed: 30 ms
        let v = c.r32(0x0010); // LDPC frames hang the receiver otherwise
        c.w8(0x0014, 0x75);
        c.w32(0x0010, v & 0xFFF0_0FFF | 0x7E << 12);
        c.w32(0x04FC, 0);

        // No beacons from us.
        c.mod8(FWHW_TXQ_CTRL + 2, 1 << 6, 0);
        c.w8(TBTT_PROHIBIT + 1, 0x64);
        c.mod8(TBTT_PROHIBIT + 2, 1, 0);
        c.mod8(MSR, 3, 0);
        c.w8(0x0511, 0x66);
        self.gain = c.r8(0xC50) & 0x7F;

        // Interrupts last.
        let slot = MMIO.iter().find(|m| m.load(Ordering::Relaxed) == 0).ok_or("too many cards")?;
        slot.store(mmio, Ordering::Relaxed);
        match crate::msi::enable_msi(&self.pci, 1, irq) {
            Ok(m) => core::mem::forget(m),
            Err(_) => { crate::interrupts::request_irq(crate::interrupts::IrqSource::PciIntx(self.pci.irq_line()), irq)?; }
        }
        c.w32(HISR, !0);
        c.w32(HISRE, !0);
        c.w32(HIMR, IRQ_MASK);
        c.w32(HIMRE, IRQ_MASK_E);
        Ok(())
    }
}

/// Where a calibration measurement is in its register.
const IQ: u32 = 0x3FF << 16;

fn signed10(v: i32) -> i32 { v << 22 >> 22 }

/// Do two calibration rounds agree? If only partly, what agrees goes to `merged`.
fn iq_agree(a: &[i32; 8], b: &[i32; 8], merged: &mut [i32; 8]) -> bool {
    let mut differ = 0u8;
    let mut use_instead = [None; 2];
    for i in 0..8 {
        let v = |r: &[i32; 8]| if i % 2 == 1 { signed10(r[i]) } else { r[i] };
        if v(a).abs_diff(v(b)) <= 5 { continue; }
        // One round may have failed to measure a receiver: the other's result will do.
        if i % 4 == 2 && differ == 0 {
            if a[i] + a[i + 1] == 0 { use_instead[i / 4] = Some(b); continue; }
            if b[i] + b[i + 1] == 0 { use_instead[i / 4] = Some(a); continue; }
        }
        differ |= 1 << i;
    }
    if differ == 0 {
        for (p, r) in use_instead.iter().enumerate() {
            if let Some(r) = r { merged[p * 4..p * 4 + 2].copy_from_slice(&r[p * 4..p * 4 + 2]); }
        }
        return use_instead == [None; 2];
    }
    for pair in 0..4 {
        if differ >> (2 * pair) & 3 == 0 { merged[2 * pair..2 * pair + 2].copy_from_slice(&a[2 * pair..2 * pair + 2]); }
    }
    false
}

/// How much more power than the fastest of their kind the slower rates may use (they are
/// less sensitive to distortion), by rate index.
const LOUDER: [u8; 28] = [0, 0, 0, 0, 8, 8, 6, 6, 4, 2, 0, 0, 14, 12, 10, 8, 6, 4, 2, 0, 16, 16, 14, 12, 8, 4, 2, 0];

/// The register and bit position of a rate's power.
fn power_field(path: usize, rate: u8) -> (u16, u32) {
    match (path, rate) {
        (0, 0) => (0xE08, 8),
        (0, 1..=3) => (0x86C, 8 * rate as u32),
        (_, 3) => (0x86C, 0),
        (_, 0..=2) => (0x838, 8 + 8 * rate as u32),
        _ => {
            let at = (rate - 4) as usize;
            let regs = if path == 0 { [0xE00, 0xE04, 0xE10, 0xE14, 0xE18, 0xE1C] } else { [0x830, 0x834, 0x83C, 0x848, 0x84C, 0x868] };
            (regs[at / 4], 8 * (at as u32 % 4))
        }
    }
}

/// Signal strength in dBm from the 32 bytes in front of a frame.
fn signal(status: &[u8], rate: u8) -> i8 {
    let dbm = if rate <= 3 {
        // CCK: from the settings of the low noise and the variable gain amplifier.
        let (lna, vga) = (status[5] >> 5, (status[5] & 0x1F) as i32);
        16 + match lna {
            7 => if vga <= 27 { -100 + 2 * (27 - vga) } else { -100 },
            6 => -48 + 2 * (2 - vga),
            5 => -42 + 2 * (7 - vga),
            4 => -36 + 2 * (7 - vga),
            3 => -24 + 2 * (7 - vga),
            2 => -6 + 2 * (5 - vga),
            1 => 8 - 2 * vga,
            _ => 14 - 2 * vga,
        }
    } else {
        (status[4] >> 1) as i32 - 110
    };
    (dbm + 10).clamp(-110, 0) as i8
}

/// As far as a possibly damaged header tells.
fn data_for_us(f: &[u8], mac: &[u8; 6]) -> bool { f[0] & 0x0C == 0x08 && f[4..10] == *mac }

impl Radio for Rtl8192ee {
    fn name(&self) -> String { String::from("rtl8192ee") }

    fn caps(&self) -> Caps {
        // 20 MHz, short guard interval, no spatial multiplexing power save; two streams.
        let mut ht = [0; 26];
        ht[0] = 3 << 2 | 1 << 5;
        ht[2] = 3;
        ht[3] = 0xFF;
        ht[4] = 0xFF;
        ht[15] = 1;
        Caps { mac: self.mac, ghz5: false, ht: Some(ht) }
    }

    fn start(&mut self) -> Result<(), String> {
        self.bring_up()?;
        self.tune(Channel(1));
        Ok(())
    }

    fn trace(&mut self) -> String {
        let [good, bad] = core::mem::take(&mut self.rates);
        let mut s = alloc::format!("signal {} gain {:#x} alarms {} others damaged {}; rate:good/damaged",
            self.peer.as_ref().map_or(0, |p| p.signal as i32 - 100), self.gain, self.alarms, core::mem::take(&mut self.damaged));
        for r in 0..32 { if good[r] + bad[r] > 0 { s += &alloc::format!(" {}:{}/{}", r, good[r], bad[r]); } }
        s
    }

    fn stop(&mut self) {
        let c = &self.chip;
        if c.mmio == 0 { return; } // never got that far
        c.w32(HIMR, 0);
        c.w32(HIMRE, 0);
        for m in &MMIO { let _ = m.compare_exchange(c.mmio, 0, Ordering::Relaxed, Ordering::Relaxed); }
        self.drain(); // the goodbye to the access point
        // Every step, even if the hardware doesn't answer one.
        for s in RADIO_OFF { c.run(core::slice::from_ref(s)); }
        c.mod8(SYS_FUNC_EN + 1, 1 << 2, 0); // the firmware's processor
        c.w8(0x0080, 0);
        for s in DISABLE { c.run(core::slice::from_ref(s)); }
        c.mod8(RSV_CTRL + 1, 1, 0);
        c.mod8(RSV_CTRL + 1, 0, 1);
        c.w8(RSV_CTRL, 0x0E); // lock the power registers
        crate::serial_println!("[rtl8192ee] off");
    }

    fn tune(&mut self, channel: Channel) {
        self.drain();
        self.channel = channel;
        self.set_power(channel.0);
        for path in [Path::A, Path::B] { self.chip.rf_write(path, 0x18, self.channel_reg | channel.0 as u32); }
        msleep(1);
    }

    fn link(&mut self, link: Option<&Link>) {
        let Some(l) = link else {
            if self.peer.take().is_some_and(|p| p.joined) { self.chip.h2c(H2C_MEDIA_STATUS, &[0, 0, 0]); }
            let c = &self.chip;
            c.mod8(MSR, 3, 0);
            c.w32(RCR, RCR_BASE);
            self.bcn_ctrl |= 1 << 4; // don't follow anyone's clock
            c.w8(BCN_CTRL, self.bcn_ctrl);
            for i in 0..6 { c.w8(BSSID + i, 0); }
            return;
        };
        let mask = |want: u8| l.rates.iter().filter(|r| **r & want == want).filter_map(|r| rate_index(*r)).fold(0u32, |m, r| m | 1 << r);
        let mut rates = mask(0);
        if let Some(ht) = &l.ht { rates |= (ht[3] as u32) << 12 | (ht[4] as u32) << 20; }
        let before = self.peer.take().filter(|p| p.bssid == l.bssid);
        self.peer = Some(Peer {
            bssid: l.bssid, channel: l.channel, joined: l.aid != 0, rates,
            short_gi: l.ht.is_some_and(|h| h[0] & 1 << 5 != 0),
            signal: before.map_or((l.signal as i32 + 100).clamp(0, 100) as u32, |p| p.signal),
            level: Level::Unknown,
        });
        let c = &self.chip;
        for (i, b) in l.bssid.iter().enumerate() { c.w8(BSSID + i as u16, *b); }
        // Rates of acknowledgements and CTS: basic ones up to 24 Mb/s, and always 1, 5.5 and
        // 11. Also 6, 12 and 24 if the access point knows them: OFDM frames are answered
        // with OFDM, even where only the old rates are basic.
        let basic = mask(0x80) & 0x15F & !2 | 0xD | mask(0) & 0x150;
        c.w8(RRSR, basic as u8);
        c.w8(RRSR + 1, (basic >> 8) as u8);
        c.w8(SLOT, if l.short_slot { 9 } else { 20 });
        let sifs = if l.ht.is_some() { 0x0E } else { 0x0A };
        for r in [SIFS_CTX, SIFS_TRX, SPEC_SIFS, MAC_SPEC_SIFS] { c.w8(r + 1, sifs); }
        c.w16(RESP_SIFS_OFDM, 0x0E0E);
        if l.aid == 0 { return; }

        c.w16(BCN_INTERVAL, l.beacon_interval);
        c.w16(AID, c.r16(AID) & 0xC000 | l.aid);
        c.mod8(MSR, 3, 2);
        c.w32(RCR, RCR_BASE | RCR_CBSSID_DATA);
        self.bcn_ctrl = self.bcn_ctrl & !(1 << 4) | 1 << 3;
        c.w8(BCN_CTRL, self.bcn_ctrl);
        if !self.chip.h2c(H2C_MEDIA_STATUS, &[1, 0, 0]) { crate::serial_println!("[rtl8192ee] the firmware doesn't take commands"); }
        self.send_rates();
    }

    fn room(&mut self) -> bool {
        self.rings.as_ref().is_some_and(|r| r.mgmt.room(&self.chip) && r.data.room(&self.chip))
    }

    fn send(&mut self, f: TxFrame) {
        let Some(rings) = &mut self.rings else { return };
        let data = f.data[..].first().is_some_and(|b| b & 0x0C == 0x08);
        let ring = if data { &mut rings.data } else { &mut rings.mgmt };
        if f.data.len() < 24 || f.data.len() > TX_BUF || !ring.room(&self.chip) { return; }
        let len = f.data.len() as u32;
        let rates = self.peer.as_ref().map_or(1, |p| p.rates.max(1));
        // The slowest common rate for what must arrive; the firmware chooses for the rest,
        // starting from the fastest.
        let rate = if f.robust { rates.trailing_zeros() } else { 31 - rates.leading_zeros() };
        let group = f.data[4] & 1 != 0;
        let seq = u16::from_le_bytes([f.data[22], f.data[23]]) >> 4;
        let mut d = [0u32; TX_DESC / 4];
        d[0] = len | (TX_DESC as u32) << 16 | (group as u32) << 24 | BIT[26] | BIT[27]; // first and last piece
        let kind = if rates >> 12 != 0 { 2 } else if rates & 0xFF0 != 0 { 6 } else { 8 };
        d[1] = (if data { 0 } else { 0x12 }) << 8 | kind << 16; // queue, rate group
        d[3] = if f.robust || group { BIT[8] } else { 0 }; // use exactly this rate
        d[4] = (if group { rates.trailing_zeros() } else { rate }) | 0x1F << 8 | 0xF << 13 | 8 << 24; // and fallback limits, RTS rate
        d[7] = len;
        d[9] = (seq as u32) << 12;
        ring.send(&self.chip, &d, &f.data);
    }

    fn poll(&mut self, out: &mut Vec<RxFrame>) {
        let Some(rings) = &mut self.rings else { return };
        let ring = &mut rings.rx;
        let mut left = ring.taken(&self.chip);
        while left > 0 {
            let buf = ring.bufs[ring.next];
            // The chip moves its position a little before the frame has arrived.
            if !wait_us(200, || ring.is_filled(ring.next)) { break; } // its interrupt will follow
            fence(Ordering::SeqCst);
            let bytes = unsafe { core::slice::from_raw_parts(buf.virt as *const u8, RX_BUF) };
            let (d0, d2, d3) = (buf.dword(0), buf.dword(2), buf.dword(3));
            let len = (d0 & 0x3FFF) as usize;
            let status = (d0 >> 16 & 0xF) as usize * 8;
            let start = RX_DESC + status + (d0 >> 24 & 3) as usize;
            let rate = (d3 & 0x7F) as u8;
            let damaged = d0 & 1 << 14 != 0;
            let message = d2 & 1 << 28 != 0; // from the firmware
            if !message && len > 24 && data_for_us(&bytes[start..], &self.mac) {
                self.rates[damaged as usize][(rate as usize).min(31)] += 1;
            } else if damaged { self.damaged += 1; }
            if !damaged && !message && len > 4 + 10 && start + len <= RX_BUF {
                let data = bytes[start..start + len - 4].to_vec();
                let dbm = if d0 & 1 << 26 != 0 && status >= 8 { Some(signal(&bytes[start - status..start], rate)) } else { None };
                if let (Some(p), Some(s)) = (&mut self.peer, dbm) {
                    if data[10..].starts_with(&p.bssid) { p.signal = (p.signal * 15 + (s as i32 + 100).clamp(0, 100) as u32 + 8) / 16; }
                }
                out.push(RxFrame { data, channel: self.channel, signal: dbm.unwrap_or(-100) });
            }
            ring.give(ring.next);
            ring.next = (ring.next + 1) % RING;
            self.chip.w16(RXQ_IDX, ring.next as u16);
            left -= 1;
        }
    }

    fn watchdog(&mut self) {
        // Away scanning: what we'd measure isn't about our access point.
        if self.peer.as_ref().is_some_and(|p| p.channel != self.channel) { return; }
        let (alarms, cck) = self.false_alarms();
        self.alarms = alarms;
        let linked = self.peer.as_ref().filter(|p| p.joined).map(|p| p.signal as u8);
        // Receiver gain: as sensitive as the noise allows, and not more than it takes to
        // hear our access point (with a margin of 10 dB).
        const MIN: u8 = 0x1E;
        let (low, high, steps) = match linked {
            Some(s) => (s.clamp(MIN, 0x32), (s + 10).clamp(MIN, 0x5A), [0x200, 0x300, 0x400]),
            None => (MIN, 0x5A, [500, 8000, 10_000]),
        };
        let g = match alarms {
            n if n > steps[2] => self.gain + 4,
            n if n > steps[1] => self.gain + 2,
            n if n < steps[0] => self.gain.saturating_sub(2),
            _ => self.gain,
        };
        self.set_gain(g.clamp(MIN.max(low.min(high)), high));
        let cca = match linked {
            Some(26..) => 0xCD,
            Some(11..) => 0x83,
            _ if cck > 1000 => 0x83,
            _ => 0x40,
        };
        if cca != self.cck_cca { self.cck_cca = cca; self.chip.w8(0xA0A, cca); }

        let Some(s) = linked else { return };
        self.chip.h2c(H2C_SIGNAL, &[0, 0x20, s, 0]);
        let Some(p) = &mut self.peer else { return };
        // Going up a class takes 5 dB more than staying in it.
        let (mut high, mut middle) = (50, 20);
        if matches!(p.level, Level::Middle | Level::Low) { high += 5; }
        if p.level == Level::Low { middle += 5; }
        let level = if s > high { Level::High } else if s > middle { Level::Middle } else { Level::Low };
        if level != p.level { p.level = level; self.send_rates(); }
    }
}
