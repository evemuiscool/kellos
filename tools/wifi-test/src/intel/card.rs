//! A simulated AX200 or AX210 in a room with simulated access points. Strict: it panics
//! at what a real one would choke on.
use super::device::{Device, Regs, IRQ_ALIVE, IRQ_RX, IRQ_TX};
use super::fw::{calibration, Firmware};
use super::msg::*;
use crate::ap::Ap;
use crate::frame::*;
use crate::station::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn mem(at: u64, len: usize) -> Vec<u8> { assert!(at != 0); unsafe { std::slice::from_raw_parts(at as *const u8, len) }.to_vec() }
fn put(at: u64, b: &[u8]) { assert!(at != 0); unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), at as *mut u8, b.len()) } }
fn m16(at: u64) -> u16 { u16::from_le_bytes(mem(at, 2).try_into().unwrap()) }
fn m32(at: u64) -> u32 { u32::from_le_bytes(mem(at, 4).try_into().unwrap()) }
fn m64(at: u64) -> u64 { u64::from_le_bytes(mem(at, 8).try_into().unwrap()) }
fn now() -> u64 { crate::time::monotonic_ns() / 1_000_000 }

const SKU: [u32; 3] = [0x610D0, 0, 0];

#[derive(Default)]
struct Ring { tfds: u64, counts: u64, size: usize, read: u16 }

#[derive(Default)]
struct Running {
    loaded: bool,
    said_alive: bool,
    free: u64, used: u64, filled: u64,
    rx_at: usize, rx_told: usize,
    queues: HashMap<u16, Ring>,
    next_queue: u16,
    commands: usize,
    phy: Option<u8>,
    bound: bool,
    mac_added: bool,
    bssid: Mac,
    assoc: bool,
    aid: u32,
    station: Option<Mac>,
    rates_set: bool,
    protected_until: u64,
    /// channel, until when
    scan: Option<(u8, u64)>,
}

struct State {
    ax210: bool,
    mac: Mac,
    file: Vec<u8>,
    pnvm: Option<Vec<u8>>,
    regs: HashMap<u32, u32>,
    internal_at: [u32; 2],
    causes: u32,
    mask: u32,
    off: bool,
    run: Running,
    aps: Vec<Ap>,
    scanned: HashMap<u8, u32>,
    mute_after: usize,
}

#[derive(Clone)]
pub struct Card(Arc<Mutex<State>>);

impl Card {
    pub fn new(ax210: bool, mac: Mac, aps: Vec<Ap>, file: &[u8], pnvm: Option<Vec<u8>>) -> Card {
        Card(Arc::new(Mutex::new(State {
            ax210, mac, file: file.to_vec(), pnvm, regs: HashMap::new(), internal_at: [0; 2], causes: 0, mask: 0, off: true, run: Running::default(), aps,
            scanned: HashMap::new(), mute_after: usize::MAX,
        })))
    }
    fn s(&self) -> std::sync::MutexGuard<'_, State> { self.0.lock().unwrap() }
    pub fn ap<T>(&self, i: usize, f: impl FnOnce(&mut Ap) -> T) -> T { f(&mut self.s().aps[i]) }
    pub fn settled(&self) -> bool { let s = self.s(); s.run.assoc && s.run.protected_until == 0 }
    pub fn scanned(&self, c: u8) -> u32 { *self.s().scanned.get(&c).unwrap_or(&0) }
    pub fn scanning(&self) -> bool { self.s().run.scan.is_some() }
    pub fn crash(&self) { let mut s = self.s(); s.run = Running::default(); s.causes |= 1 << 25; }
    pub fn is_off(&self) -> bool { self.s().off }
    pub fn mute_after(&self, n: usize) { self.s().mute_after = n; }
    /// Time passes.
    pub fn tick(&self) { self.s().tick() }
}

impl Regs for Card {
    fn r32(&self, r: u32) -> u32 {
        let s = self.s();
        let v = s.regs.get(&r).copied().unwrap_or(0);
        let w = s.mac;
        match r {
            0x024 => v | 1 << 27 | (v & 1 << 2 != 0) as u32,
            0x028 => if s.ax210 { 0x420 } else { 0x340 },
            0x09C => if s.ax210 { 0x0010_D000 } else { 0x0010_5000 },
            0x380 => u32::from_le_bytes([w[3], w[2], w[1], w[0]]), // the chip's own address
            0x384 => u32::from_le_bytes([w[5], w[4], 0, 0]),
            0x450 => 0,
            0x41C => 0xDEAD,
            _ => v,
        }
    }
    fn w32(&self, r: u32, v: u32) {
        let mut s = self.s();
        match r {
            0x020 => {
                if v & 1 << 7 != 0 { s.run = Running::default(); s.off = true; s.causes = 0; s.regs.insert(0x024, 0); return; }
                let done = if v & 1 << 9 != 0 { 1 << 8 } else { 0 };
                s.regs.insert(r, v | done);
            }
            0x444 => s.internal_at[0] = v,
            0x44C => { let at = s.internal_at[0]; s.internal(at, v); }
            0x460 => s.kick((v >> 16) as u16, v as u16),
            0x1C80 => {
                assert_eq!(v % 8, 0);
                s.run.rx_told = v as usize;
                if s.run.loaded && !s.run.said_alive { s.alive(); }
            }
            0x2808 => { let o = s.regs.get(&r).copied().unwrap_or(0); s.regs.insert(r, o & !v); }
            _ => { s.regs.insert(r, v); }
        }
    }
    fn w8(&self, _: u32, _: u8) {}
    fn set_irqs(&self, mask: u32) { self.s().mask = mask; }
    fn causes(&self) -> u32 { let mut s = self.s(); let c = s.causes & s.mask; s.causes &= !c; c }
}

impl State {
    fn reg64(&self, r: u32) -> u64 { self.regs.get(&r).copied().unwrap_or(0) as u64 | (self.regs.get(&(r + 4)).copied().unwrap_or(0) as u64) << 32 }

    fn internal(&mut self, at: u32, v: u32) {
        assert_eq!(at >> 24, 3);
        assert!(self.regs.get(&0x024).is_some_and(|g| g & 1 << 3 != 0), "asleep");
        let r = (at & 0xFF_FFFF) - if self.ax210 { 0x30_0000 } else { 0 };
        // The AX200 gets 20 bits of the address; its 0xA0xxxx registers are at 0x0xxxx.
        match r & 0xF_FFFF {
            0x0_5C44 => { assert_eq!(v, 1); self.load(); }
            0x0_5C04 if v & 3 == 3 => { self.regs.insert(0x2808, 1 << 2); }
            0x0_5C04 => {
                assert_eq!(v, 1 << 20);
                let scratch = m64(self.reg64(0x118) + 88);
                let c = calibration(self.pnvm.as_ref().unwrap(), SKU, 0x42, 0x10D).unwrap();
                assert!(mem(m64(scratch + 16), m32(scratch + 24) as usize) == c);
                self.say(0xC, PNVM_COMPLETE, 0x8000, &[0; 4]);
            }
            0x0_5C10 => { self.regs.insert(0x2808, 1 << 2); }
            0x0_5C00 => assert_eq!(v, 1 << 24),
            r => panic!("write to {r:#x}"),
        }
    }

    fn sections(&self, fw: &Firmware, dram: u64) {
        for (table, sections) in [&fw.umac, &fw.lmac, &fw.paging].into_iter().enumerate() {
            let table = dram + table as u64 * 512;
            for i in 0..64 {
                let at = m64(table + i * 8);
                match sections.get(i as usize) { Some(s) => assert!(mem(at, s.len()) == *s), None => assert_eq!(at, 0) }
            }
        }
    }

    fn load(&mut self) {
        let file = self.file.clone();
        let fw = Firmware::parse(&file).unwrap();
        let mut r = Running { loaded: true, next_queue: 1, ..Running::default() };
        let cmd;
        if self.ax210 {
            let c = self.reg64(0x118);
            let scratch = m64(c + 88);
            assert_eq!((m32(c + 96), m16(scratch + 4)), (1660, 1660 / 4));
            assert_eq!(m32(scratch + 8), 0xF_0000);
            assert!(mem(self.reg64(0x120), self.regs[&0x128] as usize) == fw.loader);
            assert_eq!(self.regs[&0x000] & 2, 2);
            (r.free, r.used, r.filled) = (m64(scratch + 48), m64(c + 60), m64(c + 16));
            assert_eq!(1 << m16(c + 70), 512);
            cmd = Ring { tfds: m64(c + 52), size: 8 << m16(c + 68), ..Ring::default() };
            assert!(m64(c + 8) != 0 && m64(c + 24) != 0 && m64(c + 32) != 0);
            self.sections(&fw, scratch + 124);
            self.regs.insert(0x2808, 1 << 1);
        } else {
            let c = self.reg64(0x040);
            assert_eq!((m16(c), m16(c + 4)), (0x340, 1792 / 4));
            assert_eq!(m32(c + 8), 1 << 8 | 9 << 4 | 4 << 9);
            (r.free, r.used, r.filled) = (m64(c + 24), m64(c + 32), m64(c + 40));
            cmd = Ring { tfds: m64(c + 48), size: 8 << mem(c + 56, 1)[0], ..Ring::default() };
            self.sections(&fw, c + 192);
        }
        r.queues.insert(0, cmd);
        self.run = r;
        self.off = false;
        self.causes |= IRQ_ALIVE;
    }

    fn alive(&mut self) {
        self.run.said_alive = true;
        let mut b = vec![0; 144];
        b[..2].copy_from_slice(&0xCAFEu16.to_le_bytes());
        b[20..24].copy_from_slice(&0x80_0000u32.to_le_bytes());
        if self.ax210 { for i in 0..3 { b[116 + 4 * i..120 + 4 * i].copy_from_slice(&SKU[i].to_le_bytes()); } }
        self.say(0, ALIVE, 0x8000, &b);
    }

    fn packet(group: u8, cmd: u8, sequence: u16, data: &[u8]) -> Vec<u8> {
        Msg::new().u32(data.len() as u32 + 4).u8(cmd).u8(group).u16(sequence).bytes(data).0
    }
    fn say(&mut self, group: u8, cmd: u8, sequence: u16, data: &[u8]) { self.deliver(&Self::packet(group, cmd, sequence, data)); }

    /// Fill the next buffer.
    fn deliver(&mut self, b: &[u8]) {
        let r = &mut self.run;
        assert!(r.loaded && b.len() <= 4096);
        let i = r.rx_at % 512;
        assert_ne!(i, r.rx_told % 512, "no receive buffer");
        let (id, addr) = if self.ax210 { (m16(r.free + 16 * i as u64) as u64, m64(r.free + 16 * i as u64 + 8)) } else { let d = m64(r.free + 8 * i as u64); (d & 0xFFF, d & !0xFFF) };
        assert!((1..=504).contains(&id) && addr % 4096 == 0);
        put(addr, b);
        if !self.ax210 && b.len() + 4 <= 4096 { put(addr + b.len().next_multiple_of(64) as u64, &0x5555_0000u32.to_le_bytes()); }
        if self.ax210 {
            put(r.used + 32 * i as u64, &[0; 32]);
            put(r.used + 32 * i as u64 + 4, &(id as u16).to_le_bytes());
        } else { put(r.used + 4 * i as u64, &(id as u32).to_le_bytes()); }
        r.rx_at += 1;
        let filled = if self.ax210 { r.rx_at % 512 } else { r.rx_at & 0xFFF } as u16;
        put(r.filled, &filled.to_le_bytes());
        self.causes |= IRQ_RX;
    }

    fn kick(&mut self, queue: u16, to: u16) {
        if !self.run.loaded { return; }
        let wrap = if self.ax210 { 0xFFFF } else { 0xFF };
        loop {
            let q = self.run.queues.get_mut(&queue).unwrap_or_else(|| panic!("no queue {queue}"));
            if q.read == to { break; }
            let slot = q.read as usize % q.size;
            let tfd = mem(q.tfds + 256 * slot as u64, 256);
            let count = if q.counts != 0 { m16(q.counts + 2 * slot as u64) } else { 0 };
            q.read = q.read.wrapping_add(1) & wrap;
            let next = q.read;
            let n = le16(&tfd, 0).unwrap() as usize;
            assert!((1..=3).contains(&n));
            let pieces: Vec<Vec<u8>> = (0..n).map(|i| mem(le64(&tfd, 2 + 10 * i + 2).unwrap(), le16(&tfd, 2 + 10 * i).unwrap() as usize)).collect();
            assert!(pieces[0].len() <= 20);
            if queue == 0 { self.command(&pieces.concat(), slot); } else { self.transmit(queue, slot, next, count, &pieces); }
        }
    }

    fn command(&mut self, b: &[u8], slot: usize) {
        let (cmd, group, sequence) = (b[0], b[1], le16(b, 2).unwrap());
        assert_eq!(sequence, slot as u16 & 0xFF);
        assert_eq!(le16(b, 4).unwrap() as usize, b.len() - 8);
        let d = &b[8..];
        self.run.commands += 1;
        if self.run.commands > self.mute_after { return; }
        let u = |at| le32(d, at).unwrap();
        let mut answer = vec![0u8; 4];
        let mut after: Vec<(u8, u8, Vec<u8>)> = vec![];
        let size = match (group, cmd) {
            (SYSTEM, INIT_CONFIG) => { assert_eq!(u(0), 2); 4 }
            (REGULATORY, NVM_COMPLETE) => { after.push((0, INIT_COMPLETE, vec![0; 4])); 4 }
            (REGULATORY, NVM_INFO) => {
                answer = Msg::new().u32(0).u32(0).u32(3).u32(3).u32(3).u32(1).u32(if self.ax210 { 110 } else { 51 }).0;
                // Channels 12, 13: listen only; 14: not at all.
                for i in 0..110 { answer.extend_from_slice(&(if i == 13 { 0u32 } else if i == 11 || i == 12 { 1 } else { 9 }).to_le_bytes()); }
                4
            }
            (LONG, TX_ANTENNAS) => { assert_eq!(u(0), 3); 4 }
            (LONG, BLUETOOTH) | (SYSTEM, SOC_CONFIG) => 8,
            (LONG, DEVICE_POWER) => 4,
            (LONG, COUNTRY) => {
                answer = Msg::new().u32(0).u16(0x4445).u16(0).to(16).u32(51).0;
                for i in 0..51 { answer.extend_from_slice(&(if i == 13 { 0u32 } else { 9 }).to_le_bytes()); }
                if d[..2] == [0x5A, 0x5A] { after.push((0, COUNTRY_CHANGED, vec![0x45, 0x44, 1, 0])); }
                28
            }
            (LONG, SCAN_CONFIG) => 12,
            (LONG, MAC_CONTEXT) => {
                assert_eq!(d[16..22], self.mac);
                assert_eq!(u(4) == ADD, !self.run.mac_added);
                self.run.mac_added = true;
                self.run.assoc = u(100) != 0;
                self.run.aid = u(136);
                self.run.bssid.copy_from_slice(&d[24..30]);
                if self.run.assoc { assert!(self.run.station == Some(self.run.bssid) && u(136) != 0); }
                148
            }
            (LONG, PHY_CONTEXT) => {
                match u(4) { ADD => { assert!(self.run.phy.is_none()); self.run.phy = Some(d[8]) } REMOVE => { assert!(!self.run.bound); self.run.phy = None } _ => panic!() }
                assert_eq!(d[12] == 1, d[8] <= 14);
                32
            }
            (LONG, BINDING) => { self.run.bound = u(4) == ADD; assert!(self.run.phy.is_some()); 28 }
            (LONG, ADD_STATION) => {
                let to: Mac = d[8..14].try_into().unwrap();
                assert_eq!((d[0] == 1, to), (self.run.station.is_some(), self.run.bssid));
                self.run.station = Some(to);
                answer = vec![1, 0, 0, 0];
                48
            }
            (LONG, REMOVE_STATION) => { assert!(self.run.station.take().is_some() && !self.run.assoc); self.run.queues.retain(|q, _| *q == 0); 4 }
            (DATA_PATH, RATE_CONTROL) => { assert!(self.run.station.is_some()); self.run.rates_set = true; 28 }
            (LONG, QUEUE_CONFIG) => {
                assert!(self.run.station.is_some() && matches!(d[1], 0 | 15));
                let id = self.run.next_queue;
                self.run.next_queue += 1;
                // Not at the start, to see that it is believed.
                self.run.queues.insert(id, Ring { tfds: le64(d, 16).unwrap(), counts: le64(d, 8).unwrap(), size: 8 << u(4), read: 5 });
                answer = Msg::new().u16(id).u16(0).u16(5).u16(0).0;
                24
            }
            (MAC_CONF, SESSION_PROTECTION) => {
                if self.run.protected_until != 0 { after.push((MAC_CONF, SESSION_PROTECTION_STATE, vec![0; 16])); }
                if u(4) == ADD { assert!(self.run.bound); self.run.protected_until = now() + u(12) as u64; }
                else { self.run.protected_until = 0; }
                24
            }
            (LONG, FLUSH) => 8,
            (LONG, MULTICAST) => 12,
            (LONG, MAC_POWER) => 40,
            (LONG, SCAN_ABORT) => { self.run.scan = None; after.push((0, SCAN_COMPLETE, vec![0; 16])); 8 }
            (LONG, SCAN_REQUEST) => {
                assert!(self.run.scan.is_none());
                let c = d[52];
                *self.scanned.entry(c).or_default() += 1;
                self.run.scan = Some((c, now() + 45));
                let names = u(48);
                assert_eq!(le16(d, 8).unwrap() & 0x800 != 0, names == 0);
                // The probe requests it makes of the parts.
                let part = |i: usize| { let (at, len) = (le16(d, 596 + 4 * i).unwrap() as usize, le16(d, 598 + 4 * i).unwrap() as usize); &d[616 + at..616 + at + len] };
                let (head, band) = (part(0), part(if c <= 14 { 1 } else { 2 }));
                for i in (0..20).filter(|i| names >> i & 1 != 0) {
                    let at = 1132 + 34 * i;
                    let mut f = head[..24].to_vec();
                    put_ie(&mut f, IE_SSID, &d[at + 2..at + 2 + d[at + 1] as usize]);
                    f.extend_from_slice(band);
                    for ap in self.aps.iter_mut().filter(|a| a.channel.0 == c) { ap.rx(now(), &f); }
                }
                1940
            }
            _ => panic!("unknown command {group:x}.{cmd:02x}"),
        };
        assert_eq!(d.len(), size, "{group:x}.{cmd:02x}");
        self.say(group, cmd, sequence, &answer);
        for (g, c, d) in after { self.say(g, c, 0x8000, &d); }
    }

    /// The channel we are on because of the access point.
    fn home(&self) -> Option<u8> {
        let r = &self.run;
        r.phy.filter(|_| r.bound && (r.assoc || now() < r.protected_until))
    }

    fn transmit(&mut self, queue: u16, slot: usize, next: u16, count: u16, pieces: &[Vec<u8>]) {
        let b = pieces[..2].concat();
        assert_eq!((b[0], le16(&b, 2).unwrap()), (TX, (queue & 0x1F) << 8 | slot as u16 & 0xFF));
        assert!(self.run.station.is_some() && self.run.rates_set);
        let len = le16(&b, 4).unwrap() as usize;
        assert_eq!(count as usize, if self.ax210 { len } else { len.div_ceil(4) });
        let (at, flags, assist) = if self.ax210 { (32, le16(&b, 6).unwrap() as u32, le32(&b, 8).unwrap()) } else { (24, le32(&b, 8).unwrap(), le16(&b, 6).unwrap() as u32) };
        assert!(flags & 2 != 0 && (flags & 1 == 0 || le32(&b, 20) != Some(0)));
        let header = (assist >> 8 & 0x1F) as usize * 2;
        assert_eq!(b.len() - at, header + if assist & 1 << 13 != 0 { 2 } else { 0 });
        let mut f = b[at..at + header].to_vec();
        if let Some(p) = pieces.get(2) { f.extend_from_slice(p); }
        assert_eq!(f.len(), len);
        assert!(self.run.scan.is_none() || self.run.assoc, "sent while scanning");
        let home = self.home();
        assert!(home.is_some(), "sent without a channel");
        let mut heard = false;
        for ap in self.aps.iter_mut().filter(|a| Some(a.channel.0) == home && a.bssid[..] == f[4..10]) { ap.rx(now(), &f); heard = true; }
        let answer = Msg::new().u8(1).to(36).u16(queue).u16(0).u32(if heard { 1 } else { 0x83 }).u32(next as u32).0;
        self.say(0, TX, 0x8000, &answer);
        self.causes |= IRQ_TX;
    }

    fn tick(&mut self) {
        if let Some((_, until)) = self.run.scan { if now() >= until { self.run.scan = None; self.say(0, SCAN_COMPLETE, 0x8000, &[0; 16]); } }
        if self.run.protected_until != 0 && now() >= self.run.protected_until {
            self.run.protected_until = 0;
            self.say(MAC_CONF, SESSION_PROTECTION_STATE, 0x8000, &[0; 16]);
        }
        let channel = self.run.scan.map(|s| s.0).or(self.home());
        let mut frames = vec![];
        for ap in &mut self.aps {
            ap.tick(now());
            let air = std::mem::take(&mut ap.air);
            if Some(ap.channel.0) == channel { frames.extend(air.into_iter().map(|f| (ap.channel.0, f))); }
        }
        for (c, f) in frames {
            let to_us = f[4..10] == self.mac || f[4] & 1 != 0;
            if !to_us { continue; }
            let h = Hdr::parse(&f).unwrap();
            let pad = h.len % 4 != 0;
            // With the checksum at the end, as for frames it leaves alone.
            let mut d = Msg::new().u16((f.len() + 4 + pad as usize * 2) as u16).u8(2 << 4).u8(if pad { 0x20 } else { 0 }).to(12).u32(3);
            d = if self.ax210 { d.to(40).u8(45).u8(51).u8(c).u8(0).u32(now() as u32 * 1000).to(64) } else { d.to(32).u8(45).u8(51).u8(c).u8(0).u32(now() as u32 * 1000).to(48) };
            let d = d.bytes(&f[..h.len]).bytes(if pad { &[0; 2] } else { &[] }).bytes(&f[h.len..]).u32(0x1234_5678);
            let mut p = Self::packet(0, FRAME, 0x8000, &d.0);
            if self.ax210 { self.deliver(&p); continue; }
            // Pairs in a buffer: an empty notification first.
            let mut both = Self::packet(0, 0x55, 0x8000, &[0; 8]);
            both.resize(64, 0);
            both.append(&mut p);
            if both.len() <= 4096 { self.deliver(&both); }
        }
    }
}

/// What src/net/wifi/mod.rs does around a driver and the station.
pub struct World {
    pub card: Card,
    pub dev: Device<Card>,
    pub sta: Station,
    pub eth: Vec<Vec<u8>>,
    pub log: Vec<String>,
}

impl World {
    pub fn new(card: Card, dev: Device<Card>, caps: Caps) -> World {
        let mut x = 0x1234_5678_9ABC_DEF1u64;
        x ^= now();
        SEED.with(|s| s.set(x));
        World { card, dev, sta: Station::new(caps, rng), eth: vec![], log: vec![] }
    }
    pub fn now(&self) -> u64 { now() }
    pub fn act(&mut self) {
        while let Some(a) = self.sta.acts.pop_front() {
            match a {
                Act::Tune(c) => self.dev.tune(c),
                Act::Tx(f) => self.dev.send(&f),
                Act::Link(l) => self.dev.link(l.as_ref()),
                Act::Eth(e) => self.eth.push(e),
                Act::Carrier(_) => {}
                Act::Log(l) => self.log.push(l),
            }
        }
    }
    pub fn step(&mut self) {
        self.card.tick();
        let mut rx = vec![];
        self.dev.poll(&mut rx);
        for f in rx {
            assert!(f.signal == -45 && f.channel.0 != 0);
            self.sta.rx(now(), &f);
            self.act();
        }
        if now() >= self.sta.deadline() { self.sta.tick(now()); self.act(); }
    }
    pub fn until(&mut self, ms: u64, done: impl Fn(&World) -> bool) -> bool {
        let end = now() + ms;
        loop {
            self.step();
            if done(self) { return true; }
            if now() > end { return false; }
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
    pub fn connect(&mut self, ssid: &str, password: &str) {
        self.sta.connect(now(), Network::new(ssid.as_bytes(), password.as_bytes()).unwrap());
        self.act();
    }
}

thread_local!(static SEED: std::cell::Cell<u64> = const { std::cell::Cell::new(1) });
fn rng(b: &mut [u8]) {
    for b in b { SEED.with(|s| { let mut x = s.get(); x ^= x << 13; x ^= x >> 7; x ^= x << 17; s.set(x); *b = x as u8; }) }
}
