//! Ad-hoc networks (IBSS): no access point; every member beacons and sends data
//! straight to the others. Open networks only (no RSN in IBSS). Like station.rs, a state
//! machine with no idea of hardware or clocks: it leaves `Act`s in `acts`.
//!
//! What it does: beacons every beacon interval, answers probe requests and open
//! authentication (some stations authenticate before talking in an IBSS), and turns data
//! frames carrying our BSSID into Ethernet frames and back. Networks aren't merged: a
//! member hearing the same name under another BSSID keeps its own.
use super::frame::*;
use super::station::{Act, Caps, Link, RxFrame, TxFrame};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::vec::Vec;

/// What NL80211_CMD_JOIN_IBSS asks for.
#[derive(Clone, Debug)]
pub struct Params {
    pub ssid: Vec<u8>,
    /// None: a new random one.
    pub bssid: Option<Mac>,
    pub channel: Channel,
    /// Time units (1.024 ms).
    pub beacon_interval: u16,
}

/// The capability bit that says "IBSS".
const CAP_IBSS: u16 = 0x0002;
const IE_IBSS_PARAMS: u8 = 6;
/// Members not heard from for this long are forgotten.
const PEER_MS: u64 = 10_000;
const MAX_PEERS: usize = 64;

pub struct Ibss {
    mac: Mac,
    pub ssid: Vec<u8>,
    pub bssid: Mac,
    pub channel: Channel,
    interval: u16,
    next_beacon: u64,
    started: u64,
    seq: u16,
    /// Members heard from, and when.
    peers: Vec<(Mac, u64)>,
    pub acts: VecDeque<Act>,
}

impl Ibss {
    pub fn join(caps: &Caps, now: u64, p: Params, rng: fn(&mut [u8])) -> Ibss {
        let bssid = p.bssid.unwrap_or_else(|| {
            let mut b = [0u8; 6];
            rng(&mut b);
            b[0] = (b[0] & 0xFE) | 0x02; // unicast, locally administered
            b
        });
        let interval = p.beacon_interval.clamp(10, 10_000);
        let mut s = Ibss {
            mac: caps.mac, ssid: p.ssid, bssid, channel: p.channel, interval, next_beacon: now, started: now, seq: 0,
            peers: Vec::new(), acts: VecDeque::new(),
        };
        s.acts.push_back(Act::Tune(s.channel));
        s.acts.push_back(Act::Link(Some(Link {
            bssid, channel: s.channel, aid: 0, beacon_interval: interval, rates: s.rates(), ht: None, qos: false, short_slot: false, signal: 0,
        })));
        s.acts.push_back(Act::Carrier(true));
        s.acts.push_back(Act::Log(format!("joined ad-hoc network \"{}\" on channel {}", super::station::printable(&s.ssid), s.channel.0)));
        s
    }

    pub fn leave(&mut self) {
        self.acts.push_back(Act::Carrier(false));
        self.acts.push_back(Act::Link(None));
    }

    pub fn peers(&self) -> usize { self.peers.len() }
    pub fn deadline(&self) -> u64 { self.next_beacon }

    pub fn tick(&mut self, now: u64) {
        if now >= self.next_beacon {
            let f = self.beacon(now, BEACON, &BROADCAST);
            self.send(f);
            self.next_beacon = now + self.interval as u64 * 1024 / 1000;
        }
        self.peers.retain(|p| now.saturating_sub(p.1) < PEER_MS);
    }

    fn rates(&self) -> Vec<u8> {
        if self.channel.is_5ghz() { [0x8C, 18, 0x98, 36, 0xB0, 72, 96, 108].to_vec() } else { [0x82, 0x84, 0x8B, 0x96, 12, 18, 24, 36, 48, 72, 96, 108].to_vec() }
    }

    fn beacon(&self, now: u64, kind: u16, to: &Mac) -> Vec<u8> {
        let mut f = header(kind, to, &self.mac, &self.bssid);
        let tsf = now.saturating_sub(self.started) * 1000;
        f.extend_from_slice(&tsf.to_le_bytes());
        f.extend_from_slice(&self.interval.to_le_bytes());
        f.extend_from_slice(&CAP_IBSS.to_le_bytes());
        put_ie(&mut f, IE_SSID, &self.ssid);
        let rates = self.rates();
        put_ie(&mut f, IE_RATES, &rates[..rates.len().min(8)]);
        if !self.channel.is_5ghz() { put_ie(&mut f, IE_DS, &[self.channel.0]); }
        put_ie(&mut f, IE_IBSS_PARAMS, &[0, 0]); // no ATIM window
        if rates.len() > 8 { put_ie(&mut f, IE_XRATES, &rates[8..]); }
        f
    }

    fn send(&mut self, mut f: Vec<u8>) {
        set_seq(&mut f, self.seq);
        self.seq = (self.seq + 1) & 0xFFF;
        self.acts.push_back(Act::Tx(TxFrame { data: f, robust: true }));
    }

    fn heard(&mut self, now: u64, who: Mac) {
        let n = self.peers.len();
        match self.peers.iter_mut().find(|p| p.0 == who) {
            Some(p) => p.1 = now,
            None if n < MAX_PEERS => {
                self.peers.push((who, now));
                self.acts.push_back(Act::Log(format!("ad-hoc: new member {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", who[0], who[1], who[2], who[3], who[4], who[5])));
            }
            None => {}
        }
    }

    pub fn rx(&mut self, now: u64, f: &RxFrame) {
        let Some(h) = Hdr::parse(&f.data) else { return };
        if h.a2[0] & 1 != 0 || h.a2 == self.mac { return; }
        let to_us = h.a1 == self.mac || h.a1[0] & 1 != 0;
        if h.is_data() {
            // IBSS data: neither to nor from a distribution system, our BSSID as address 3.
            if h.has(FC_TO_DS | FC_FROM_DS) || h.a3 != self.bssid || !to_us { return; }
            self.heard(now, h.a2);
            if h.fc & 0x40 != 0 || h.has(FC_PROTECTED | FC_MORE_FRAG) || h.seq & 15 != 0 { return; }
            let body = &f.data[h.len..];
            if h.qos.is_some_and(|q| q & 0x80 != 0) {
                for e in amsdu(body) { if e[6..12] != self.mac { self.acts.push_back(Act::Eth(e)); } }
            } else if let Some(e) = eth_frame(&h.a1, &h.a2, body) {
                self.acts.push_back(Act::Eth(e));
            }
            return;
        }
        let body = &f.data[h.len..];
        match h.kind() {
            BEACON | PROBE_RESP => {
                let Some(b) = Bss::parse(&h, &f.data, f.channel, f.signal, now) else { return };
                if b.caps & CAP_IBSS != 0 && b.bssid == self.bssid && b.ssid == self.ssid { self.heard(now, h.a2); }
            }
            PROBE_REQ if to_us && (h.a3 == BROADCAST || h.a3 == self.bssid) => {
                let wanted = ies(body).find(|(id, _)| *id == IE_SSID).map(|(_, v)| v);
                if wanted.is_some_and(|s| s.is_empty() || s == self.ssid.as_slice()) {
                    let r = self.beacon(now, PROBE_RESP, &h.a2);
                    self.send(r);
                }
            }
            // Open system authentication, transaction 1: say yes.
            AUTH if h.a1 == self.mac && h.a3 == self.bssid && le16(body, 0) == Some(0) && le16(body, 2) == Some(1) => {
                self.heard(now, h.a2);
                let mut r = header(AUTH, &h.a2, &self.mac, &self.bssid);
                r.extend_from_slice(&[0, 0, 2, 0, 0, 0]);
                self.send(r);
            }
            DEAUTH | DISASSOC if h.a1 == self.mac && h.a3 == self.bssid => self.peers.retain(|p| p.0 != h.a2),
            _ => {}
        }
    }

    /// Send an Ethernet frame to the network.
    pub fn tx_eth(&mut self, eth: &[u8]) {
        if eth.len() < 14 { return; }
        let dst: Mac = eth[..6].try_into().unwrap();
        let mut f = header(DATA, &dst, &self.mac, &self.bssid);
        f.extend_from_slice(&eth_body(eth));
        set_seq(&mut f, self.seq);
        self.seq = (self.seq + 1) & 0xFFF;
        self.acts.push_back(Act::Tx(TxFrame { data: f, robust: false }));
    }
}
