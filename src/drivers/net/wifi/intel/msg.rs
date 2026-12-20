//! Messages to and from the firmware of Intel's 802.11ax cards, in the versions release
//! 72 uses: building and parsing only. Layouts are those of Linux's
//! drivers/net/wireless/intel/iwlwifi/fw/api (GPL-2.0 OR BSD-3-Clause); tools/wifi-test
//! compares ours with them.
use crate::net::wifi::frame::*;
use crate::net::wifi::station::Link;
use alloc::vec::Vec;

// Groups of commands. What has no other group is sent in LONG, and answered in it or in 0.
pub const LONG: u8 = 1;
pub const SYSTEM: u8 = 2;
pub const MAC_CONF: u8 = 3;
pub const DATA_PATH: u8 = 5;
pub const REGULATORY: u8 = 0xC;

// Commands of LONG.
pub const ALIVE: u8 = 0x01;
pub const ERROR: u8 = 0x02;
pub const INIT_COMPLETE: u8 = 0x04;
pub const PHY_CONTEXT: u8 = 0x08;
pub const SCAN_CONFIG: u8 = 0x0C;
pub const SCAN_REQUEST: u8 = 0x0D;
pub const SCAN_ABORT: u8 = 0x0E;
pub const SCAN_COMPLETE: u8 = 0x0F;
pub const ADD_STATION: u8 = 0x18;
pub const REMOVE_STATION: u8 = 0x19;
pub const TX: u8 = 0x1C;
pub const QUEUE_CONFIG: u8 = 0x1D;
pub const FLUSH: u8 = 0x1E;
pub const MAC_CONTEXT: u8 = 0x28;
pub const BINDING: u8 = 0x2B;
pub const DEVICE_POWER: u8 = 0x77;
pub const TX_ANTENNAS: u8 = 0x98;
pub const BLUETOOTH: u8 = 0x9B;
pub const MAC_POWER: u8 = 0xA9;
pub const FRAME: u8 = 0xC1;
pub const BLOCK_ACK: u8 = 0xC5;
pub const COUNTRY: u8 = 0xC8;
pub const COUNTRY_CHANGED: u8 = 0xC9;
pub const MULTICAST: u8 = 0xD0;
// SYSTEM
pub const SOC_CONFIG: u8 = 0x01;
pub const INIT_CONFIG: u8 = 0x03;
// MAC_CONF
pub const SESSION_PROTECTION: u8 = 0x05;
pub const SESSION_PROTECTION_STATE: u8 = 0xFB;
// DATA_PATH
pub const RATE_CONTROL: u8 = 0x0F;
// REGULATORY
pub const NVM_COMPLETE: u8 = 0x00;
pub const NVM_INFO: u8 = 0x02;
pub const PNVM_COMPLETE: u8 = 0xFE;

/// What we send and parse: group, command, version of the command, of the answer. A
/// firmware that has others is not one we know how to talk to. (0: not looked at.)
pub const VERSIONS: &[(u8, u8, u8, u8)] = &[
    (LONG, PHY_CONTEXT, 3, 0), (LONG, SCAN_CONFIG, 5, 0), (LONG, SCAN_REQUEST, 15, 0), (LONG, ADD_STATION, 12, 0),
    (LONG, REMOVE_STATION, 2, 0), (LONG, QUEUE_CONFIG, 2, 0), (LONG, MAC_CONTEXT, 5, 0), (LONG, BINDING, 2, 0),
    (LONG, BLUETOOTH, 6, 0), (MAC_CONF, SESSION_PROTECTION, 1, 0), (DATA_PATH, RATE_CONTROL, 4, 0), (REGULATORY, NVM_INFO, 0, 4),
];

/// Capabilities of the firmware that what we send depends on.
pub mod capa {
    /// It asks us to announce the country, and knows what is allowed there.
    pub const COUNTRY: usize = 1;
    /// One radio per band, at once.
    pub const TWO_RADIOS: usize = 40;
    pub const NEEDED: &[(usize, &str)] = &[(39, "bindings with a radio"), (44, "its own airtime quotas"), (43, "rate control"), (54, "session protection")];
}

pub const ADD: u32 = 1;
pub const MODIFY: u32 = 2;
pub const REMOVE: u32 = 3;
/// "No such context".
const NONE: u32 = !0;

/// The only station entry we use: the access point.
pub const STATION: u8 = 0;
/// Traffic identifiers of our two queues: management frames and all else.
pub const TID_MGMT: u8 = 15;
pub const TID_DATA: u8 = 0;

/// Little-endian fields, one after another.
#[derive(Default)]
pub struct Msg(pub Vec<u8>);
impl Msg {
    pub fn new() -> Msg { Msg::default() }
    pub fn u8(mut self, v: u8) -> Msg { self.0.push(v); self }
    pub fn u16(self, v: u16) -> Msg { self.bytes(&v.to_le_bytes()) }
    pub fn u32(self, v: u32) -> Msg { self.bytes(&v.to_le_bytes()) }
    pub fn u64(self, v: u64) -> Msg { self.bytes(&v.to_le_bytes()) }
    pub fn bytes(mut self, v: &[u8]) -> Msg { self.0.extend_from_slice(v); self }
    /// Zeros up to a length.
    pub fn to(mut self, len: usize) -> Msg { debug_assert!(self.0.len() <= len); self.0.resize(len, 0); self }
}

pub fn le32(b: &[u8], at: usize) -> Option<u32> { Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().unwrap())) }
pub fn le64(b: &[u8], at: usize) -> Option<u64> { Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().unwrap())) }

// ---------------- rates ----------------

/// Legacy rates in the order the hardware numbers them (500 kb/s units): CCK, then OFDM.
const RATES: [u8; 12] = [2, 4, 11, 22, 12, 18, 24, 36, 48, 72, 96, 108];
fn rate_index(r: u8) -> Option<usize> { RATES.iter().position(|x| *x == r & 0x7F) }

/// Rates to answer (acknowledge) at: the basic ones, and those mandatory ones below them.
/// Bit masks of the CCK rates and of the OFDM rates.
pub fn answer_rates(rates: &[u8]) -> (u32, u32) {
    let basic = rates.iter().filter(|r| **r & 0x80 != 0).filter_map(|r| rate_index(*r)).fold(0u32, |m, i| m | 1 << i);
    let (mut cck, mut ofdm) = (basic & 0xF, basic >> 4);
    // Zero bits below the lowest: mandatory rates there are used too.
    let (lowest_cck, lowest_ofdm) = (cck.trailing_zeros(), ofdm.trailing_zeros());
    for i in [4, 2, 0] { if i < lowest_ofdm || i == 0 { ofdm |= 1 << i; } } // 24, 12, 6 Mb/s
    for i in 0..4 { if i < lowest_cck || i == 0 { cck |= 1 << i; } }
    (cck, ofdm)
}

/// The slowest rate both sides have, in the form transmit commands want it, on antenna A.
pub fn slow_rate(rates: &[u8], channel: Channel) -> u32 {
    let i = rates.iter().filter_map(|r| rate_index(*r)).min_by_key(|i| RATES[*i]).unwrap_or(if channel.is_5ghz() { 4 } else { 0 });
    1 << 14 | if i < 4 { i as u32 } else { 1 << 8 | (i - 4) as u32 }
}

// ---------------- contexts ----------------

/// Beacon timing, for following the access point's schedule.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Beacon { pub tsf: u64, pub heard: u32, pub dtim_count: u8, pub dtim_period: u8 }

impl Beacon {
    /// From a beacon frame received at `heard` on the card's clock.
    pub fn parse(f: &[u8], heard: u32) -> Option<Beacon> {
        let tsf = le64(f, 24)?;
        let (_, tim) = ies(f.get(36..)?).find(|(id, b)| *id == IE_TIM && b.len() >= 2)?;
        Some(Beacon { tsf, heard, dtim_count: tim[0], dtim_period: tim[1].max(1) })
    }
}

/// Our interface. `link`: whom it talks to; `beacon`: associated, and heard this.
pub fn mac_context(action: u32, mac: &Mac, link: Option<&Link>, beacon: Option<&Beacon>) -> Vec<u8> {
    let (cck, ofdm) = answer_rates(link.map_or(&[], |l| &l.rates));
    let is_2ghz = link.is_none_or(|l| !l.channel.is_5ghz());
    let mut m = Msg::new().u32(0).u32(action).u32(5 /* station */).u32(0)
        .bytes(mac).u16(0).bytes(link.map_or(&BROADCAST, |l| &l.bssid)).u16(0)
        .u32(cck).u32(ofdm).u32(0 /* protection */).u32(0 /* long preambles */).u32(if link.is_none_or(|l| l.short_slot || !is_2ghz) { 1 << 4 } else { 0 })
        // Multicast for us; until we know the beacons' schedule, beacons of anyone.
        .u32(1 << 2 | if beacon.is_none() { 1 << 6 } else { 0 })
        .u32(link.map_or(0, |l| l.qos as u32 | (l.ht.is_some() as u32) << 1));
    // Background, best effort, video, voice (and an unused one): contention window,
    // slots to wait, transmit FIFO, time limit (µs). 802.11's defaults.
    for (min, max, wait, fifo, limit) in [(15, 1023, 7, 1, 0), (15, 1023, 3, 2, 0), (7, 15, 2, 3, 3008), (3, 7, 2, 4, 1504)] {
        m = m.u16(min).u16(max).u8(wait).u8(1 << fifo).u16(limit);
    }
    m = m.to(100);
    let interval = link.map_or(100, |l| l.beacon_interval as u32);
    let (period, wait) = beacon.map_or((1, 0), |b| (b.dtim_period as u32, b.dtim_count as u32 * interval * 1024));
    m.u32(beacon.is_some() as u32)
        .u32(beacon.map_or(0, |b| b.heard.wrapping_add(wait)))
        .u64(beacon.map_or(0, |b| b.tsf.wrapping_add(wait as u64)))
        .u32(interval).u32(0).u32(interval * period).u32(0).u32(10).u32(link.map_or(0, |l| l.aid as u32))
        .u32(beacon.map_or(0, |b| b.heard))
        .to(148).0
}

pub fn phy_context(action: u32, channel: Channel, antennas: u8, radio: u32) -> Vec<u8> {
    let n = antennas.count_ones();
    Msg::new().u32(0).u32(action).u32(channel.0 as u32).u8(!channel.is_5ghz() as u8).u8(0 /* 20 MHz */).u8(0).u8(0)
        .u32(radio).u32((antennas as u32) << 1 | n << 10 | n << 12).u32(0).u32(0).0
}

/// Put our interface on the channel of the PHY context.
pub fn binding(action: u32, radio: u32) -> Vec<u8> {
    Msg::new().u32(0).u32(action).u32(0).u32(NONE).u32(NONE).u32(0).u32(radio).0
}

/// Stay on the channel although there is no association yet.
pub fn session_protection(action: u32, ms: u32) -> Vec<u8> {
    Msg::new().u32(0).u32(action).u32(0 /* to associate */).u32(ms * 1000 / 1024).u32(0).u32(0).0
}

pub fn station(link: &Link, modify: bool) -> Vec<u8> {
    let mut flags = 0;
    let mut mask = 3 << 26 | 3 << 28 | 1 << 17;
    if let Some(ht) = &link.ht {
        if ht[4] != 0 { flags |= 1 << 28; } // two streams
        // The longest aggregate it takes, and the spacing it needs in one.
        flags |= (ht[2] as u32 & 3) << 19 | (ht[2] as u32 >> 2 & 7) << 23;
        mask |= 0xF << 19 | 7 << 23;
    }
    Msg::new().u8(modify as u8).u8(0).u16(0xFFFF /* no aggregates from us */).u32(0).bytes(&link.bssid).u16(0).u8(STATION).u8(0).u16(0)
        .u32(flags).u32(mask).to(35).u8(0 /* an access point */).u16(link.aid).to(48).0
}

/// Which rates the firmware may choose from for frames to the access point.
pub fn rate_control(link: &Link, antennas: u8) -> Vec<u8> {
    let legacy = link.rates.iter().filter_map(|r| rate_index(*r)).fold(0u16, |m, i| m | 1 << i);
    let ht = link.ht.filter(|_| link.aid != 0);
    let two = antennas.count_ones() > 1;
    let (sgi, flags, mcs) = ht.map_or((0, 0, [0; 2]), |h| (h[0] >> 5 & 1, (two && h[1] & 3 != 0) as u16 | (h[0] as u16 & 1) << 1, [h[3] as u16, if two { h[4] as u16 } else { 0 }]));
    Msg::new().u8(STATION).to(4).u8(0 /* 20 MHz */).u8(ht.is_some() as u8).u8(antennas).u8(sgi).u16(flags).u16(legacy)
        .u16(mcs[0]).u16(0).u16(0).u16(mcs[1]).u16(0).u16(0).u16(0).u16(0).0
}

pub fn queue(tid: u8, entries: usize, counts: u64, descriptors: u64) -> Vec<u8> {
    Msg::new().u8(STATION).u8(tid).u16(1 /* on */).u32(entries.ilog2() - 3).u64(counts).u64(descriptors).0
}

pub fn flush() -> Vec<u8> { Msg::new().u32(STATION as u32).u16(0xFFFF).u16(0).0 }

/// Every multicast group, from this network.
pub fn multicast(bssid: &Mac) -> Vec<u8> { Msg::new().u8(0).u8(0).u8(0).u8(1).bytes(bssid).u16(0).0 }

/// No power saving between beacons.
pub fn mac_power() -> Vec<u8> { Msg::new().u32(0).u16(0).u16(25).to(40).0 }

// ---------------- scanning ----------------

/// Listen on one channel, asking for `names` (an empty one: for everybody) if there are
/// any. `away`: we have an access point to come back to in between.
pub fn scan(mac: &Mac, channel: Channel, names: &[Vec<u8>], ht: &[u8; 26], away: bool) -> Vec<u8> {
    let names = &names[..names.len().min(20)];
    let passive = names.is_empty();
    let named = names.len() == 1 && !names[0].is_empty();
    // All results, dwell longer where there is much; all antennas when asking for one.
    let flags = 1 << 1 | 1 << 7 | if passive { 1 << 11 } else { 0 } | if named { 1 << 6 } else { 0 };
    const PRIORITY: u32 = 6;
    let (out, back) = if away { (120, 30) } else { (0, 0) };
    let mut m = Msg::new().u32(0 /* our number for it */).u32(PRIORITY)
        .u16(flags).u8(0).u8(0 /* our interface */).u8(10).u8(10).u8(2).u8(8).u8(10).u8(0).u16(if named { 100 } else { 300 })
        .u32(out).u32(out).u32(back).u32(back).u32(PRIORITY).u8(110).u8(110).u8(0).u8(0);
    // The channel, with a bit for each name to ask for on it.
    m = m.u8(1 << 5).u8(1).u8(10).u8(2).u32((1u32 << names.len()) - 1).u8(channel.0).u8(!channel.is_5ghz() as u8).u8(1).u8(0);
    m = m.to(44 + 540).u16(0).u8(1 /* once */).u8(0).to(44 + 540 + 12);

    // The probe request: header and empty name, then what each band wants to hear.
    let mut f = header(PROBE_REQ, &BROADCAST, mac, &BROADCAST);
    put_ie(&mut f, IE_SSID, &[]);
    let mut parts = alloc::vec![(0, f.len())];
    for rates in [&RATES[..], &RATES[4..]] {
        let at = f.len();
        // The element with the first eight, and the rest.
        let mut sorted = rates.to_vec();
        sorted.sort_unstable();
        put_ie(&mut f, IE_RATES, &sorted[..8]);
        if sorted.len() > 8 { put_ie(&mut f, IE_XRATES, &sorted[8..]); }
        put_ie(&mut f, IE_HT_CAP, ht);
        parts.push((at, f.len() - at));
    }
    parts.extend([(f.len(), 0); 2]); // 6 GHz, all bands
    for (at, len) in parts { m = m.u16(at as u16).u16(len as u16); }
    m = m.bytes(&f).to(616 + 512).to(1132);
    for (i, n) in names.iter().enumerate() {
        let n = &n[..n.len().min(32)];
        m = m.u8(0).u8(n.len() as u8).bytes(n).to(1132 + (i + 1) * 34);
    }
    m.to(1940).0
}

// ---------------- what the firmware says ----------------

pub struct Alive {
    pub ok: bool,
    /// Where in the card's memory the two processors describe a crash.
    pub error_logs: [u32; 2],
    /// Which calibration the card wants; zeros: none.
    pub sku: [u32; 3],
}

pub fn alive(b: &[u8]) -> Option<Alive> {
    Some(Alive { ok: le16(b, 0)? == 0xCAFE, error_logs: [le32(b, 20)?, le32(b, 108)?], sku: [le32(b, 116)?, le32(b, 120)?, le32(b, 124)?] })
}

/// What a channel may be used for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Allowed { pub channel: u8, pub transmit: bool }

/// The order the firmware lists channels in (6 GHz ones would follow).
const CHANNELS: [u8; 51] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 36, 40, 44, 48, 52, 56, 60, 64, 68, 72, 76, 80, 84, 88, 92, 96, 100, 104, 108,
    112, 116, 120, 124, 128, 132, 136, 140, 144, 149, 153, 157, 161, 165, 169, 173, 177, 181,
];

/// A list of channel flags: bit 0: usable, bit 3: may transmit before hearing anyone.
fn channels(b: &[u8], at: usize, n: usize) -> Option<Vec<Allowed>> {
    let mut v = Vec::new();
    for (i, &channel) in CHANNELS.iter().enumerate().take(n) {
        let f = le32(b, at + 4 * i)?;
        if f & 1 != 0 { v.push(Allowed { channel, transmit: f & 1 << 3 != 0 }); }
    }
    Some(v)
}

pub struct Nvm { pub ghz5: bool, pub tx_antennas: u8, pub rx_antennas: u8, pub by_country: bool, pub channels: Vec<Allowed> }

pub fn nvm(b: &[u8]) -> Option<Nvm> {
    Some(Nvm {
        ghz5: le32(b, 8)? & 2 != 0, tx_antennas: le32(b, 12)? as u8 & 3, rx_antennas: le32(b, 16)? as u8 & 3,
        by_country: le32(b, 20)? != 0, channels: channels(b, 28, le32(b, 24)? as usize)?,
    })
}

/// Announce a country (two letters) and who said so.
pub fn country(code: u16, source: u8) -> Vec<u8> { Msg::new().u16(code).u8(source).to(28).0 }
/// "ZZ", "what is it now".
pub const COUNTRY_NOW: (u16, u8) = (0x5A5A, 0x10);

pub fn country_answer(b: &[u8]) -> Option<(u16, Vec<Allowed>)> { Some((le16(b, 4)?, channels(b, 20, le32(b, 16)? as usize)?)) }

pub struct Received {
    pub frame: Vec<u8>,
    pub channel: Channel,
    pub signal: i8,
    /// When, on the card's clock (µs).
    pub heard: u32,
}

/// A received frame; None if it is damaged.
pub fn received(b: &[u8], ax210: bool) -> Option<Received> {
    let (size, at) = if ax210 { (64, 40) } else { (48, 32) };
    let mut len = le16(b, 0)? as usize;
    let status = le32(b, 12)?;
    // Checksum right, and all of it received.
    if status & 3 != 3 { return None; }
    let f = b.get(size..size + len)?;
    let h = Hdr::parse(f)?; // no control frames
    let header = h.len;
    let pad = if b[3] & 0x20 != 0 { 2 } else { 0 };
    // What follows the frame: checksum, and the integrity code where the card decrypted.
    // We do that, so ours is still part of the frame.
    let tail = (b[2] as usize >> 4) * 2;
    let encrypted = h.has(FC_PROTECTED) && status & 1 << 11 == 0;
    len = len.checked_sub(if encrypted { tail.min(4) } else { tail })?;
    if len < header + pad { return None; }
    let mut frame = Vec::with_capacity(len - pad);
    frame.extend_from_slice(&f[..header]);
    frame.extend_from_slice(&f[header + pad..len]);
    // The card takes aggregates of packets ("A-MSDU") apart, if it can read them.
    if b[3] & 0x40 != 0 && h.qos.is_some() && !encrypted { frame[24] &= 0x7F; }
    // Each antenna's strength, as -dBm; 0: none.
    let signal = [b[at], b[at + 1]].into_iter().filter(|e| *e != 0).map(|e| -(e.min(127) as i8)).max().unwrap_or(-127);
    Some(Received { frame, channel: Channel(b[at + 2]), signal, heard: le32(b, at + 4)? })
}

/// Transmitted: the queue, the entry up to which (not including) it is free again, and
/// whether the frame was acknowledged.
pub fn transmitted(b: &[u8]) -> Option<(u16, u16, bool)> {
    let status = le32(b, 40)? & 0xFF;
    Some((le16(b, 36)?, le32(b, 40 + 4 * *b.first()? as usize)? as u16, matches!(status, 1 | 2)))
}

/// The same from an answer to an aggregate.
pub fn block_acked(b: &[u8]) -> Option<Vec<(u16, u16)>> {
    (0..le16(b, 28)? as usize).map(|i| Some((le16(b, 32 + 8 * i)?, le16(b, 34 + 8 * i)?))).collect()
}

/// The command that goes with a frame, up to and including its header, the length of
/// which must be a multiple of 4 for the card (else it is told of two bytes' padding).
pub fn transmit(frame: &[u8], header: usize, rate: Option<u32>, ax210: bool, sequence: u16) -> Vec<u8> {
    // Encrypted already. A given rate is for what must arrive: that goes first, too.
    let flags = 1 << 1 | if rate.is_some() { 1 | 1 << 2 } else { 0 };
    let assist = (header as u16 / 2) << 8 | if header % 4 != 0 { 1 << 13 } else { 0 };
    let m = Msg::new().u8(TX).u8(0).u16(sequence).u16(frame.len() as u16);
    let m = if ax210 { m.u16(flags).u32(assist as u32) } else { m.u16(assist).u32(flags as u32) };
    let m = m.u64(0).u32(rate.unwrap_or(0));
    let m = if ax210 { m.u64(0) } else { m };
    let len = m.0.len();
    m.bytes(&frame[..header]).to(len + header.next_multiple_of(4)).0
}
