//! Intel High Definition Audio controllers (PCI class 04:03: Intel PCH, AMD, NVIDIA,
//! QEMU's intel-hda / ich9-intel-hda) and their codecs.
//!
//! Controller: reset, CORB/RIRB command rings (polled; a codec that stops answering
//! switches the controller to the immediate-command registers, like Linux's single_cmd
//! fallback), one output stream descriptor per card, its buffer descriptor list with an
//! interrupt per period, MSI or INTx.
//!
//! Codecs: a generic parser (Linux's hda_generic, much reduced). The audio function
//! group's widgets are read; the analog output pins the BIOS marked as connected are
//! taken (the front line out, headphones, speakers; surround/center jacks and digital
//! HDMI/S/PDIF pins are left alone), and a path from each back to a DAC is found through
//! mixers and selectors, preferring a DAC another pin already uses. Along the paths
//! selectors are pointed, mixer inputs unmuted (the other inputs, e.g. the analog
//! loopback, muted), amplifiers set to 0 dB, pins enabled (HP drive, EAPD). All DACs play
//! the same stream (one stream tag), so every jack gets the same stereo signal.
//!
//! Volume: "Master" is the DACs' output amplifiers (0..nsteps, with their dB scale);
//! the switch mutes them and the pins.
use super::pcm::{Config, PcmOps};
use super::params::{self, HwCaps, Mask};
use crate::dma::{dma_alloc_coherent, DmaDevice};
use crate::pci::{self, Device};
use crate::serial_println;
use crate::sync::{Mutex, SpinLock};
use crate::syscall::errno::*;
use crate::vfs::Result;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

// Controller registers.
const GCAP: u64 = 0x00;
const GCTL: u64 = 0x08;
const STATESTS: u64 = 0x0E;
const INTCTL: u64 = 0x20;
const INTSTS: u64 = 0x24;
const CORBLBASE: u64 = 0x40;
const CORBUBASE: u64 = 0x44;
const CORBWP: u64 = 0x48;
const CORBRP: u64 = 0x4A;
const CORBCTL: u64 = 0x4C;
const CORBSIZE: u64 = 0x4E;
const RIRBLBASE: u64 = 0x50;
const RIRBUBASE: u64 = 0x54;
const RIRBWP: u64 = 0x58;
const RINTCNT: u64 = 0x5A;
const RIRBCTL: u64 = 0x5C;
const RIRBSTS: u64 = 0x5D;
const RIRBSIZE: u64 = 0x5E;
const ICOI: u64 = 0x60;
const ICII: u64 = 0x64;
const ICIS: u64 = 0x68;
const SD_BASE: u64 = 0x80;
// Stream descriptor registers (from its base).
const SD_CTL: u64 = 0x00;
const SD_STS: u64 = 0x03;
const SD_LPIB: u64 = 0x04;
const SD_CBL: u64 = 0x08;
const SD_LVI: u64 = 0x0C;
const SD_FMT: u64 = 0x12;
const SD_BDPL: u64 = 0x18;
const SD_BDPU: u64 = 0x1C;
const SD_CTL_SRST: u32 = 1;
const SD_CTL_RUN: u32 = 2;
const SD_CTL_INT: u32 = 0x1C; // IOCE | FEIE | DEIE
const SD_STS_MASK: u8 = 0x1C; // BCIS | FIFOE | DESE

// Verbs.
const GET_PARAM: u32 = 0xF00;
const GET_CONN_LIST: u32 = 0xF02;
const SET_CONN_SEL: u32 = 0x701;
const SET_POWER: u32 = 0x705;
const SET_STREAM: u32 = 0x706;
const SET_PIN_CTL: u32 = 0x707;
const SET_EAPD: u32 = 0x70C;
const GET_EAPD: u32 = 0xF0C;
const GET_CONFIG_DEFAULT: u32 = 0xF1C;
const SET_FORMAT4: u32 = 0x2; // 4-bit verbs, 16-bit payload
const SET_AMP4: u32 = 0x3;
const GET_AMP4: u32 = 0xB;
const P_VENDOR: u32 = 0x00;
const P_NODES: u32 = 0x04;
const P_FG_TYPE: u32 = 0x05;
const P_WCAPS: u32 = 0x09;
const P_PCM: u32 = 0x0A;
const P_PINCAP: u32 = 0x0C;
const P_AMP_IN: u32 = 0x0D;
const P_CONN_LEN: u32 = 0x0E;
const P_AMP_OUT: u32 = 0x12;

const W_OUT: u8 = 0;
const W_MIXER: u8 = 2;
const W_SELECTOR: u8 = 3;
const W_PIN: u8 = 4;

const WCAP_IN_AMP: u32 = 1 << 1;
const WCAP_OUT_AMP: u32 = 1 << 2;
const WCAP_AMP_OVERRIDE: u32 = 1 << 3;
const WCAP_FORMAT_OVERRIDE: u32 = 1 << 4;
const WCAP_CONN_LIST: u32 = 1 << 8;
const WCAP_DIGITAL: u32 = 1 << 9;
const WCAP_POWER: u32 = 1 << 10;

const PINCAP_OUT: u32 = 1 << 4;
const PINCAP_HP: u32 = 1 << 3;
const PINCAP_EAPD: u32 = 1 << 16;

const MAX_BUFFER: usize = 512 * 1024;
const MAX_PERIODS: usize = 32;
const STREAM_TAG: u32 = 1;

#[derive(Clone, Debug, Default)]
struct Widget {
    nid: u8,
    caps: u32,
    conns: Vec<u8>,
    pin_cfg: u32,
    pin_caps: u32,
    amp_in: u32,
    amp_out: u32,
    pcm: u32,
}

impl Widget {
    fn ty(&self) -> u8 { ((self.caps >> 20) & 0xF) as u8 }
}

/// Amplifier capabilities: (offset = 0 dB step, steps, step size in 0.25 dB - 1, mute).
fn amp_fields(c: u32) -> (u32, u32, u32, bool) { (c & 0x7F, (c >> 8) & 0x7F, (c >> 16) & 0x7F, c & (1 << 31) != 0) }

struct Codec {
    addr: u8,
    vendor: u32,
    afg: u8,
    widgets: Vec<Widget>,
}

impl Codec {
    fn w(&self, nid: u8) -> Option<&Widget> { self.widgets.iter().find(|w| w.nid == nid) }
}

/// One routed output: the pin, the path back to its DAC ((nid, input index) hops).
#[derive(Clone, Debug)]
struct OutPath { pin: u8, hops: Vec<(u8, usize)>, dac: u8 }

pub struct Hda {
    pub pci: Device,
    mmio: u64,
    iss: u32,
    oss: u32,
    corb: (u64, u64),
    rirb: (u64, u64),
    corb_n: u16,
    rirb_n: u16,
    cmd: Mutex<CmdState>,
    single_cmd: AtomicBool,
    codec_addr: u8,
    pub codec_name: String,
    pub codec_vendor: u32,
    paths: Vec<OutPath>,
    dacs: Vec<u8>,
    /// Master volume amps: (nid, amp caps); pins with a mute bit.
    vol_amps: Vec<(u8, u32)>,
    mute_pins: Vec<u8>,
    bdl: (u64, u64),
    rates: Vec<u32>,
    bits32: Option<u32>,
    pub irq_desc: SpinLock<String>,
    /// The PCM to tell about periods (set once the card exists).
    pub substream: spin::Once<Arc<super::pcm::Substream>>,
    pub vol: SpinLock<([u32; 2], [bool; 2])>,
    fmt: AtomicU32,
    /// A period ended; the tasklet tells the PCM.
    period_pending: AtomicBool,
}

struct CmdState { corb_wp: u16, rirb_rp: u16 }

fn r32(a: u64) -> u32 { unsafe { read_volatile(a as *const u32) } }
fn w32(a: u64, v: u32) { unsafe { write_volatile(a as *mut u32, v) } }
fn r16(a: u64) -> u16 { unsafe { read_volatile(a as *const u16) } }
fn w16(a: u64, v: u16) { unsafe { write_volatile(a as *mut u16, v) } }
fn r8(a: u64) -> u8 { unsafe { read_volatile(a as *const u8) } }
fn w8(a: u64, v: u8) { unsafe { write_volatile(a as *mut u8, v) } }

fn wait_until(ms: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = crate::time::tsc_deadline_ms(ms);
    while !crate::time::tsc_passed(end) {
        if f() { return true; }
        crate::time::udelay(10);
    }
    f()
}

/// Every controller found (the interrupt handler walks them).
static CONTROLLERS: SpinLock<Vec<Arc<Hda>>> = SpinLock::new(Vec::new());

pub fn is_hda(d: &Device) -> bool { d.class == 0x04 && d.subclass == 0x03 }

impl Hda {
    fn reg(&self, r: u64) -> u64 { self.mmio + r }
    fn sd(&self) -> u64 { self.mmio + SD_BASE + 0x20 * self.iss as u64 } // first output stream

    /// Probe a controller and its codecs. Ok(None): nothing analog to play on.
    pub fn probe(d: Device) -> core::result::Result<Option<Arc<Hda>>, String> {
        let Some(pci::Bar::Memory { addr, size, .. }) = d.bar_info(0) else { return Err("BAR0 is not MMIO".into()) };
        let mmio = crate::vmm::ioremap(addr, size.max(0x1000), crate::pat::CacheType::Uncached).map_err(|e| format!("ioremap: {}", e))?;
        d.enable_bus_master();
        // Snooping (cache-coherent DMA) on the chipsets that need it set.
        match d.vendor {
            0x8086 => {
                let v = d.read8(0x44);
                pci::write_sized(d.bus, d.dev, d.func, 0x44, (v & !7) as u32, 1); // TCSEL: TC0
            }
            0x1002 | 0x1022 => {
                let v = d.read8(0x42);
                pci::write_sized(d.bus, d.dev, d.func, 0x42, ((v & !7) | 2) as u32, 1); // ATI/AMD: enable snoop
            }
            _ => {}
        }
        let gcap = r16(mmio + GCAP);
        let iss = ((gcap >> 8) & 0xF) as u32;
        let oss = ((gcap >> 12) & 0xF) as u32;
        if oss == 0 { return Err("no output streams".into()); }
        let dma = DmaDevice::new("hda", Some(d)).with_mask_bits(if gcap & 1 != 0 { 64 } else { 32 });

        // Reset.
        w32(mmio + INTCTL, 0);
        w32(mmio + GCTL, r32(mmio + GCTL) & !1);
        if !wait_until(100, || r32(mmio + GCTL) & 1 == 0) { return Err("controller reset did not start".into()); }
        crate::time::udelay(500);
        w32(mmio + GCTL, r32(mmio + GCTL) | 1);
        if !wait_until(100, || r32(mmio + GCTL) & 1 != 0) { return Err("controller did not leave reset".into()); }
        crate::timer::msleep(2); // codecs need 521 us to request their address
        let codecs = r16(mmio + STATESTS);
        w16(mmio + STATESTS, codecs);

        let alloc = |n| dma_alloc_coherent(&dma, n, gcap & 1 == 0).map_err(|_| String::from("no DMA memory"));
        let corb = alloc(4096)?;
        let rirb = alloc(4096)?;
        let bdl = alloc(4096)?;
        // Size capability (register bits 7:4, shifted down): bit 2 = 256 entries, bit 1 = 16, bit 0 = 2.
        let size_sel = |cap: u8| -> (u8, u16) { if cap & 4 != 0 { (2, 256) } else if cap & 2 != 0 { (1, 16) } else { (0, 2) } };
        // CORB.
        w8(mmio + CORBCTL, 0);
        wait_until(10, || r8(mmio + CORBCTL) & 2 == 0);
        let (sel, corb_n) = size_sel(r8(mmio + CORBSIZE) >> 4);
        w8(mmio + CORBSIZE, (r8(mmio + CORBSIZE) & !3) | sel);
        w32(mmio + CORBLBASE, corb.1 as u32);
        w32(mmio + CORBUBASE, (corb.1 >> 32) as u32);
        w16(mmio + CORBWP, 0);
        w16(mmio + CORBRP, 0x8000);
        wait_until(10, || r16(mmio + CORBRP) & 0x8000 != 0); // some controllers never show it
        w16(mmio + CORBRP, 0);
        wait_until(10, || r16(mmio + CORBRP) & 0x8000 == 0);
        w8(mmio + CORBCTL, 2);
        // RIRB.
        w8(mmio + RIRBCTL, 0);
        wait_until(10, || r8(mmio + RIRBCTL) & 2 == 0);
        let (sel, rirb_n) = size_sel(r8(mmio + RIRBSIZE) >> 4);
        w8(mmio + RIRBSIZE, (r8(mmio + RIRBSIZE) & !3) | sel);
        w32(mmio + RIRBLBASE, rirb.1 as u32);
        w32(mmio + RIRBUBASE, (rirb.1 >> 32) as u32);
        w16(mmio + RIRBWP, 0x8000);
        w16(mmio + RINTCNT, 1);
        // DMA on, response flag on (RINTFL; the controller interrupt stays off in INTCTL,
        // responses are polled): QEMU, like some hardware, stops after RINTCNT responses
        // until that flag is set and cleared.
        w8(mmio + RIRBCTL, 3);
        let rirb_rp = r16(mmio + RIRBWP) % rirb_n;

        let mut hda = Hda {
            pci: d, mmio, iss, oss, corb, rirb, corb_n, rirb_n,
            cmd: Mutex::new(CmdState { corb_wp: r16(mmio + CORBWP) % corb_n, rirb_rp }),
            single_cmd: AtomicBool::new(false),
            codec_addr: 0, codec_name: String::new(), codec_vendor: 0,
            paths: Vec::new(), dacs: Vec::new(), vol_amps: Vec::new(), mute_pins: Vec::new(),
            bdl, rates: Vec::new(), bits32: None,
            irq_desc: SpinLock::new(String::from("none")),
            substream: spin::Once::new(),
            vol: SpinLock::new(([0; 2], [true; 2])),
            fmt: AtomicU32::new(0),
            period_pending: AtomicBool::new(false),
        };
        serial_println!("[hda] {:02x}:{:02x}.{} {:04x}:{:04x}: {} in / {} out streams, codecs {:#x}",
            d.bus, d.dev, d.func, d.vendor, d.device, iss, oss, codecs);

        // The first codec with analog outputs.
        for addr in 0..15u8 {
            if codecs & (1 << addr) == 0 { continue; }
            match hda.read_codec(addr) {
                Some(c) => {
                    let paths = route(&c);
                    serial_println!("[hda]   codec {}: {:08x} ({}), AFG {:#x}, {} widgets, {} analog outputs",
                        addr, c.vendor, codec_name(c.vendor), c.afg, c.widgets.len(), paths.len());
                    if !paths.is_empty() && hda.paths.is_empty() {
                        hda.codec_addr = addr;
                        hda.codec_vendor = c.vendor;
                        hda.codec_name = codec_name(c.vendor);
                        hda.setup_paths(&c, paths);
                    }
                }
                None => serial_println!("[hda]   codec {}: no answer", addr),
            }
        }
        if hda.paths.is_empty() { return Ok(None); }
        let hda = Arc::new(hda);
        x86_64::instructions::interrupts::without_interrupts(|| CONTROLLERS.lock().push(hda.clone()));
        let irq = setup_irq(&hda.pci);
        *hda.irq_desc.lock() = irq;
        // Interrupts: global enable + our output stream.
        w32(mmio + INTCTL, (1 << 31) | (1 << hda.iss));
        Ok(Some(hda))
    }

    // ---------------- commands ----------------

    /// Send a verb (12-bit verb + 8-bit payload, or 4-bit verb + 16-bit payload) to
    /// node `nid` of codec `cad`, return the response.
    fn verb(&self, cad: u8, nid: u8, verb: u32, payload: u32) -> Option<u32> {
        let cmd = ((cad as u32) << 28) | ((nid as u32) << 20) | if verb <= 0xF { (verb << 16) | (payload & 0xFFFF) } else { (verb << 8) | (payload & 0xFF) };
        let mut st = self.cmd.lock();
        if self.single_cmd.load(Ordering::Relaxed) { return self.immediate(cmd); }
        let wp = (st.corb_wp + 1) % self.corb_n;
        unsafe { write_volatile((self.corb.0 + 4 * wp as u64) as *mut u32, cmd) };
        core::sync::atomic::fence(Ordering::SeqCst);
        w16(self.reg(CORBWP), wp);
        st.corb_wp = wp;
        let ok = wait_until(50, || r16(self.reg(RIRBWP)) % self.rirb_n != st.rirb_rp);
        if !ok {
            serial_println!("[hda] codec {} nid {:#x} verb {:#x}: no response (CORB rp {:#x} wp {:#x}, RIRB wp {:#x}), switching to immediate commands",
                cad, nid, verb, r16(self.reg(CORBRP)), r16(self.reg(CORBWP)), r16(self.reg(RIRBWP)));
            self.single_cmd.store(true, Ordering::Relaxed);
            w8(self.reg(CORBCTL), 0);
            w8(self.reg(RIRBCTL), 0);
            return self.immediate(cmd);
        }
        let mut resp = None;
        let wp_now = r16(self.reg(RIRBWP)) % self.rirb_n;
        while st.rirb_rp != wp_now {
            st.rirb_rp = (st.rirb_rp + 1) % self.rirb_n;
            let e = self.rirb.0 + 8 * st.rirb_rp as u64;
            let (r, ex) = unsafe { (read_volatile(e as *const u32), read_volatile((e + 4) as *const u32)) };
            if ex & 0x10 == 0 { resp = Some(r); } // not unsolicited
        }
        w8(self.reg(RIRBSTS), 5);
        resp
    }

    fn immediate(&self, cmd: u32) -> Option<u32> {
        if !wait_until(10, || r16(self.reg(ICIS)) & 1 == 0) { return None; }
        w16(self.reg(ICIS), 2); // clear IRV
        w32(self.reg(ICOI), cmd);
        w16(self.reg(ICIS), 1);
        if !wait_until(50, || r16(self.reg(ICIS)) & 3 == 2) { return None; }
        Some(r32(self.reg(ICII)))
    }

    fn param(&self, cad: u8, nid: u8, p: u32) -> u32 { self.verb(cad, nid, GET_PARAM, p).unwrap_or(0) }

    fn read_codec(&self, cad: u8) -> Option<Codec> {
        let vendor = self.verb(cad, 0, GET_PARAM, P_VENDOR)?;
        let nodes = self.param(cad, 0, P_NODES);
        let (start, count) = (((nodes >> 16) & 0xFF) as u8, (nodes & 0xFF) as u8);
        let afg = (start..start.saturating_add(count)).find(|&n| self.param(cad, n, P_FG_TYPE) & 0xFF == 1)?;
        self.verb(cad, afg, SET_POWER, 0);
        crate::timer::msleep(10);
        let afg_amp_in = self.param(cad, afg, P_AMP_IN);
        let afg_amp_out = self.param(cad, afg, P_AMP_OUT);
        let afg_pcm = self.param(cad, afg, P_PCM);
        let wn = self.param(cad, afg, P_NODES);
        let (ws, wc) = (((wn >> 16) & 0xFF) as u8, (wn & 0xFF) as u8);
        let mut widgets = Vec::new();
        for nid in ws..ws.saturating_add(wc) {
            let caps = self.param(cad, nid, P_WCAPS);
            let mut w = Widget { nid, caps, ..Default::default() };
            w.amp_in = if caps & WCAP_AMP_OVERRIDE != 0 { self.param(cad, nid, P_AMP_IN) } else { afg_amp_in };
            w.amp_out = if caps & WCAP_AMP_OVERRIDE != 0 { self.param(cad, nid, P_AMP_OUT) } else { afg_amp_out };
            w.pcm = if caps & WCAP_FORMAT_OVERRIDE != 0 { self.param(cad, nid, P_PCM) } else { afg_pcm };
            if caps & WCAP_CONN_LIST != 0 { w.conns = self.conn_list(cad, nid); }
            if w.ty() == W_PIN {
                w.pin_cfg = self.verb(cad, nid, GET_CONFIG_DEFAULT, 0).unwrap_or(0);
                w.pin_caps = self.param(cad, nid, P_PINCAP);
            }
            widgets.push(w);
        }
        Some(Codec { addr: cad, vendor, afg, widgets })
    }

    fn conn_list(&self, cad: u8, nid: u8) -> Vec<u8> {
        let len = self.param(cad, nid, P_CONN_LEN);
        let long = len & 0x80 != 0;
        let n = (len & 0x7F) as usize;
        let per = if long { 2 } else { 4 };
        let mut out: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < n {
            let r = self.verb(cad, nid, GET_CONN_LIST, i as u32).unwrap_or(0);
            for j in 0..per {
                if i + j >= n { break; }
                let (e, range) = if long { ((r >> (16 * j)) & 0x7FFF, (r >> (16 * j)) & 0x8000 != 0) }
                    else { ((r >> (8 * j)) & 0x7F, (r >> (8 * j)) & 0x80 != 0) };
                if range {
                    if let Some(&prev) = out.last() { for x in prev as u32 + 1..=e { out.push(x as u8); } }
                } else {
                    out.push(e as u8);
                }
            }
            i += per;
        }
        out
    }

    // ---------------- output paths ----------------

    fn amp(&self, nid: u8, output: bool, index: usize, gain: u32, mute: bool) {
        let payload = (if output { 1 << 15 } else { 1 << 14 }) | (3 << 12) | ((index as u32 & 0xF) << 8) | (if mute { 0x80 } else { 0 }) | (gain & 0x7F);
        self.verb(self.codec_addr, nid, SET_AMP4, payload);
    }

    fn setup_paths(&mut self, c: &Codec, paths: Vec<OutPath>) {
        let cad = c.addr;
        self.codec_addr = cad;
        let mut dacs: Vec<u8> = Vec::new();
        for p in &paths {
            // Every node on the path: powered, routed, unmuted.
            for (i, &(nid, idx)) in p.hops.iter().enumerate() {
                let w = c.w(nid).unwrap();
                if w.caps & WCAP_POWER != 0 { self.verb(cad, nid, SET_POWER, 0); }
                if w.conns.len() > 1 && matches!(w.ty(), W_SELECTOR | W_PIN) { self.verb(cad, nid, SET_CONN_SEL, idx as u32); }
                if w.caps & WCAP_IN_AMP != 0 && w.ty() != W_PIN {
                    let (ofs, _, _, _) = amp_fields(w.amp_in);
                    let n = if w.ty() == W_MIXER { w.conns.len() } else { 1 };
                    for k in 0..n.max(1) {
                        let on = w.ty() != W_MIXER || k == idx;
                        self.amp(nid, false, k, ofs, !on);
                    }
                }
                if w.caps & WCAP_OUT_AMP != 0 && i > 0 {
                    let (ofs, _, _, _) = amp_fields(w.amp_out);
                    self.amp(nid, true, 0, ofs, false);
                }
            }
            let pin = c.w(p.pin).unwrap();
            if pin.caps & WCAP_POWER != 0 { self.verb(cad, p.pin, SET_POWER, 0); }
            let device = (pin.pin_cfg >> 20) & 0xF;
            let hp = device == 2 && pin.pin_caps & PINCAP_HP != 0;
            self.verb(cad, p.pin, SET_PIN_CTL, if hp { 0xC0 } else { 0x40 });
            if pin.caps & WCAP_OUT_AMP != 0 { self.amp(p.pin, true, 0, amp_fields(pin.amp_out).0, false); self.mute_pins.push(p.pin); }
            if pin.pin_caps & PINCAP_EAPD != 0 {
                let e = self.verb(cad, p.pin, GET_EAPD, 0).unwrap_or(0);
                self.verb(cad, p.pin, SET_EAPD, (e & 0xFF) | 2);
            }
            let dac = c.w(p.dac).unwrap();
            if dac.caps & WCAP_POWER != 0 { self.verb(cad, p.dac, SET_POWER, 0); }
            if !dacs.contains(&p.dac) { dacs.push(p.dac); }
            serial_println!("[hda]   {} ({:#x}) <- {}", pin_name(pin.pin_cfg), p.pin,
                p.hops.iter().skip(1).map(|h| format!("{:#x}", h.0)).collect::<Vec<_>>().join(" <- "));
        }
        // Rates and sample sizes every DAC supports.
        let mut pcm = !0u32;
        for &d in &dacs {
            let w = c.w(d).unwrap();
            pcm &= w.pcm;
            if w.caps & WCAP_OUT_AMP != 0 && amp_fields(w.amp_out).1 > 0 { self.vol_amps.push((d, w.amp_out)); }
        }
        const RATES: [u32; 12] = [8000, 11025, 16000, 22050, 32000, 44100, 48000, 88200, 96000, 176400, 192000, 384000];
        self.rates = RATES.iter().enumerate().filter(|(i, _)| pcm & (1 << i) != 0).map(|(_, &r)| r).collect();
        if self.rates.is_empty() { self.rates = alloc::vec![48000]; }
        self.bits32 = if pcm & (1 << 20) != 0 { Some(32) } else if pcm & (1 << 19) != 0 { Some(24) } else { None };
        self.dacs = dacs;
        self.paths = paths;
        // Volume: 0 dB to start with (or the top of the range if it doesn't reach).
        if let Some(&(_, caps)) = self.vol_amps.first() {
            let (ofs, steps, _, _) = amp_fields(caps);
            let v = ofs.min(steps);
            *self.vol.lock() = ([v, v], [true, true]);
        }
        self.apply_volume();
    }

    /// Master volume range: (steps, min dB*100, step dB*100), if there is a volume control.
    pub fn volume_range(&self) -> Option<(u32, i32, i32)> {
        let &(_, caps) = self.vol_amps.first()?;
        let (ofs, steps, size, _) = amp_fields(caps);
        let step = (size as i32 + 1) * 25;
        Some((steps, -(ofs as i32) * step, step))
    }

    pub fn set_volume(&self, v: [u32; 2], on: [bool; 2]) {
        let max = self.volume_range().map_or(0, |r| r.0);
        *self.vol.lock() = ([v[0].min(max), v[1].min(max)], on);
        self.apply_volume();
    }

    fn apply_volume(&self) {
        let (v, on) = *self.vol.lock();
        for &(nid, _) in &self.vol_amps {
            for ch in 0..2 {
                let payload = (1 << 15) | (if ch == 0 { 1 << 13 } else { 1 << 12 }) | (if on[ch] { 0 } else { 0x80 }) | (v[ch] & 0x7F);
                self.verb(self.codec_addr, nid, SET_AMP4, payload);
            }
        }
        for &pin in &self.mute_pins {
            for ch in 0..2 {
                let payload = (1 << 15) | (if ch == 0 { 1 << 13 } else { 1 << 12 }) | (if on[ch] { 0 } else { 0x80 });
                self.verb(self.codec_addr, pin, SET_AMP4, payload);
            }
        }
    }

    /// The current output amp value of the first volume amp (debugging).
    pub fn read_amp(&self) -> Option<u32> {
        let &(nid, _) = self.vol_amps.first()?;
        self.verb(self.codec_addr, nid, GET_AMP4, (1 << 15) | (1 << 13))
    }

    pub fn describe_paths(&self) -> String {
        self.paths.iter().map(|p| format!("{:#x}<-dac {:#x}", p.pin, p.dac)).collect::<Vec<_>>().join(", ")
    }

    /// Service an interrupt: acknowledge, report the period.
    fn irq(&self) -> bool {
        let sts = r32(self.reg(INTSTS));
        if sts == 0 || sts == !0 { return false; }
        if sts & (1 << self.iss) != 0 {
            let s = r8(self.sd() + SD_STS);
            w8(self.sd() + SD_STS, s & SD_STS_MASK);
            if s & 0x04 != 0 { self.period_pending.store(true, Ordering::Release); PERIOD_TASKLET.schedule(); }
        }
        // Anything else (other streams, the RIRB): acknowledge.
        for i in 0..(self.iss + self.oss) {
            if i != self.iss && sts & (1 << i) != 0 { let a = self.mmio + SD_BASE + 0x20 * i as u64 + SD_STS; w8(a, r8(a)); }
        }
        if sts & (1 << 30) != 0 { w8(self.reg(RIRBSTS), 5); }
        true
    }
}

/// Routing: the analog outputs to drive and a path to a DAC for each.
fn route(c: &Codec) -> Vec<OutPath> {
    let mut pins: Vec<&Widget> = c.widgets.iter().filter(|w| {
        let conn = w.pin_cfg >> 30;
        let device = (w.pin_cfg >> 20) & 0xF;
        w.ty() == W_PIN && w.caps & WCAP_DIGITAL == 0 && w.pin_caps & PINCAP_OUT != 0 && conn != 1 && device <= 2
    }).collect();
    // Line outs: only the front one (lowest association, then sequence).
    fn key(w: &Widget) -> (u32, u32) { ((w.pin_cfg >> 4) & 0xF, w.pin_cfg & 0xF) }
    let front = pins.iter().filter(|w| (w.pin_cfg >> 20) & 0xF == 0).min_by_key(|w| key(w)).map(|w| w.nid);
    pins.retain(|w| (w.pin_cfg >> 20) & 0xF != 0 || Some(w.nid) == front);
    pins.sort_by_key(|w| ((w.pin_cfg >> 20) & 0xF, key(w)));
    let mut out: Vec<OutPath> = Vec::new();
    for pin in pins {
        let used: Vec<u8> = out.iter().map(|p| p.dac).collect();
        let found = find_path(c, pin.nid, Some(&used), &mut Vec::new()).or_else(|| find_path(c, pin.nid, None, &mut Vec::new()));
        if let Some(hops) = found {
            let dac = hops.last().unwrap().0;
            out.push(OutPath { pin: pin.nid, hops, dac });
        }
    }
    out
}

/// Depth-first search from `nid` to an analog DAC (one of `want` if given); returns the
/// hops (node, index of the next node in its connection list), ending at the DAC.
fn find_path(c: &Codec, nid: u8, want: Option<&[u8]>, seen: &mut Vec<u8>) -> Option<Vec<(u8, usize)>> {
    let w = c.w(nid)?;
    if seen.contains(&nid) || seen.len() > 6 { return None; }
    if w.ty() == W_OUT {
        if w.caps & WCAP_DIGITAL != 0 { return None; }
        if want.is_some_and(|ws| !ws.contains(&nid)) { return None; }
        return Some(alloc::vec![(nid, 0)]);
    }
    if !seen.is_empty() && !matches!(w.ty(), W_MIXER | W_SELECTOR) { return None; }
    seen.push(nid);
    for (i, &n) in w.conns.iter().enumerate() {
        if let Some(mut rest) = find_path(c, n, want, seen) {
            seen.pop();
            rest.insert(0, (nid, i));
            return Some(rest);
        }
    }
    seen.pop();
    None
}

fn pin_name(cfg: u32) -> &'static str {
    match (cfg >> 20) & 0xF { 0 => "line out", 1 => "speaker", 2 => "headphones", _ => "output" }
}

fn codec_name(vendor: u32) -> String {
    let v = vendor >> 16;
    let d = vendor & 0xFFFF;
    match v {
        0x10EC => format!("Realtek ALC{:x}", match d { 0x1168 => 0x1220, 0x1220 => 0x1220, x => x }),
        0x1AF4 => String::from("QEMU HDA codec"),
        0x8086 => format!("Intel {:04x}", d),
        0x10DE => format!("NVIDIA HDMI {:04x}", d),
        0x1002 => format!("ATI/AMD HDMI {:04x}", d),
        0x14F1 => format!("Conexant {:04x}", d),
        0x111D | 0x8384 => format!("IDT/Sigmatel {:04x}", d),
        0x11D4 => format!("Analog Devices AD{:04x}", d),
        0x1106 => format!("VIA VT{:04x}", d),
        0x1013 => format!("Cirrus Logic CS{:04x}", d),
        _ => format!("{:08x}", vendor),
    }
}

/// HDA stream format word for `cfg`.
fn format_word(cfg: &Config, bits32: Option<u32>) -> Option<u16> {
    let (base44, mult, div) = match cfg.rate {
        8000 => (false, 1, 6), 11025 => (true, 1, 4), 16000 => (false, 1, 3), 22050 => (true, 1, 2),
        32000 => (false, 2, 3), 44100 => (true, 1, 1), 48000 => (false, 1, 1), 88200 => (true, 2, 1),
        96000 => (false, 2, 1), 176400 => (true, 4, 1), 192000 => (false, 4, 1), _ => return None,
    };
    let bits = match (cfg.format, bits32) {
        (params::FORMAT_S16_LE, _) => 1,
        (params::FORMAT_S32_LE, Some(32)) => 4,
        (params::FORMAT_S32_LE, Some(24)) => 3,
        _ => return None,
    };
    Some(((base44 as u16) << 14) | ((mult - 1) << 11) | ((div - 1) << 8) | (bits << 4) | (cfg.channels as u16 - 1))
}

impl super::Mixer for Hda {
    fn volume_range(&self) -> Option<(u32, i32, i32)> { Hda::volume_range(self) }
    fn volume(&self) -> ([u32; 2], [bool; 2]) { *self.vol.lock() }
    fn set_volume(&self, v: [u32; 2], on: [bool; 2]) { Hda::set_volume(self, v, on) }
}

impl PcmOps for Hda {
    fn caps(&self) -> HwCaps {
        let mut formats = alloc::vec![params::FORMAT_S16_LE];
        if self.bits32.is_some() { formats.push(params::FORMAT_S32_LE); }
        HwCaps {
            access: Mask::of(&[params::ACCESS_MMAP_INTERLEAVED, params::ACCESS_RW_INTERLEAVED]),
            formats: Mask::of(&formats),
            channels: (2, 2),
            rates: self.rates.clone(),
            period_bytes: (128, (MAX_BUFFER / 2) as u32),
            periods: (2, MAX_PERIODS as u32),
            buffer_bytes_max: MAX_BUFFER as u32,
            byte_step: 128,
            info: params::INFO_MMAP | params::INFO_MMAP_VALID | params::INFO_INTERLEAVED | params::INFO_BLOCK_TRANSFER | params::INFO_PAUSE,
        }
    }

    fn prepare(&self, cfg: &Config, buf: u64) -> Result<()> {
        let fmt = format_word(cfg, self.bits32).ok_or(EINVAL)?;
        let sd = self.sd();
        // Stop and reset the stream descriptor.
        w32(sd + SD_CTL, r32(sd + SD_CTL) & !(SD_CTL_RUN | SD_CTL_INT) & 0x00FF_FFFF);
        wait_until(10, || r32(sd + SD_CTL) & SD_CTL_RUN == 0);
        w8(sd + SD_STS, SD_STS_MASK);
        w8(sd + SD_CTL, r8(sd + SD_CTL) | SD_CTL_SRST as u8);
        if !wait_until(10, || r8(sd + SD_CTL) & 1 != 0) { serial_println!("[hda] stream reset did not start"); }
        w8(sd + SD_CTL, r8(sd + SD_CTL) & !(SD_CTL_SRST as u8));
        if !wait_until(10, || r8(sd + SD_CTL) & 1 == 0) { return Err(EIO); }
        // Buffer descriptor list: one entry per period, each interrupting.
        let pb = cfg.period_bytes() as u64;
        for i in 0..cfg.periods {
            let e = self.bdl.0 + 16 * i as u64;
            unsafe {
                write_volatile(e as *mut u64, buf + pb * i as u64);
                write_volatile((e + 8) as *mut u32, pb as u32);
                write_volatile((e + 12) as *mut u32, 1);
            }
        }
        core::sync::atomic::fence(Ordering::SeqCst);
        w32(sd + SD_BDPL, self.bdl.1 as u32);
        w32(sd + SD_BDPU, (self.bdl.1 >> 32) as u32);
        w32(sd + SD_CBL, cfg.buffer_bytes() as u32);
        w16(sd + SD_LVI, (cfg.periods - 1) as u16);
        w16(sd + SD_FMT, fmt);
        w8(sd + SD_CTL + 2, (r8(sd + SD_CTL + 2) & 0x0F) | ((STREAM_TAG as u8) << 4));
        // The codec: every DAC on this stream, in this format.
        self.fmt.store(fmt as u32, Ordering::Relaxed);
        for &d in &self.dacs {
            self.verb(self.codec_addr, d, SET_STREAM, STREAM_TAG << 4);
            self.verb(self.codec_addr, d, SET_FORMAT4, fmt as u32);
        }
        crate::time::udelay(100);
        Ok(())
    }

    fn trigger(&self, start: bool) {
        let sd = self.sd();
        let ctl = r32(sd + SD_CTL) & 0x00FF_FFFF;
        if start {
            w32(sd + SD_CTL, ctl | SD_CTL_RUN | SD_CTL_INT);
        } else {
            w32(sd + SD_CTL, ctl & !(SD_CTL_RUN | SD_CTL_INT));
            w8(sd + SD_STS, SD_STS_MASK);
        }
    }

    fn pointer(&self) -> usize { r32(self.sd() + SD_LPIB) as usize }
}

/// MSI if it can, else INTx; one handler for every controller.
fn setup_irq(d: &Device) -> String {
    if let Ok(m) = crate::msi::enable_msi(d, 1, irq_handler) {
        return format!("MSI vector {:#x}", m.vector);
    }
    use crate::interrupts::{request_irq, IrqSource};
    match request_irq(IrqSource::PciIntx(d.irq_line()), irq_handler) {
        Ok(v) => format!("INTx line {} (vector {:#x})", d.irq_line(), v),
        Err(e) => format!("no interrupt ({})", e),
    }
}

/// Bottom half: the PCM's pointer update and wakeups run here (softirq context), not in
/// the interrupt handler.
static PERIOD_TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("hda", periods);

fn periods() {
    let ctls: Vec<Arc<Hda>> = CONTROLLERS.lock().clone();
    for c in ctls {
        if c.period_pending.swap(false, Ordering::AcqRel) {
            if let Some(ss) = c.substream.get() { ss.period_elapsed(); }
        }
    }
}

fn irq_handler() -> u8 {
    for c in CONTROLLERS.lock().iter() { c.irq(); }
    crate::interrupts::IRQ_NONE
}

/// The buffer for a controller's playback stream.
pub fn alloc_buffer(h: &Hda) -> Option<((u64, u64), usize)> {
    let dma = DmaDevice::new("hda", Some(h.pci)).with_mask_bits(if r16(h.mmio + GCAP) & 1 != 0 { 64 } else { 32 });
    dma_alloc_coherent(&dma, MAX_BUFFER, r16(h.mmio + GCAP) & 1 == 0).ok().map(|b| (b, MAX_BUFFER))
}
