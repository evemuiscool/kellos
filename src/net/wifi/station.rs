//! A WiFi station: finds access points, joins one, keeps the connection, and turns
//! Ethernet frames into 802.11 ones and back. Everything chipset drivers share, as a
//! state machine with no idea of hardware, threads or clocks: the caller passes the time
//! (ms) and what was received, and carries out the `Act`s left in `acts`.
use super::crypto::{wpa_psk, Aes};
use super::frame::*;
use super::wpa::{Out, Supplicant};
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::format;

/// What the hardware can do, from its driver.
#[derive(Clone, Debug)]
pub struct Caps {
    pub mac: Mac,
    pub ghz5: bool,
    /// Our HT capabilities element; None: 802.11a/b/g only.
    pub ht: Option<[u8; 26]>,
}

/// The access point we are joining or have joined, for the driver.
#[derive(Clone, Debug)]
pub struct Link {
    pub bssid: Mac,
    pub channel: Channel,
    /// Association id; 0 until associated.
    pub aid: u16,
    pub beacon_interval: u16,
    /// Rates both sides support (500 kb/s units, bit 7: basic).
    pub rates: Vec<u8>,
    /// The access point's HT capabilities, if both sides use HT.
    pub ht: Option<[u8; 26]>,
    pub qos: bool,
    pub short_slot: bool,
    pub signal: i8,
}

pub struct TxFrame {
    /// A whole 802.11 frame without FCS, encrypted if it has to be.
    pub data: Vec<u8>,
    /// Send at a basic rate: management and handshake frames.
    pub robust: bool,
}

pub struct RxFrame {
    /// Without FCS.
    pub data: Vec<u8>,
    pub channel: Channel,
    /// dBm.
    pub signal: i8,
}

pub enum Act {
    Tune(Channel),
    Tx(TxFrame),
    /// Listen to this access point (again with its `aid` once associated), or to none.
    Link(Option<Link>),
    /// A received Ethernet frame.
    Eth(Vec<u8>),
    /// The interface has (or lost) its carrier.
    Carrier(bool),
    Log(String),
}

#[derive(Clone)]
pub struct Network { pub ssid: Vec<u8>, pub pmk: Option<[u8; 32]> }

impl Network {
    /// `password`: empty for an open network; 8 to 63 characters, or the key in 64 hex digits.
    pub fn new(ssid: &[u8], password: &[u8]) -> Result<Network, &'static str> {
        if ssid.is_empty() || ssid.len() > 32 { return Err("a network name has 1 to 32 bytes"); }
        let pmk = match password.len() {
            0 => None,
            8..=63 => Some(wpa_psk(password, ssid)),
            64 => {
                let mut k = [0; 32];
                for (k, h) in k.iter_mut().zip(password.chunks(2)) {
                    let d = |c: u8| (c as char).to_digit(16).ok_or("a 64-character key has hexadecimal digits only");
                    *k = (d(h[0])? << 4 | d(h[1])?) as u8;
                }
                Some(k)
            }
            _ => return Err("a WPA2 password has 8 to 63 characters"),
        };
        Ok(Network { ssid: ssid.to_vec(), pmk })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State { Idle, Searching, Authenticating, Associating, Handshake, Connected }

struct Key { aes: Aes, tx_pn: u64, rx_pn: [u64; 16] }
impl Key {
    fn new(k: &[u8; 16], rsc: u64) -> Key { Key { aes: Aes::new(k), tx_pn: 0, rx_pn: [rsc; 16] } }
}

struct Scan { list: Vec<Channel>, at: usize, until: u64, asked: bool }

/// Joining or joined.
struct Session {
    bss: Bss,
    link: Link,
    state: State,
    tries: u32,
    deadline: u64,
    sup: Option<Supplicant>,
    ptk: Option<Key>,
    gtk: [Option<Key>; 4],
    /// Last sequence control per TID (16: no QoS), to drop repeated frames.
    last_seq: [Option<u16>; 17],
    /// Last time we heard it, and last time we sent anything.
    heard: u64,
    sent: u64,
    probed: bool,
}

const ACTIVE_MS: u64 = 60;
const PASSIVE_MS: u64 = 120;
const REPLY_MS: u64 = 200;
const HANDSHAKE_MS: u64 = 5000;
const LOST_MS: u64 = 3000;
const KEEPALIVE_MS: u64 = 25_000;
const MAX_BSS: usize = 200;
/// Wrong-password signs in a row before we stop trying.
const MAX_REFUSED: u32 = 3;

/// What became of the data frames sent to us, for `wifi::TRACE`.
#[derive(Default, Debug)]
pub struct Counts {
    pub data: u32,
    /// Sent again by the access point: it didn't hear our acknowledgement, or we didn't
    /// hear the frame.
    pub retries: u32,
    pub duplicates: u32,
    /// Sequence numbers that never came.
    pub missing: u32,
    pub replayed: u32,
    pub undecryptable: u32,
    pub tx: u32,
}

pub struct Station {
    pub caps: Caps,
    pub acts: VecDeque<Act>,
    rng: fn(&mut [u8]),
    bss: Vec<Bss>,
    scan: Option<Scan>,
    wanted: Option<Network>,
    session: Option<Session>,
    tuned: Channel,
    /// Management and non-QoS sequence numbers, and QoS data ones.
    seq: [u16; 2],
    next_try: u64,
    backoff: u64,
    refused: u32,
    /// Why there is no connection.
    pub error: Option<String>,
    /// Finished scans.
    pub scans: u64,
    pub counts: Counts,
}

impl Station {
    pub fn new(caps: Caps, rng: fn(&mut [u8])) -> Station {
        Station {
            caps, rng, acts: VecDeque::new(), bss: Vec::new(), scan: None, wanted: None, session: None, tuned: Channel(0),
            seq: [0; 2], next_try: 0, backoff: 1000, refused: 0, error: None, scans: 0, counts: Counts::default(),
        }
    }

    // ---------------- what the user asks for and sees ----------------

    pub fn state(&self) -> State {
        match &self.session { Some(s) => s.state, None if self.wanted.is_some() => State::Searching, None => State::Idle }
    }
    pub fn networks(&self) -> &[Bss] { &self.bss }
    pub fn wanted(&self) -> Option<&Network> { self.wanted.as_ref() }
    /// The access point of the connection (or attempt).
    pub fn current(&self) -> Option<&Bss> { self.session.as_ref().map(|s| &s.bss) }
    pub fn scanning(&self) -> bool { self.scan.is_some() }

    pub fn connect(&mut self, now: u64, net: Network) {
        self.disconnect(now);
        self.wanted = Some(net);
        self.next_try = now;
        self.tick(now);
    }

    pub fn disconnect(&mut self, now: u64) {
        if let Some(s) = &self.session {
            // 3: we are leaving.
            if s.state != State::Authenticating { self.send_deauth(3); }
        }
        self.end_session();
        self.wanted = None;
        self.error = None;
        self.refused = 0;
        self.backoff = 1000;
        let _ = now;
    }

    /// Look for access points on every channel. Unasked scans skip nothing either: the
    /// radio's channel is all they cost.
    pub fn start_scan(&mut self, now: u64) {
        if self.scan.is_some() { return; }
        let mut list: Vec<Channel> = Channel::GHZ2.iter().map(|&c| Channel(c)).collect();
        if self.caps.ghz5 { list.extend(Channel::GHZ5.iter().map(|&c| Channel(c))); }
        // Connected: the access point keeps frames for us while we are away.
        if self.connected() { self.send_null(now, true); }
        self.scan = Some(Scan { list, at: 0, until: 0, asked: false });
        self.scan_channel(now);
    }

    // ---------------- time ----------------

    /// When `tick` next has something to do.
    pub fn deadline(&self) -> u64 {
        if let Some(s) = &self.scan { return s.until; }
        match &self.session {
            Some(s) if s.state == State::Connected => (s.heard + LOST_MS / 2).min(s.sent + KEEPALIVE_MS),
            Some(s) => s.deadline,
            None if self.wanted.is_some() => self.next_try,
            None => u64::MAX,
        }
    }

    pub fn tick(&mut self, now: u64) {
        if let Some(s) = &mut self.scan {
            if now < s.until { return; }
            s.at += 1;
            return if s.at < s.list.len() { self.scan_channel(now) } else { self.scan_done(now) };
        }
        let Some(s) = &mut self.session else {
            if self.wanted.is_some() && now >= self.next_try && !self.join_best(now) { self.start_scan(now); }
            return;
        };
        match s.state {
            State::Connected => {
                if now >= s.heard + LOST_MS { return self.lost(now, "the access point went silent", false); }
                if now >= s.heard + LOST_MS / 2 && !s.probed {
                    s.probed = true;
                    let (bssid, ssid) = (s.bss.bssid, s.bss.ssid.clone());
                    self.send_probe(&bssid, &ssid);
                }
                if self.session.as_ref().is_some_and(|s| now >= s.sent + KEEPALIVE_MS) { self.send_null(now, false); }
            }
            _ if now < s.deadline => {}
            State::Handshake => {
                let refused = s.sup.as_ref().is_some_and(|s| s.unproven());
                self.lost(now, "the access point did not finish the WPA2 handshake", refused);
            }
            _ if s.tries >= 4 => self.lost(now, "the access point does not answer", false),
            _ => self.send_join(now),
        }
    }

    // ---------------- scanning ----------------

    fn tune(&mut self, c: Channel) {
        if self.tuned != c { self.tuned = c; self.acts.push_back(Act::Tune(c)); }
    }

    fn scan_channel(&mut self, now: u64) {
        let Some(s) = &mut self.scan else { return };
        let c = s.list[s.at];
        s.until = now + if c.may_probe() { ACTIVE_MS } else { PASSIVE_MS };
        s.asked = c.may_probe();
        self.tune(c);
        if c.may_probe() {
            self.send_probe(&BROADCAST, &[]);
            // Hidden networks only answer to their name.
            if let Some(n) = self.wanted.as_ref().map(|n| n.ssid.clone()) { self.send_probe(&BROADCAST, &n); }
        }
    }

    fn scan_done(&mut self, now: u64) {
        self.scan = None;
        self.scans += 1;
        self.bss.retain(|b| now < b.seen + 60_000);
        if let Some(s) = &mut self.session {
            let c = s.bss.channel;
            s.heard = now;
            s.deadline = s.deadline.max(now + REPLY_MS);
            self.tune(c);
            if self.connected() { self.send_null(now, false); }
        } else if self.wanted.is_some() && !self.join_best(now) {
            if self.error.is_none() || self.refused == 0 { self.error.get_or_insert_with(|| String::from("network not found")); }
            self.retry_later(now);
        }
    }

    fn retry_later(&mut self, now: u64) {
        self.next_try = now + self.backoff;
        self.backoff = (self.backoff * 2).min(30_000);
    }

    fn beacon(&mut self, now: u64, h: &Hdr, f: &RxFrame) {
        let Some(mut b) = Bss::parse(h, &f.data, f.channel, f.signal, now) else { return };
        if let Some(s) = self.session.as_mut().filter(|s| s.bss.bssid == b.bssid) {
            s.heard = now;
            s.probed = false;
            s.bss.signal = b.signal;
        }
        // A hidden network on a channel we only listened to: somebody is there, so ask.
        if b.ssid.is_empty() && b.channel == self.tuned && self.session.is_none() {
            if let (Some(s), Some(n)) = (&mut self.scan, &self.wanted) {
                if !s.asked { s.asked = true; let n = n.ssid.clone(); self.send_probe(&BROADCAST, &n); }
            }
        }
        match self.bss.iter_mut().find(|o| o.bssid == b.bssid) {
            Some(o) => {
                // Its beacons keep hiding what a probe response told us.
                if b.ssid.is_empty() { b.ssid = core::mem::take(&mut o.ssid); }
                *o = b;
            }
            None => {
                if self.bss.len() >= MAX_BSS {
                    let oldest = (0..self.bss.len()).min_by_key(|&i| self.bss[i].seen).unwrap();
                    self.bss.swap_remove(oldest);
                }
                self.bss.push(b);
            }
        }
    }

    // ---------------- joining ----------------

    /// Join the strongest access point of the wanted network heard lately, if any.
    fn join_best(&mut self, now: u64) -> bool {
        let Some(n) = &self.wanted else { return false };
        let named = || self.bss.iter().filter(|b| b.ssid == n.ssid && now < b.seen + 10_000);
        let want = if n.pmk.is_some() { Security::Wpa2 } else { Security::Open };
        let Some(bss) = named().filter(|b| b.security() == want).max_by_key(|b| b.signal).cloned() else {
            if let Some(b) = named().next() {
                self.error = Some(String::from(match b.security() {
                    Security::Open => "this network is open: it has no password",
                    Security::Wpa2 => "this network needs a password",
                    Security::Obsolete => "this network uses WEP or WPA1, which are broken and not supported",
                    Security::Wpa3Only => "this network requires WPA3, which is not supported yet",
                    Security::Enterprise => "this network wants a user name (802.1X), which is not supported",
                }));
            }
            return false;
        };
        let ours: &[u8] = if bss.channel.is_5ghz() { &[12, 18, 24, 36, 48, 72, 96, 108] } else { &[2, 4, 11, 22, 12, 18, 24, 36, 48, 72, 96, 108] };
        let rates: Vec<u8> = bss.rates.iter().copied().filter(|r| ours.contains(&(r & 0x7F))).collect();
        if rates.is_empty() { return false; }
        let link = Link {
            bssid: bss.bssid, channel: bss.channel, aid: 0, beacon_interval: bss.beacon_interval, rates,
            ht: if self.caps.ht.is_some() && bss.wmm { bss.ht } else { None }, qos: bss.wmm, short_slot: bss.caps & 0x400 != 0, signal: bss.signal,
        };
        self.acts.push_back(Act::Log(format!("joining {} on channel {} ({} dBm)", name(&bss), bss.channel.0, bss.signal)));
        self.tune(bss.channel);
        self.acts.push_back(Act::Link(Some(link.clone())));
        self.session = Some(Session {
            bss, link, state: State::Authenticating, tries: 0, deadline: 0, sup: None, ptk: None, gtk: [const { None }; 4],
            last_seq: [None; 17], heard: now, sent: now, probed: false,
        });
        self.send_join(now);
        true
    }

    /// Send the authentication or association request (again).
    fn send_join(&mut self, now: u64) {
        let Some(s) = &mut self.session else { return };
        s.tries += 1;
        s.deadline = now + REPLY_MS;
        let (bssid, me) = (s.bss.bssid, self.caps.mac);
        let f = if s.state == State::Authenticating {
            let mut f = header(AUTH, &bssid, &me, &bssid);
            f.extend_from_slice(&[0, 0, 1, 0, 0, 0]); // open system, first frame
            f
        } else {
            let mut f = header(ASSOC_REQ, &bssid, &me, &bssid);
            // ESS, privacy, short preamble, short slot time.
            let caps = 1 | s.bss.caps & 0x10 | 0x20 | 0x400;
            f.extend_from_slice(&caps.to_le_bytes());
            f.extend_from_slice(&10u16.to_le_bytes());
            put_ie(&mut f, IE_SSID, &s.bss.ssid);
            let (a, b) = s.link.rates.split_at(s.link.rates.len().min(8));
            put_ie(&mut f, IE_RATES, a);
            if !b.is_empty() { put_ie(&mut f, IE_XRATES, b); }
            if s.bss.rsn.is_some() { put_ie(&mut f, IE_RSN, &OUR_RSN); }
            if let (Some(ht), Some(_)) = (&self.caps.ht, &s.link.ht) { put_ie(&mut f, IE_HT_CAP, ht); }
            if s.link.qos { put_ie(&mut f, IE_VENDOR, &[0x00, 0x50, 0xF2, 2, 0, 1, 0]); }
            f
        };
        self.send(f, true);
    }

    fn management(&mut self, now: u64, h: &Hdr, b: &[u8]) {
        let me = self.caps.mac;
        let Some(s) = self.session.as_mut().filter(|s| h.a2 == s.bss.bssid && h.a3 == s.bss.bssid) else { return };
        if h.a1 != me && h.a1 != BROADCAST { return; }
        s.heard = now;
        match (h.kind(), s.state) {
            (AUTH, State::Authenticating) => {
                let (Some(0), Some(2), Some(status)) = (le16(b, 0), le16(b, 2), le16(b, 4)) else { return };
                if status != 0 { return self.lost(now, &format!("the access point refused authentication (status {status})"), false); }
                s.state = State::Associating;
                s.tries = 0;
                self.send_join(now);
            }
            (ASSOC_RESP, State::Associating) => {
                let (Some(status), Some(aid)) = (le16(b, 2), le16(b, 4)) else { return };
                if status != 0 { return self.lost(now, &format!("the access point refused us (status {status})"), false); }
                s.link.aid = aid & 0x3FFF;
                self.acts.push_back(Act::Link(Some(s.link.clone())));
                match self.wanted.as_ref().and_then(|n| n.pmk) {
                    Some(pmk) => {
                        let mut nonce = [0; 32];
                        (self.rng)(&mut nonce);
                        s.sup = Some(Supplicant::new(pmk, s.bss.bssid, me, s.bss.rsn_ie.clone(), nonce));
                        s.state = State::Handshake;
                        s.deadline = now + HANDSHAKE_MS;
                    }
                    None => self.established(now),
                }
            }
            (DEAUTH | DISASSOC, state) => {
                let reason = le16(b, 0).unwrap_or(0);
                // 2: not valid any more, 14: MIC failure, 15: handshake timeout, 23: 802.1X failed.
                let refused = state == State::Handshake && s.sup.as_ref().is_some_and(|s| s.unproven()) && matches!(reason, 1 | 2 | 14 | 15 | 23);
                self.lost(now, &format!("the access point disconnected us (reason {reason})"), refused);
            }
            // Block acknowledgement (aggregated frames) offered: declined, we don't reorder yet.
            (ACTION, State::Handshake | State::Connected) if b.len() >= 9 && b[0] == 3 && b[1] == 0 => {
                let mut f = header(ACTION, &h.a2, &me, &h.a2);
                f.extend_from_slice(&[3, 1, b[2], 37, 0, b[3], b[4], b[5], b[6]]);
                self.send(f, true);
            }
            _ => {}
        }
    }

    fn established(&mut self, now: u64) {
        let Some(s) = &mut self.session else { return };
        if s.state == State::Connected { return; }
        s.state = State::Connected;
        s.heard = now;
        self.error = None;
        self.refused = 0;
        self.backoff = 1000;
        self.acts.push_back(Act::Log(format!("connected to {}", name(&s.bss))));
        self.acts.push_back(Act::Carrier(true));
    }

    fn connected(&self) -> bool { self.session.as_ref().is_some_and(|s| s.state == State::Connected) }

    /// The connection (or the attempt) failed. `refused`: as a wrong password does.
    fn lost(&mut self, now: u64, why: &str, refused: bool) {
        self.acts.push_back(Act::Log(String::from(why)));
        self.send_deauth(3);
        let bssid = self.session.as_ref().map(|s| s.bss.bssid);
        self.end_session();
        // Not this one again before it is heard again.
        self.bss.retain(|b| Some(b.bssid) != bssid);
        self.error = Some(String::from(if refused { "wrong password?" } else { why }));
        self.refused = if refused { self.refused + 1 } else { 0 };
        if self.refused >= MAX_REFUSED {
            self.wanted = None;
            self.acts.push_back(Act::Log(String::from("giving up: the password is probably wrong")));
        }
        self.retry_later(now);
    }

    fn end_session(&mut self) {
        let Some(s) = self.session.take() else { return };
        if s.state == State::Connected { self.acts.push_back(Act::Carrier(false)); }
        self.acts.push_back(Act::Link(None));
    }

    // ---------------- receiving ----------------

    pub fn rx(&mut self, now: u64, f: &RxFrame) {
        let Some(h) = Hdr::parse(&f.data) else { return };
        if h.a2[0] & 1 != 0 || h.a2 == self.caps.mac { return; }
        if h.is_data() { return self.data(now, &h, f); }
        match h.kind() {
            BEACON | PROBE_RESP => self.beacon(now, &h, f),
            // Encrypted management frames need protection we didn't negotiate.
            _ if h.has(FC_PROTECTED | FC_MORE_FRAG) || h.seq & 15 != 0 => {}
            _ => self.management(now, &h, &f.data[h.len..]),
        }
    }

    fn data(&mut self, now: u64, h: &Hdr, f: &RxFrame) {
        let me = self.caps.mac;
        let Some(s) = self.session.as_mut().filter(|s| h.a2 == s.bss.bssid) else { return };
        if !matches!(s.state, State::Handshake | State::Connected) || !h.has(FC_FROM_DS) { return; }
        let multicast = h.a1[0] & 1 != 0;
        // Our own broadcasts come back from the access point.
        if !multicast && h.a1 != me || h.a3 == me { return; }
        s.heard = now;
        if h.fc & 0x40 != 0 { return; } // no data in it
        if !multicast {
            let last = &mut s.last_seq[if h.qos.is_some() { h.tid() as usize } else { 16 }];
            self.counts.data += 1;
            self.counts.retries += h.has(FC_RETRY) as u32;
            if h.has(FC_RETRY) && *last == Some(h.seq) { self.counts.duplicates += 1; return; }
            if let Some(l) = *last {
                let gap = (h.seq >> 4).wrapping_sub(l >> 4) & 0xFFF;
                if (2..2048).contains(&gap) { self.counts.missing += gap as u32 - 1; }
            }
            *last = Some(h.seq);
        }
        // Fragments: nobody sends them, except to attack (CVE-2020-24586, -24587, -26146).
        if h.has(FC_MORE_FRAG) || h.seq & 15 != 0 { return; }
        let encrypted = h.has(FC_PROTECTED);
        let body = if encrypted {
            let Some((id, pn)) = ccmp_header(h, &f.data) else { return };
            let key = if multicast { &mut s.gtk[id as usize] } else if id == 0 { &mut s.ptk } else { return };
            let Some(key) = key else { return };
            let seen = &mut key.rx_pn[h.tid() as usize];
            if pn <= *seen { self.counts.replayed += 1; return; }
            let Some(b) = ccmp_decrypt(h, &f.data, &key.aes, pn) else { self.counts.undecryptable += 1; return };
            *seen = pn;
            b
        } else {
            f.data[h.len..].to_vec()
        };
        if h.qos.is_some_and(|q| q & 0x80 != 0) {
            // Only an encrypted aggregate or one on an open network is worth looking at.
            if s.state != State::Connected || s.bss.rsn.is_some() && !encrypted { return; }
            for e in amsdu(&body) {
                if (e[..6] == me || e[0] & 1 != 0) && e[6..12] != me && e[12..14] != [0x88, 0x8E] { self.acts.push_back(Act::Eth(e)); }
            }
            return;
        }
        let Some(eth) = eth_frame(&h.a1, &h.a3, &body) else { return };
        if eth[12..14] == [0x88, 0x8E] {
            if !multicast { self.eapol(now, &eth[14..], encrypted); }
        } else if s.state == State::Connected && (encrypted || s.bss.rsn.is_none()) {
            self.acts.push_back(Act::Eth(eth));
        }
    }

    fn eapol(&mut self, now: u64, f: &[u8], encrypted: bool) {
        let mut fresh = [0; 32];
        (self.rng)(&mut fresh);
        let Some(outs) = self.session.as_mut().and_then(|s| s.sup.as_mut()).map(|p| p.rx(f, &fresh)) else { return };
        for o in outs {
            let Some(s) = &mut self.session else { return };
            match o {
                // As the question came: an access point that missed message 4 repeats
                // message 3 in the clear and can't decrypt the answer yet.
                Out::Send(e) => {
                    let mut eth = s.bss.bssid.to_vec();
                    eth.extend_from_slice(&self.caps.mac);
                    eth.extend_from_slice(&[0x88, 0x8E]);
                    eth.extend_from_slice(&e);
                    self.send_data(now, &eth, encrypted, true);
                }
                Out::InstallPtk(k) => s.ptk = Some(Key::new(&k, 0)),
                Out::InstallGtk { id, key, rsc } => s.gtk[id as usize] = Some(Key::new(&key, rsc)),
                Out::Done => self.established(now),
                Out::Fail(why) => return self.lost(now, why, false),
            }
        }
    }

    // ---------------- sending ----------------

    /// Can Ethernet frames go out now? (Not while scanning another channel.)
    pub fn ready(&self) -> bool { self.connected() && self.scan.is_none() }

    /// Send an Ethernet frame; dropped without a connection.
    pub fn tx_eth(&mut self, now: u64, eth: &[u8]) {
        if eth.len() >= 14 && self.ready() { self.send_data(now, eth, true, false); }
    }

    /// `encrypt`: with the session's key, if it has one.
    fn send_data(&mut self, now: u64, eth: &[u8], encrypt: bool, robust: bool) {
        let Some(s) = &mut self.session else { return };
        self.counts.tx += 1;
        s.sent = now;
        let dst: Mac = eth[..6].try_into().unwrap();
        let kind = if s.link.qos { QOS_DATA } else { DATA };
        let mut f = header(kind | FC_TO_DS, &s.bss.bssid, &self.caps.mac, &dst);
        if s.link.qos { f.extend_from_slice(&[0, 0]); } // best effort
        f.extend_from_slice(&eth_body(eth));
        let seq = &mut self.seq[s.link.qos as usize];
        set_seq(&mut f, *seq);
        *seq = (*seq + 1) & 0xFFF;
        match &mut s.ptk {
            Some(k) if encrypt => { k.tx_pn += 1; ccmp_encrypt(&mut f, &k.aes, 0, k.tx_pn); }
            None if encrypt && s.bss.rsn.is_some() => return, // never in the clear
            _ => {}
        }
        self.acts.push_back(Act::Tx(TxFrame { data: f, robust }));
    }

    /// A management or null frame.
    fn send(&mut self, mut f: Vec<u8>, robust: bool) {
        set_seq(&mut f, self.seq[0]);
        self.seq[0] = (self.seq[0] + 1) & 0xFFF;
        self.acts.push_back(Act::Tx(TxFrame { data: f, robust }));
    }

    fn send_probe(&mut self, to: &Mac, ssid: &[u8]) {
        let mut f = header(PROBE_REQ, to, &self.caps.mac, to);
        put_ie(&mut f, IE_SSID, ssid);
        if self.tuned.is_5ghz() { put_ie(&mut f, IE_RATES, &[12, 18, 24, 36, 48, 72, 96, 108]); }
        else {
            put_ie(&mut f, IE_RATES, &[2, 4, 11, 22, 12, 18, 24, 36]);
            put_ie(&mut f, IE_XRATES, &[48, 72, 96, 108]);
        }
        if let Some(ht) = &self.caps.ht { put_ie(&mut f, IE_HT_CAP, ht); }
        self.send(f, true);
    }

    /// Say that we are asleep (the access point keeps our frames) or awake.
    fn send_null(&mut self, now: u64, asleep: bool) {
        let Some(s) = &mut self.session else { return };
        s.sent = now;
        let f = header(NULL | FC_TO_DS | if asleep { FC_PM } else { 0 }, &s.bss.bssid, &self.caps.mac, &s.bss.bssid);
        self.send(f, true);
    }

    fn send_deauth(&mut self, reason: u16) {
        let Some(s) = &self.session else { return };
        let mut f = header(DEAUTH, &s.bss.bssid, &self.caps.mac, &s.bss.bssid);
        f.extend_from_slice(&reason.to_le_bytes());
        self.send(f, true);
    }
}

/// An access point for the log: its name (made printable) and address.
pub fn name(b: &Bss) -> String {
    let m = b.bssid;
    let ssid = if b.ssid.is_empty() { String::from("(hidden)") } else { printable(&b.ssid) };
    format!("{ssid} [{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}]", m[0], m[1], m[2], m[3], m[4], m[5])
}

/// Network names are any bytes a stranger likes: nothing for a terminal to interpret.
pub fn printable(s: &[u8]) -> String {
    String::from_utf8_lossy(s).chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}
