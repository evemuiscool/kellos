//! A simulated WPA2 (or open) access point for tests: the other side of station.rs, as a
//! state machine too. One station at a time. It also plays tricks real networks (and
//! attackers) play: see `Tricks`.
use super::crypto::{key_wrap, wpa_psk, Aes};
use super::frame::*;
use super::wpa::*;
use alloc::vec::Vec;

#[derive(Default, Clone)]
pub struct Tricks {
    /// Lose the first n message 4s.
    pub lose_msg4: u32,
    /// Put a different RSN element in message 3 than in beacons.
    pub lie_in_msg3: bool,
    pub hidden: bool,
    /// No answers and no beacons.
    pub silent: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Peer { Nobody, Authenticated, Associated, Msg1Sent, Msg3Sent, Open }

pub struct Ap {
    pub bssid: Mac,
    pub ssid: Vec<u8>,
    pub channel: Channel,
    pub tricks: Tricks,
    pub peer: Peer,
    pub sta: Mac,
    /// Frames to transmit.
    pub air: Vec<Vec<u8>>,
    /// Ethernet frames received from the station.
    pub lan: Vec<Vec<u8>>,
    pmk: Option<[u8; 32]>,
    gtk: [u8; 16],
    gtk_id: u8,
    anonce: [u8; 32],
    ptk: Option<Ptk>,
    replay: u64,
    pn: u64,
    gtk_pn: u64,
    /// The station's last packet number: a repeated one means a reused nonce.
    pub sta_pn: u64,
    pub nonce_reuse: bool,
    pub handshakes: u32,
    pub rekeys: u32,
    seq: u16,
    next_beacon: u64,
    resend: u64,
    resends: u32,
}

impl Ap {
    pub fn new(ssid: &[u8], password: &[u8], channel: Channel) -> Ap {
        Ap {
            bssid: [2, 0, 0, 0, 0xA9, channel.0], ssid: ssid.to_vec(), channel, tricks: Tricks::default(), peer: Peer::Nobody,
            sta: [0; 6], air: Vec::new(), lan: Vec::new(), pmk: (!password.is_empty()).then(|| wpa_psk(password, ssid)),
            gtk: [0x47; 16], gtk_id: 1, anonce: [0x11; 32], ptk: None, replay: 0, pn: 0, gtk_pn: 5, sta_pn: 0, nonce_reuse: false,
            handshakes: 0, rekeys: 0, seq: 0, next_beacon: 0, resend: u64::MAX, resends: 0,
        }
    }

    fn send(&mut self, mut f: Vec<u8>) {
        set_seq(&mut f, self.seq);
        self.seq = (self.seq + 1) & 0xFFF;
        self.air.push(f);
    }

    fn rsn(&self) -> &'static [u8] { if self.pmk.is_some() { &OUR_RSN } else { &[] } }

    fn beacon(&mut self, kind: u16, to: &Mac) {
        let mut f = header(kind, to, &self.bssid, &self.bssid);
        f.extend_from_slice(&[0; 8]);
        f.extend_from_slice(&100u16.to_le_bytes());
        f.extend_from_slice(&(1u16 | if self.pmk.is_some() { 0x10 } else { 0 }).to_le_bytes());
        put_ie(&mut f, IE_SSID, if self.tricks.hidden && kind == BEACON { &[] } else { &self.ssid });
        put_ie(&mut f, IE_RATES, &[0x8C, 18, 0x98, 36, 0xB0, 72, 96, 108]);
        if !self.channel.is_5ghz() { put_ie(&mut f, IE_DS, &[self.channel.0]); }
        if kind == BEACON { put_ie(&mut f, IE_TIM, &[0, 1, 0, 0]); }
        if self.pmk.is_some() { put_ie(&mut f, IE_RSN, &OUR_RSN); }
        put_ie(&mut f, IE_VENDOR, &[0x00, 0x50, 0xF2, 2, 1, 1, 0]);
        self.send(f);
    }

    pub fn tick(&mut self, now: u64) {
        if self.tricks.silent { return; }
        if now >= self.next_beacon { self.next_beacon = now + 102; self.beacon(BEACON, &BROADCAST); }
        if now >= self.resend {
            self.resends += 1;
            if self.resends > 3 { self.deauth(15); } else { self.handshake(now); }
        }
    }

    pub fn deauth(&mut self, reason: u16) {
        let mut f = header(DEAUTH, &self.sta, &self.bssid, &self.bssid);
        f.extend_from_slice(&reason.to_le_bytes());
        self.send(f);
        self.peer = Peer::Nobody;
        self.resend = u64::MAX;
        self.ptk = None;
    }

    /// Message 1 or 3, whichever is due.
    fn handshake(&mut self, now: u64) {
        self.resend = now + 300;
        self.replay += 1;
        let f = match (&self.peer, &self.ptk) {
            (Peer::Msg3Sent, Some(p)) => {
                let mut rsn = self.rsn().to_vec();
                if self.tricks.lie_in_msg3 { rsn[13] = 1; }
                let data = key_wrap(&p.kek, &gtk_data(&rsn, self.gtk_id, &self.gtk));
                key_frame(PAIRWISE | ACK | MIC | INSTALL | SECURE | ENCRYPTED, self.replay, &self.anonce, self.gtk_pn, &data, Some(&p.kck))
            }
            _ => key_frame(PAIRWISE | ACK, self.replay, &self.anonce, 0, &[], None),
        };
        self.eapol(f, false);
    }

    /// Give the station a new group key.
    pub fn rekey(&mut self) {
        self.gtk = self.gtk.map(|b| b.wrapping_add(1));
        self.gtk_id ^= 3;
        self.gtk_pn = 0;
        self.replay += 1;
        let Some(p) = &self.ptk else { return };
        let data = key_wrap(&p.kek, &gtk_data(&[], self.gtk_id, &self.gtk));
        let f = key_frame(ACK | MIC | SECURE | ENCRYPTED, self.replay, &[0; 32], 0, &data, Some(&p.kck));
        self.eapol(f, true);
    }

    fn eapol(&mut self, f: Vec<u8>, encrypt: bool) {
        let mut eth = self.sta.to_vec();
        eth.extend_from_slice(&self.bssid);
        eth.extend_from_slice(&[0x88, 0x8E]);
        eth.extend_from_slice(&f);
        self.send_frame(&eth, encrypt);
    }

    /// An Ethernet frame for the station (or everyone).
    pub fn send_eth(&mut self, eth: &[u8]) { self.send_frame(eth, true); }

    fn send_frame(&mut self, eth: &[u8], encrypt: bool) {
        let (dst, src): (Mac, Mac) = (eth[..6].try_into().unwrap(), eth[6..12].try_into().unwrap());
        let multicast = dst[0] & 1 != 0;
        let mut f = header(if multicast { DATA } else { QOS_DATA } | FC_FROM_DS, &dst, &self.bssid, &src);
        if !multicast { f.extend_from_slice(&[0, 0]); }
        f.extend_from_slice(&eth_body(eth));
        set_seq(&mut f, self.seq);
        self.seq = (self.seq + 1) & 0xFFF;
        if encrypt && self.pmk.is_some() {
            if multicast {
                self.gtk_pn += 1;
                ccmp_encrypt(&mut f, &Aes::new(&self.gtk), self.gtk_id, self.gtk_pn);
            } else {
                let Some(p) = &self.ptk else { return };
                self.pn += 1;
                ccmp_encrypt(&mut f, &Aes::new(&p.tk), 0, self.pn);
            }
        }
        self.air.push(f);
    }

    /// A frame heard on our channel.
    pub fn rx(&mut self, now: u64, f: &[u8]) {
        let Some(h) = Hdr::parse(f) else { return };
        if self.tricks.silent { return; }
        let b = &f[h.len..];
        if h.kind() == PROBE_REQ {
            let Some((_, ssid)) = ies(b).find(|i| i.0 == IE_SSID) else { return };
            if ssid == self.ssid || ssid.is_empty() && !self.tricks.hidden { self.beacon(PROBE_RESP, &h.a2); }
            return;
        }
        if h.a1 != self.bssid { return; }
        match h.kind() {
            AUTH => {
                self.sta = h.a2;
                self.peer = Peer::Authenticated;
                self.ptk = None;
                let mut r = header(AUTH, &h.a2, &self.bssid, &self.bssid);
                r.extend_from_slice(&[0, 0, 2, 0, 0, 0]);
                self.send(r);
            }
            ASSOC_REQ if self.peer != Peer::Nobody && h.a2 == self.sta => {
                let rsn = ies(&b[4..]).find(|i| i.0 == IE_RSN).map(|i| i.1);
                let ok = rsn == self.pmk.map(|_| &OUR_RSN[..]);
                let mut r = header(ASSOC_RESP, &h.a2, &self.bssid, &self.bssid);
                r.extend_from_slice(&[1, 0, if ok { 0 } else { 40 }, 0, 1, 0xC0]);
                put_ie(&mut r, IE_RATES, &[0x8C, 18, 0x98, 36, 0xB0, 72, 96, 108]);
                self.send(r);
                if !ok { return; }
                self.sta_pn = 0;
                self.peer = Peer::Open;
                if self.pmk.is_some() {
                    self.peer = Peer::Msg1Sent;
                    self.resends = 0;
                    self.anonce = self.anonce.map(|b| b.wrapping_mul(5).wrapping_add(1));
                    self.handshake(now);
                }
            }
            DEAUTH | DISASSOC => { self.peer = Peer::Nobody; self.resend = u64::MAX; }
            DATA | QOS_DATA if h.a2 == self.sta && h.has(FC_TO_DS) => self.data(now, &h, f),
            _ => {}
        }
    }

    fn data(&mut self, now: u64, h: &Hdr, f: &[u8]) {
        let body = if h.has(FC_PROTECTED) {
            let (Some((_, pn)), Some(p)) = (ccmp_header(h, f), &self.ptk) else { return };
            if pn <= self.sta_pn { self.nonce_reuse = true; return; }
            let Some(b) = ccmp_decrypt(h, f, &Aes::new(&p.tk), pn) else { return };
            self.sta_pn = pn;
            b
        } else {
            f[h.len..].to_vec()
        };
        let Some(eth) = eth_frame(&h.a3, &h.a2, &body) else { return };
        if eth[12..14] != [0x88, 0x8E] {
            // Unencrypted data on a protected network doesn't count.
            if self.peer == Peer::Open && h.has(FC_PROTECTED) == self.pmk.is_some() { self.lan.push(eth); }
            return;
        }
        let Some(k) = KeyFrame::parse(&eth[14..]) else { return };
        let Some(pmk) = self.pmk else { return };
        if k.replay != self.replay { return; }
        match self.peer {
            Peer::Msg1Sent => {
                let ptk = Ptk::derive(&pmk, &self.bssid, &h.a2, &self.anonce, &k.nonce);
                // The wrong password: no answer, and message 1 again.
                if !k.mic_ok(&ptk.kck) { return; }
                self.ptk = Some(ptk);
                self.pn = 0;
                self.peer = Peer::Msg3Sent;
                self.resends = 0;
                self.handshake(now);
            }
            Peer::Msg3Sent if k.info & SECURE != 0 && self.ptk.as_ref().is_some_and(|p| k.mic_ok(&p.kck)) => {
                if self.tricks.lose_msg4 > 0 { self.tricks.lose_msg4 -= 1; return; }
                self.peer = Peer::Open;
                self.resend = u64::MAX;
                self.handshakes += 1;
            }
            Peer::Open if k.info & PAIRWISE == 0 && self.ptk.as_ref().is_some_and(|p| k.mic_ok(&p.kck)) => self.rekeys += 1,
            _ => {}
        }
    }
}
