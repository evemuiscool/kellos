//! 802.11 frames: the header, information elements, what a beacon says about a network,
//! the management frames a station sends, data frames to and from Ethernet, and CCMP.
//! Everything received is untrusted: parsers return None for anything malformed.
use super::crypto::{ccm_decrypt, ccm_encrypt, Aes, MIC};
use alloc::vec::Vec;

pub type Mac = [u8; 6];
pub const BROADCAST: Mac = [0xFF; 6];

// Frame control: type and subtype (version 0).
pub const ASSOC_REQ: u16 = 0x00;
pub const ASSOC_RESP: u16 = 0x10;
pub const PROBE_REQ: u16 = 0x40;
pub const PROBE_RESP: u16 = 0x50;
pub const BEACON: u16 = 0x80;
pub const DISASSOC: u16 = 0xA0;
pub const AUTH: u16 = 0xB0;
pub const DEAUTH: u16 = 0xC0;
pub const ACTION: u16 = 0xD0;
pub const DATA: u16 = 0x08;
pub const NULL: u16 = 0x48;
pub const QOS_DATA: u16 = 0x88;
// ... and flags.
pub const FC_TO_DS: u16 = 0x0100;
pub const FC_FROM_DS: u16 = 0x0200;
pub const FC_MORE_FRAG: u16 = 0x0400;
pub const FC_RETRY: u16 = 0x0800;
pub const FC_PM: u16 = 0x1000;
pub const FC_MORE_DATA: u16 = 0x2000;
pub const FC_PROTECTED: u16 = 0x4000;
pub const FC_ORDER: u16 = 0x8000;

pub fn le16(b: &[u8], at: usize) -> Option<u16> { Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().unwrap())) }
fn mac_at(b: &[u8], at: usize) -> Option<Mac> { Some(b.get(at..at + 6)?.try_into().unwrap()) }

/// A management or data frame's header.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hdr {
    pub fc: u16,
    pub a1: Mac,
    pub a2: Mac,
    pub a3: Mac,
    /// Sequence number << 4 | fragment number.
    pub seq: u16,
    /// QoS control, in QoS data frames.
    pub qos: Option<u16>,
    /// Bytes of header.
    pub len: usize,
}

impl Hdr {
    pub fn parse(f: &[u8]) -> Option<Hdr> {
        let fc = le16(f, 0)?;
        // Control frames, future versions, and four-address (bridge to bridge) data.
        if fc & 3 != 0 || fc & 4 != 0 || fc & (FC_TO_DS | FC_FROM_DS) == FC_TO_DS | FC_FROM_DS { return None; }
        let qos = if fc & 0x8C == QOS_DATA { Some(le16(f, 24)?) } else { None };
        let mut len = if qos.is_some() { 26 } else { 24 };
        // An HT control field follows in QoS data and management frames with +HTC set.
        if fc & FC_ORDER != 0 && (qos.is_some() || fc & 0x0C == 0) { len += 4; }
        if f.len() < len { return None; }
        Some(Hdr { fc, a1: mac_at(f, 4)?, a2: mac_at(f, 10)?, a3: mac_at(f, 16)?, seq: le16(f, 22)?, qos, len })
    }
    /// Type and subtype.
    pub fn kind(&self) -> u16 { self.fc & 0xFC }
    pub fn is_data(&self) -> bool { self.fc & 0x0C == 0x08 }
    pub fn has(&self, flag: u16) -> bool { self.fc & flag != 0 }
    pub fn tid(&self) -> u8 { self.qos.map_or(0, |q| q as u8 & 15) }
}

/// A frame starting with a three-address header. The caller (station.rs) fills in the
/// sequence number.
pub fn header(fc: u16, a1: &Mac, a2: &Mac, a3: &Mac) -> Vec<u8> {
    let mut f = Vec::with_capacity(128);
    f.extend_from_slice(&fc.to_le_bytes());
    // Duration: the time to the end of the ACK (at 1 Mb/s, long preamble: the longest).
    f.extend_from_slice(&if a1[0] & 1 != 0 { 0u16 } else { 314 }.to_le_bytes());
    for a in [a1, a2, a3] { f.extend_from_slice(a); }
    f.extend_from_slice(&[0, 0]);
    f
}

pub fn set_seq(f: &mut [u8], seq: u16) { f[22..24].copy_from_slice(&(seq << 4).to_le_bytes()); }

// ---------------- information elements ----------------

pub const IE_SSID: u8 = 0;
pub const IE_RATES: u8 = 1;
pub const IE_DS: u8 = 3;
pub const IE_TIM: u8 = 5;
pub const IE_HT_CAP: u8 = 45;
pub const IE_RSN: u8 = 48;
pub const IE_XRATES: u8 = 50;
pub const IE_HT_OP: u8 = 61;
pub const IE_VENDOR: u8 = 221;

/// (id, contents) of each element; stops at one that doesn't fit.
pub fn ies(mut b: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    core::iter::from_fn(move || {
        let (&id, &len) = (b.first()?, b.get(1)?);
        let body = b.get(2..2 + len as usize)?;
        b = &b[2 + len as usize..];
        Some((id, body))
    })
}

pub fn put_ie(f: &mut Vec<u8>, id: u8, body: &[u8]) {
    debug_assert!(body.len() < 256);
    f.push(id);
    f.push(body.len() as u8);
    f.extend_from_slice(body);
}

// ---------------- channels ----------------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct Channel(pub u8);

impl Channel {
    /// The channels scanned: all of 2.4 GHz, and 5 GHz's 20 MHz channels.
    pub const GHZ2: [u8; 13] = [1, 6, 11, 2, 3, 4, 5, 7, 8, 9, 10, 12, 13];
    pub const GHZ5: [u8; 25] = [36, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108, 112, 116, 120, 124, 128, 132, 136, 140, 144, 149, 153, 157, 161, 165];
    pub fn is_5ghz(self) -> bool { self.0 > 14 }
    pub fn mhz(self) -> u16 {
        match self.0 { 14 => 2484, n if n < 14 => 2407 + 5 * n as u16, n => 5000 + 5 * n as u16 }
    }
    /// May we transmit before having heard an access point there? The rules every
    /// country shares: 2.4 GHz channels 1 to 11 only (no country is configured).
    pub fn may_probe(self) -> bool { self.0 <= 11 }
}

// ---------------- networks ----------------

pub const CIPHER_TKIP: u8 = 2;
pub const CIPHER_CCMP: u8 = 4;
pub const AKM_PSK: u8 = 2;
pub const AKM_SAE: u8 = 8;
const RSN_OUI: [u8; 3] = [0x00, 0x0F, 0xAC];

/// An access point's security (RSN element): standard suite types, as bit masks.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rsn {
    pub group: u8,
    pub pairwise: u32,
    pub akms: u32,
    pub caps: u16,
}

impl Rsn {
    pub fn parse(b: &[u8]) -> Option<Rsn> {
        // Fields may be missing from the end: CCMP and 802.1X are the defaults.
        let mut r = Rsn { group: CIPHER_CCMP, pairwise: 1 << CIPHER_CCMP, akms: 1 << 1, caps: 0 };
        if le16(b, 0)? != 1 { return None; }
        let mut b = &b[2..];
        let suite = |s: &[u8]| (s[..3] == RSN_OUI && s[3] < 32).then_some(s[3]);
        if b.is_empty() { return Some(r); }
        r.group = suite(b.get(..4)?).unwrap_or(0);
        b = &b[4..];
        for pairwise in [true, false] {
            if b.is_empty() { return Some(r); }
            let n = le16(b, 0)? as usize;
            let list = b.get(2..2 + 4 * n)?;
            let set = list.chunks(4).filter_map(suite).fold(0, |m, s| m | 1 << s);
            if pairwise { r.pairwise = set; } else { r.akms = set; }
            b = &b[2 + 4 * n..];
        }
        if !b.is_empty() { r.caps = le16(b, 0)?; }
        Some(r)
    }
    /// Management frame protection required (802.11w).
    pub fn needs_mfp(&self) -> bool { self.caps & 0x40 != 0 }
}

/// Our own RSN element: CCMP for everything, a pre-shared key.
pub const OUR_RSN: [u8; 20] = [
    1, 0, 0x00, 0x0F, 0xAC, CIPHER_CCMP, 1, 0, 0x00, 0x0F, 0xAC, CIPHER_CCMP, 1, 0, 0x00, 0x0F, 0xAC, AKM_PSK, 0, 0,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Security {
    Open,
    /// WEP, WPA1 or TKIP only: broken, and not supported.
    Obsolete,
    Wpa2,
    /// WPA3 or required management frame protection.
    Wpa3Only,
    /// 802.1X (a user name, not only a password).
    Enterprise,
}

/// What a beacon or probe response says about an access point.
#[derive(Clone, Debug)]
pub struct Bss {
    pub bssid: Mac,
    /// Empty if hidden.
    pub ssid: Vec<u8>,
    pub channel: Channel,
    /// dBm.
    pub signal: i8,
    pub beacon_interval: u16,
    pub caps: u16,
    /// Rates in 500 kb/s, bit 7: basic (every member must support it).
    pub rates: Vec<u8>,
    pub rsn: Option<Rsn>,
    /// The RSN element's contents: checked against the handshake's.
    pub rsn_ie: Vec<u8>,
    pub wpa1: bool,
    pub wmm: bool,
    /// HT capabilities element (26 bytes).
    pub ht: Option<[u8; 26]>,
    /// When it was last heard (ms).
    pub seen: u64,
}

impl Bss {
    pub fn parse(h: &Hdr, f: &[u8], channel: Channel, signal: i8, now: u64) -> Option<Bss> {
        let b = f.get(h.len..)?;
        let mut s = Bss {
            bssid: h.a3, ssid: Vec::new(), channel, signal, beacon_interval: le16(b, 8)?.max(1), caps: le16(b, 10)?,
            rates: Vec::new(), rsn: None, rsn_ie: Vec::new(), wpa1: false, wmm: false, ht: None, seen: now,
        };
        for (id, v) in ies(&b[12..]) {
            match id {
                IE_SSID if v.len() <= 32 && v.iter().any(|&c| c != 0) => s.ssid = v.to_vec(),
                IE_RATES | IE_XRATES => if s.rates.len() + v.len() <= 64 { s.rates.extend_from_slice(v) },
                // 2.4 GHz channels overlap: what the access point says beats where we heard it.
                IE_DS if v.len() == 1 && (1..=14).contains(&v[0]) && !channel.is_5ghz() => s.channel = Channel(v[0]),
                IE_HT_OP if !v.is_empty() && v[0] != 0 && (v[0] > 14) == channel.is_5ghz() => s.channel = Channel(v[0]),
                IE_RSN => { s.rsn = Rsn::parse(v); s.rsn_ie = v.to_vec(); }
                IE_HT_CAP => s.ht = v.try_into().ok(),
                IE_VENDOR if v.starts_with(&[0x00, 0x50, 0xF2, 1]) => s.wpa1 = true,
                IE_VENDOR if v.starts_with(&[0x00, 0x50, 0xF2, 2]) => s.wmm = true,
                _ => {}
            }
        }
        Some(s)
    }

    pub fn security(&self) -> Security {
        let privacy = self.caps & 0x10 != 0;
        match &self.rsn {
            None if self.wpa1 || privacy || !self.rsn_ie.is_empty() => Security::Obsolete,
            None => Security::Open,
            Some(r) if r.pairwise & 1 << CIPHER_CCMP == 0 || r.group != CIPHER_CCMP => Security::Obsolete,
            Some(r) if r.akms & 1 << AKM_PSK != 0 && !r.needs_mfp() => Security::Wpa2,
            Some(r) if r.akms & (1 << AKM_PSK | 1 << 6 | 1 << AKM_SAE | 1 << 24) != 0 => Security::Wpa3Only,
            Some(_) => Security::Enterprise,
        }
    }
}

// ---------------- data frames ----------------

/// LLC/SNAP header in front of an Ethernet type.
const SNAP: [u8; 6] = [0xAA, 0xAA, 3, 0, 0, 0];

/// A data frame's body for an Ethernet frame (which must have a header).
pub fn eth_body(eth: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(eth.len() + 64);
    b.extend_from_slice(&SNAP);
    b.extend_from_slice(&eth[12..]);
    b
}

/// The Ethernet frame in an LLC/SNAP body.
pub fn eth_frame(dst: &Mac, src: &Mac, body: &[u8]) -> Option<Vec<u8>> {
    if body.len() < 8 || body[..5] != SNAP[..5] || !matches!(body[5], 0 | 0xF8) { return None; }
    let mut e = Vec::with_capacity(body.len() + 6);
    e.extend_from_slice(dst);
    e.extend_from_slice(src);
    e.extend_from_slice(&body[6..]);
    Some(e)
}

/// The Ethernet frames in an aggregate (A-MSDU).
pub fn amsdu(mut b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while b.len() >= 14 {
        let len = u16::from_be_bytes([b[12], b[13]]) as usize;
        let (dst, src): (Mac, Mac) = (b[..6].try_into().unwrap(), b[6..12].try_into().unwrap());
        // A destination that is a SNAP header is a single frame whose unprotected "this is
        // an aggregate" bit an attacker set (CVE-2020-24588).
        if dst == SNAP { return Vec::new(); }
        let Some(body) = b.get(14..14 + len) else { break };
        out.extend(eth_frame(&dst, &src, body));
        b = b.get((14 + len).next_multiple_of(4)..).unwrap_or(&[]);
    }
    out
}

// ---------------- CCMP ----------------

pub const CCMP_HDR: usize = 8;

/// Nonce and additional authenticated data for a frame with header `h`.
fn ccmp_params(h: &Hdr, pn: u64) -> ([u8; 13], [u8; 24], usize) {
    let mut nonce = [0; 13];
    nonce[0] = h.tid() | if h.is_data() { 0 } else { 0x10 };
    nonce[1..7].copy_from_slice(&h.a2);
    nonce[7..].copy_from_slice(&pn.to_be_bytes()[2..]);
    let mut aad = [0; 24];
    let mut fc = h.fc & !(FC_RETRY | FC_PM | FC_MORE_DATA) | FC_PROTECTED;
    if h.is_data() { fc &= !0x70; }
    if h.qos.is_some() { fc &= !FC_ORDER; }
    aad[..2].copy_from_slice(&fc.to_le_bytes());
    for (i, a) in [h.a1, h.a2, h.a3].iter().enumerate() { aad[2 + 6 * i..8 + 6 * i].copy_from_slice(a); }
    aad[20..22].copy_from_slice(&(h.seq & 15).to_le_bytes());
    aad[22] = h.tid();
    (nonce, aad, if h.qos.is_some() { 24 } else { 22 })
}

/// Encrypt frame `f` with packet number `pn` (never used before with this key).
pub fn ccmp_encrypt(f: &mut Vec<u8>, aes: &Aes, key_id: u8, pn: u64) {
    f[1] |= (FC_PROTECTED >> 8) as u8;
    let h = Hdr::parse(f).expect("our own frame");
    let p = pn.to_le_bytes();
    f.splice(h.len..h.len, [p[0], p[1], 0, 0x20 | key_id << 6, p[2], p[3], p[4], p[5]]);
    let (nonce, aad, n) = ccmp_params(&h, pn);
    let mic = ccm_encrypt(aes, &nonce, &aad[..n], &mut f[h.len + CCMP_HDR..]);
    f.extend_from_slice(&mic);
}

/// (key id, packet number) of a protected frame; None if it isn't CCMP.
pub fn ccmp_header(h: &Hdr, f: &[u8]) -> Option<(u8, u64)> {
    let c = f.get(h.len..h.len + CCMP_HDR)?;
    if c[3] & 0x20 == 0 || f.len() < h.len + CCMP_HDR + MIC { return None; }
    Some((c[3] >> 6, u64::from_le_bytes([c[0], c[1], c[4], c[5], c[6], c[7], 0, 0])))
}

/// Decrypt a frame `ccmp_header` accepted: its body, or None if it was forged or damaged.
pub fn ccmp_decrypt(h: &Hdr, f: &[u8], aes: &Aes, pn: u64) -> Option<Vec<u8>> {
    let (nonce, aad, n) = ccmp_params(h, pn);
    let mut body = f[h.len + CCMP_HDR..].to_vec();
    if !ccm_decrypt(aes, &nonce, &aad[..n], &mut body) { return None; }
    body.truncate(body.len() - MIC);
    Some(body)
}
