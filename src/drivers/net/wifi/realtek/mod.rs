//! Realtek 802.11n chips: what the family shares.
//!
//! These chips have a MAC configured through 8 to 32 bit registers, power-on sequences
//! given as lists of register steps, a one-time programmable memory (efuse) with the MAC
//! address and the factory's transmit power calibration, an 8051 that runs the firmware
//! (rate control), a mailbox to it ("H2C"), and a baseband through which the registers of
//! the radio of each antenna path are reached.
//!
//! Realtek publishes no datasheet: register meanings and sequences are as in their Linux
//! drivers (drivers/net/wireless/realtek/rtlwifi, GPL-2.0).
use crate::time::udelay;
use crate::timer::msleep;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::format;
use core::ptr::{read_volatile, write_volatile};

pub mod rtl8192ee;
mod rtl8192ee_tables;

const SYS_FUNC_EN: u16 = 0x0002;
const SYS_CLKR: u16 = 0x0008;
const EEPROM_CR: u16 = 0x000A;
const RSV_CTRL: u16 = 0x001C;
const EFUSE_CTRL: u16 = 0x0030;
const FW_DOWNLOAD: u16 = 0x0080;
const EFUSE_ACCESS: u16 = 0x00CF;
const H2C_FULL: u16 = 0x01CC;
const H2C_BOX: u16 = 0x01D0;
const H2C_BOX_EXT: u16 = 0x01F0;
const FW_START: u16 = 0x1000;
const FW_PAGE: usize = 4096;
const FW_MAX: usize = 0x8000;

pub const BIT: [u32; 32] = { let mut b = [0; 32]; let mut i = 0; while i < 32 { b[i] = 1 << i; i += 1; } b };
pub const ALL: u32 = !0;
/// Radio registers have 20 bits.
const RF_ALL: u32 = 0xFFFFF;

/// One step of a power sequence, on a byte register.
pub enum Step {
    /// register, mask, value
    Write(u16, u8, u8),
    Poll(u16, u8, u8),
}

/// An antenna path.
#[derive(Clone, Copy, PartialEq)]
pub enum Path { A, B }

pub struct Chip { mmio: u64, size: u64, h2c_box: u16 }

impl Chip {
    pub fn new(mmio: u64, size: u64) -> Chip { Chip { mmio, size, h2c_box: 0 } }

    fn at(&self, r: u16) -> u64 { assert!((r as u64) < self.size); self.mmio + r as u64 }
    pub fn r8(&self, r: u16) -> u8 { unsafe { read_volatile(self.at(r) as *const u8) } }
    pub fn r16(&self, r: u16) -> u16 { unsafe { read_volatile(self.at(r) as *const u16) } }
    pub fn r32(&self, r: u16) -> u32 { unsafe { read_volatile(self.at(r) as *const u32) } }
    // Writes are read back, so that they have arrived before what follows (often a delay).
    pub fn w8(&self, r: u16, v: u8) { unsafe { write_volatile(self.at(r) as *mut u8, v) }; self.r8(r); }
    pub fn w16(&self, r: u16, v: u16) { unsafe { write_volatile(self.at(r) as *mut u16, v) }; self.r16(r); }
    pub fn w32(&self, r: u16, v: u32) { unsafe { write_volatile(self.at(r) as *mut u32, v) }; self.r32(r); }
    /// Clear, then set bits of a byte register.
    pub fn mod8(&self, r: u16, clear: u8, set: u8) { self.w8(r, self.r8(r) & !clear | set); }

    /// The field `mask` of a 32-bit register.
    pub fn get(&self, r: u16, mask: u32) -> u32 { (self.r32(r) & mask) >> mask.trailing_zeros() }
    pub fn set(&self, r: u16, mask: u32, v: u32) {
        let v = if mask == ALL { v } else { self.r32(r) & !mask | v << mask.trailing_zeros() & mask };
        self.w32(r, v);
    }

    // ---------------- power ----------------

    pub fn run(&self, steps: &[Step]) -> bool {
        steps.iter().all(|s| match *s {
            Step::Write(r, mask, v) => { self.mod8(r, mask, v); true }
            Step::Poll(r, mask, v) => wait_us(50_000, || self.r8(r) & mask == v),
        })
    }

    // ---------------- efuse ----------------

    /// One byte of the raw efuse. None: the chip doesn't answer.
    pub fn efuse_byte(&self, addr: u16) -> Option<u8> {
        self.w8(EFUSE_CTRL + 1, addr as u8);
        self.mod8(EFUSE_CTRL + 2, 3, (addr >> 8) as u8 & 3);
        // Bit 7 written 0 starts a read, and reads 1 when it is done.
        self.mod8(EFUSE_CTRL + 3, 0x80, 0);
        if !wait_us(10_000, || self.r8(EFUSE_CTRL + 3) & 0x80 != 0) { return None; }
        udelay(50);
        Some(self.r8(EFUSE_CTRL))
    }

    /// The `N` bytes of settings the factory stored, 0xFF where it stored nothing.
    /// `len`: how much of the raw efuse holds them.
    pub fn efuse_map<const N: usize>(&self, len: u16) -> Result<[u8; N], String> {
        let cr = self.r8(EEPROM_CR);
        if cr == 0xFF { return Err(String::from("the card doesn't answer")); }
        if cr & 1 << 4 != 0 { return Err(String::from("settings in an EEPROM, not the efuse: not supported")); }
        if cr & 1 << 5 == 0 { return Err(String::from("the card found no settings in its efuse")); }
        self.w8(EFUSE_ACCESS, 0x69);
        self.w16(SYS_FUNC_EN, self.r16(SYS_FUNC_EN) | 1 << 12); // loader on
        self.w16(SYS_CLKR, self.r16(SYS_CLKR) | 1 << 5 | 1 << 1); // and its clock
        let mut raw = Vec::with_capacity(len as usize);
        for a in 0..len {
            let Some(b) = self.efuse_byte(a) else { break };
            raw.push(b);
        }
        self.w8(EFUSE_ACCESS, 0);
        if raw.len() != len as usize { return Err(format!("reading the efuse failed at byte {}", raw.len())); }
        Ok(efuse_decode(&raw))
    }

    // ---------------- firmware ----------------

    /// Load the firmware (with or without its 32-byte header, marked by `signature`) and
    /// start it.
    pub fn start_firmware(&mut self, file: &[u8], signature: u16) -> Result<(), String> {
        let code = match file {
            [a, b, ..] if u16::from_le_bytes([*a, *b]) & 0xFFF0 == signature && file.len() > 32 => &file[32..],
            _ => return Err(String::from("this isn't the chip's firmware")),
        };
        if code.len() > FW_MAX { return Err(format!("firmware of {} bytes is too large", code.len())); }
        if self.r8(FW_DOWNLOAD) & 0x80 != 0 { // some is running
            self.w8(FW_DOWNLOAD, 0);
            self.reset_8051();
        }
        self.w8(FW_DOWNLOAD, 0x05); // download on, clear the checksum result
        self.mod8(FW_DOWNLOAD + 2, 0x08, 0);
        for (n, page) in code.chunks(FW_PAGE).enumerate() {
            self.mod8(FW_DOWNLOAD + 2, 0x07, n as u8);
            for (i, b) in page.iter().enumerate() { self.w8(FW_START + i as u16, *b); }
            for i in page.len()..page.len().next_multiple_of(4) { self.w8(FW_START + i as u16, 0); }
            udelay(2);
        }
        self.mod8(FW_DOWNLOAD, 0x01, 0);
        if !wait_us(30_000, || self.r32(FW_DOWNLOAD) & 1 << 2 != 0) { return Err(String::from("the firmware arrived damaged")); }
        self.w32(FW_DOWNLOAD, self.r32(FW_DOWNLOAD) & !(1 << 6) | 1 << 1);
        self.reset_8051();
        self.h2c_box = 0;
        if !wait_us(150_000, || self.r32(FW_DOWNLOAD) & 1 << 6 != 0) { return Err(format!("the firmware didn't start ({:#x})", self.r32(FW_DOWNLOAD))); }
        Ok(())
    }

    fn reset_8051(&self) {
        self.mod8(RSV_CTRL + 1, 1, 0);
        self.mod8(SYS_FUNC_EN + 1, 1 << 2, 0);
        udelay(50);
        self.mod8(RSV_CTRL + 1, 0, 1);
        self.mod8(SYS_FUNC_EN + 1, 0, 1 << 2);
    }

    /// Command `id` to the firmware, with up to 7 bytes. False: it has stopped reading.
    pub fn h2c(&mut self, id: u8, args: &[u8]) -> bool {
        let n = self.h2c_box;
        if !wait_us(1000, || self.r8(H2C_FULL) & 1 << n == 0) { return false; }
        let mut b = [0; 8];
        b[0] = id;
        b[1..1 + args.len()].copy_from_slice(args);
        // The byte at `H2C_BOX` announces the command, so the rest goes first.
        if args.len() > 3 { for i in 0..4 { self.w8(H2C_BOX_EXT + 4 * n + i, b[4 + i as usize]); } }
        for i in 0..4 { self.w8(H2C_BOX + 4 * n + i, b[i as usize]); }
        self.h2c_box = (n + 1) % 4;
        true
    }

    // ---------------- baseband and radio ----------------

    pub fn load_baseband(&self, table: &[(u16, u32)]) {
        for &(r, v) in table {
            match r { 0xFE => msleep(50), _ => self.w32(r, v) }
            udelay(1);
        }
    }

    /// Until two reads agree: one now and then still has the result of the read before.
    pub fn rf_read(&self, path: Path, r: u8) -> u32 {
        let mut v = self.rf_read_once(path, r);
        for _ in 0..5 {
            let again = self.rf_read_once(path, r);
            if again == v { break; }
            v = again;
        }
        v
    }

    fn rf_read_once(&self, path: Path, r: u8) -> u32 {
        // Each path has its register number in its own "HSSI parameter 2", but both reads
        // start when bit 31 of path A's goes up. (Linux raises path B's, which does nothing:
        // it gets the result of an earlier read.)
        const EDGE: u32 = 1 << 31;
        let (own, pi, back, back_pi) = match path { Path::A => (0x824, 0x820, 0x8A0, 0x8B8), Path::B => (0x82C, 0x828, 0x8A4, 0x8BC) };
        self.w32(0x824, self.r32(0x824) & !EDGE);
        self.w32(own, self.r32(own) & !(0xFF << 23) & !EDGE | (r as u32) << 23);
        self.w32(0x824, self.r32(0x824) | EDGE);
        udelay(20);
        self.r32(if self.r32(pi) & BIT[8] != 0 { back_pi } else { back }) & RF_ALL
    }

    pub fn rf_write(&self, path: Path, r: u8, v: u32) {
        self.w32(match path { Path::A => 0x840, Path::B => 0x844 }, (r as u32) << 20 | v & RF_ALL);
    }

    pub fn rf_set(&self, path: Path, r: u8, mask: u32, v: u32) {
        self.rf_write(path, r, self.rf_read(path, r) & !mask | v << mask.trailing_zeros() & mask);
    }

    pub fn load_radio(&self, path: Path, table: &[(u16, u32)]) {
        // Software drives the radio's serial interface meanwhile.
        let (oe, hssi2, env) = match path { Path::A => (0x860, 0x824, 0x10), Path::B => (0x864, 0x82C, 0x10 << 16) };
        let saved = self.get(0x870, env);
        self.set(oe, 0x10 << 16, 1);
        udelay(1);
        self.set(oe, 0x10, 1);
        udelay(1);
        self.set(hssi2, 0x400, 0);
        udelay(1);
        self.set(hssi2, 0x800, 0);
        udelay(1);
        for &(r, v) in table {
            if r == 0xFE { msleep(50); continue; }
            let r = r as u8;
            self.rf_write(path, r, v);
            udelay(1);
            // These two sometimes need writing again.
            for _ in 0..6 {
                match r {
                    0xB6 if self.rf_read(path, r) >> 8 != v >> 8 => self.rf_write(path, r, v),
                    0xB2 if self.rf_read(path, r) != v => { self.rf_write(path, r, v); udelay(1); self.rf_write(path, 0x18, 0x0FC07); }
                    _ => break,
                }
                udelay(1);
            }
        }
        self.set(0x870, env, saved);
    }
}

/// Wait for `done`, at most about `us` microseconds. Sleeps when it takes long.
pub fn wait_us(us: u64, mut done: impl FnMut() -> bool) -> bool {
    let start = crate::time::monotonic_ns();
    loop {
        let waited = (crate::time::monotonic_ns() - start) / 1000;
        if done() { return true; }
        if waited > us { return false; }
        if waited > 2000 { msleep(1) } else { udelay(5) }
    }
}

/// The efuse is a log of records: a header with the block number (8 bytes each) and which
/// of its four words follow (0 bits); later records replace earlier ones.
fn efuse_decode<const N: usize>(raw: &[u8]) -> [u8; N] {
    let mut map = [0xFF; N];
    let mut bytes = raw.iter().copied();
    while let Some(h) = bytes.next().filter(|h| *h != 0xFF) {
        let (block, skip) = if h & 0x1F == 0x0F {
            // Two-byte header, for blocks from 16 on.
            let Some(x) = bytes.next() else { break };
            if x & 0x0F == 0x0F { continue; }
            ((x & 0xF0) >> 1 | h >> 5, x & 0x0F)
        } else {
            (h >> 4, h & 0x0F)
        };
        for word in 0..4 {
            if skip & 1 << word != 0 { continue; }
            let (Some(a), Some(b)) = (bytes.next(), bytes.next()) else { return map };
            if let Some(to) = map.get_mut(block as usize * 8 + word * 2..).and_then(|m| m.get_mut(..2)) { to.copy_from_slice(&[a, b]); }
        }
    }
    map
}

/// Turn ASPM off: these cards hang now and then when the link sleeps.
pub fn disable_aspm(dev: &crate::pci::Device) {
    if let Some(cap) = dev.find_capability(0x10) { dev.write16(cap + 0x10, dev.read16(cap + 0x10) & !3); }
}

/// Transmit power calibration for 2.4 GHz of one antenna path.
#[derive(Clone, Debug)]
pub struct TxPower {
    /// By channel group; CCK has a sixth for channel 14.
    cck: [u8; 6],
    ht40: [u8; 5],
    /// Added for OFDM, 20 MHz HT, and 20 MHz HT with two streams.
    ofdm: i8,
    ht20: i8,
    ht20_2s: i8,
}

impl TxPower {
    /// From the 18 bytes in the efuse map; None if never calibrated.
    pub fn parse(b: &[u8]) -> Option<TxPower> {
        let base = |b: u8| if b == 0xFF { 0x2D } else { b };
        let nibble = |n: u8| ((n << 4) as i8) >> 4;
        if b.len() < 18 || b[1] == 0xFF { return None; }
        let (one, two) = (b[11], b[12]);
        Some(TxPower {
            cck: core::array::from_fn(|i| base(b[i])),
            ht40: core::array::from_fn(|i| base(b[6 + i])),
            ht20: if one == 0xFF { 2 } else { nibble(one >> 4) },
            ofdm: if one == 0xFF { 4 } else { nibble(one & 15) },
            ht20_2s: if two == 0xFF { -2 } else { nibble(two & 15) },
        })
    }

    /// The setting (half dB steps) for `rate` (a hardware rate index), with `extra` for
    /// rates that may be louder.
    pub fn index(&self, channel: u8, rate: u8, extra: u8) -> u8 {
        let group = match channel { 0..=2 => 0, 3..=5 => 1, 6..=8 => 2, 9..=11 => 3, _ => 4 };
        let v = match rate {
            0..=3 => self.cck[if channel == 14 { 5 } else { group }] as i32,
            4..=11 => self.ht40[group] as i32 + self.ofdm as i32,
            12..=19 => self.ht40[group] as i32 + self.ht20 as i32,
            _ => self.ht40[group] as i32 + self.ht20 as i32 + self.ht20_2s as i32,
        };
        (v + extra as i32).clamp(0, 0x3F) as u8
    }
}

/// The hardware's index of a rate in 500 kb/s units: CCK 0 to 3, OFDM 4 to 11.
pub fn rate_index(rate: u8) -> Option<u8> {
    [2, 4, 11, 22, 12, 18, 24, 36, 48, 72, 96, 108].iter().position(|r| *r == rate & 0x7F).map(|i| i as u8)
}

pub fn load_firmware(name: &str) -> Result<Vec<u8>, String> {
    crate::kc::firmware::request(name).map_err(|_| format!("firmware {name} is missing"))
}
