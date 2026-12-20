//! The WPA2 handshakes, station side (EAPOL-Key frames): the four-way handshake proves
//! that both sides know the network's key and makes fresh ones, the group key handshake
//! renews the key for broadcasts.
//!
//! What makes it safe, beyond the cryptography: a key that is already in use is never
//! installed again (that would restart its packet numbers: the KRACK attacks), replay
//! counters only move on frames whose MIC was right, and the access point's security
//! settings are compared with those in its beacon (no downgrade).
use super::crypto::{hmac_sha1, key_unwrap, prf_sha1, same};
use super::frame::{ies, Mac, IE_RSN, IE_VENDOR, OUR_RSN};
use alloc::vec::Vec;

// Key information bits.
pub const PAIRWISE: u16 = 1 << 3;
pub const INSTALL: u16 = 1 << 6;
pub const ACK: u16 = 1 << 7;
pub const MIC: u16 = 1 << 8;
pub const SECURE: u16 = 1 << 9;
pub const ERROR: u16 = 1 << 10;
pub const REQUEST: u16 = 1 << 11;
pub const ENCRYPTED: u16 = 1 << 12;
/// Descriptor version 2: HMAC-SHA1 MIC, AES key wrap.
pub const VERSION: u16 = 2;

/// Bytes before the key data, and where the MIC is.
pub const FIXED: usize = 99;
const MIC_AT: usize = 81;

/// An EAPOL-Key frame.
pub struct KeyFrame<'a> {
    pub info: u16,
    pub replay: u64,
    pub nonce: [u8; 32],
    pub rsc: u64,
    pub data: &'a [u8],
    raw: &'a [u8],
}

impl<'a> KeyFrame<'a> {
    pub fn parse(f: &'a [u8]) -> Option<KeyFrame<'a>> {
        // 802.1X: version, type 3 (key), length; then descriptor type 2 (RSN).
        if f.len() < FIXED || f[1] != 3 || f[4] != 2 { return None; }
        let raw = f.get(..4 + u16::from_be_bytes([f[2], f[3]]) as usize)?;
        if raw.len() < FIXED { return None; }
        let data = raw.get(FIXED..FIXED + u16::from_be_bytes([f[97], f[98]]) as usize)?;
        let mut rsc = [0; 8];
        rsc[..6].copy_from_slice(&f[65..71]);
        Some(KeyFrame {
            info: u16::from_be_bytes([f[5], f[6]]), replay: u64::from_be_bytes(f[9..17].try_into().unwrap()),
            nonce: f[17..49].try_into().unwrap(), rsc: u64::from_le_bytes(rsc), data, raw,
        })
    }
    pub fn mic_ok(&self, kck: &[u8; 16]) -> bool {
        let m = hmac_sha1(kck, &[&self.raw[..MIC_AT], &[0; 16], &self.raw[MIC_AT + 16..]]);
        same(&m[..16], &self.raw[MIC_AT..MIC_AT + 16])
    }
}

/// Build an EAPOL-Key frame, signed if there is a `kck`.
pub fn key_frame(info: u16, replay: u64, nonce: &[u8; 32], rsc: u64, data: &[u8], kck: Option<&[u8; 16]>) -> Vec<u8> {
    let mut f = alloc::vec![0u8; FIXED];
    f[0] = 2; // 802.1X-2004
    f[1] = 3;
    f[2..4].copy_from_slice(&((FIXED - 4 + data.len()) as u16).to_be_bytes());
    f[4] = 2;
    f[5..7].copy_from_slice(&(info | VERSION).to_be_bytes());
    if info & PAIRWISE != 0 && info & ACK != 0 { f[8] = 16; } // key length
    f[9..17].copy_from_slice(&replay.to_be_bytes());
    f[17..49].copy_from_slice(nonce);
    f[65..71].copy_from_slice(&rsc.to_le_bytes()[..6]);
    f[97..99].copy_from_slice(&(data.len() as u16).to_be_bytes());
    f.extend_from_slice(data);
    if let Some(kck) = kck {
        let m = hmac_sha1(kck, &[&f]);
        f[MIC_AT..MIC_AT + 16].copy_from_slice(&m[..16]);
    }
    f
}

/// The pairwise transient key: signing, wrapping and data keys.
#[derive(Clone, PartialEq)]
pub struct Ptk { pub kck: [u8; 16], pub kek: [u8; 16], pub tk: [u8; 16] }

impl Ptk {
    pub fn derive(pmk: &[u8; 32], aa: &Mac, spa: &Mac, anonce: &[u8; 32], snonce: &[u8; 32]) -> Ptk {
        let mut d = [0u8; 76];
        d[..6].copy_from_slice(aa.min(spa));
        d[6..12].copy_from_slice(aa.max(spa));
        d[12..44].copy_from_slice(anonce.min(snonce));
        d[44..].copy_from_slice(anonce.max(snonce));
        let mut k = [0u8; 48];
        prf_sha1(pmk, "Pairwise key expansion", &d, &mut k);
        Ptk { kck: k[..16].try_into().unwrap(), kek: k[16..32].try_into().unwrap(), tk: k[32..].try_into().unwrap() }
    }
}

/// What a received key frame leads to, in this order.
#[derive(Debug, PartialEq)]
pub enum Out {
    Send(Vec<u8>),
    InstallPtk([u8; 16]),
    /// Frames with packet numbers up to `rsc` were sent before we joined.
    InstallGtk { id: u8, key: [u8; 16], rsc: u64 },
    /// The handshake is complete.
    Done,
    Fail(&'static str),
}

pub struct Supplicant {
    pmk: [u8; 32],
    aa: Mac,
    spa: Mac,
    /// The RSN element's contents in the access point's beacon.
    ap_rsn: Vec<u8>,
    snonce: [u8; 32],
    /// From message 1, with the access point's nonce; proven by message 3.
    pending: Option<([u8; 32], Ptk)>,
    ptk: Option<Ptk>,
    gtk: Option<(u8, [u8; 16])>,
    /// Last replay counter in an authentic frame.
    replay: Option<u64>,
}

impl Supplicant {
    pub fn new(pmk: [u8; 32], aa: Mac, spa: Mac, ap_rsn: Vec<u8>, snonce: [u8; 32]) -> Supplicant {
        Supplicant { pmk, aa, spa, ap_rsn, snonce, pending: None, ptk: None, gtk: None, replay: None }
    }

    /// We answered message 1 and have no word back: what a wrong password looks like.
    pub fn unproven(&self) -> bool { self.pending.is_some() && self.ptk.is_none() }

    /// `fresh`: random bytes for the next handshake's nonce.
    pub fn rx(&mut self, eapol: &[u8], fresh: &[u8; 32]) -> Vec<Out> {
        let mut out = Vec::new();
        let Some(k) = KeyFrame::parse(eapol) else { return out };
        if k.info & 7 != VERSION || k.info & ACK == 0 || k.info & (ERROR | REQUEST) != 0 { return out; }
        if self.replay.is_some_and(|r| k.replay <= r) { return out; }
        if k.info & PAIRWISE == 0 { self.group(&k, &mut out); }
        else if k.info & MIC == 0 { self.message1(&k, fresh, &mut out); }
        else { self.message3(&k, &mut out); }
        out
    }

    fn message1(&mut self, k: &KeyFrame, fresh: &[u8; 32], out: &mut Vec<Out>) {
        // A new nonce for each handshake, the same one when message 1 is repeated.
        if self.pending.as_ref().is_none_or(|p| p.0 != k.nonce) {
            if self.ptk.is_some() && self.pending.is_none() { self.snonce = *fresh; }
            self.pending = Some((k.nonce, Ptk::derive(&self.pmk, &self.aa, &self.spa, &k.nonce, &self.snonce)));
        }
        let ptk = &self.pending.as_ref().unwrap().1;
        let mut rsn = alloc::vec![IE_RSN, OUR_RSN.len() as u8];
        rsn.extend_from_slice(&OUR_RSN);
        out.push(Out::Send(key_frame(PAIRWISE | MIC, k.replay, &self.snonce, 0, &rsn, Some(&ptk.kck))));
    }

    fn message3(&mut self, k: &KeyFrame, out: &mut Vec<Out>) {
        // Message 4 may have been lost: message 3 again, after the key was installed.
        let repeated = self.pending.is_none();
        let ptk = match (&self.pending, &self.ptk) {
            (Some((nonce, p)), _) if *nonce == k.nonce => p.clone(),
            (None, Some(p)) => p.clone(),
            _ => return,
        };
        if k.info & (INSTALL | ENCRYPTED) != INSTALL | ENCRYPTED || !k.mic_ok(&ptk.kck) { return; }
        self.replay = Some(k.replay);
        let Some(data) = key_unwrap(&ptk.kek, k.data) else { return out.push(Out::Fail("damaged keys in message 3")) };
        if ies(&data).find(|i| i.0 == IE_RSN).map(|i| i.1) != Some(&self.ap_rsn[..]) {
            return out.push(Out::Fail("the access point's security settings differ from its beacon's"));
        }
        let Some(gtk) = find_gtk(&data) else { return out.push(Out::Fail("no group key in message 3")) };
        out.push(Out::Send(key_frame(PAIRWISE | MIC | SECURE, k.replay, &[0; 32], 0, &[], Some(&ptk.kck))));
        if !repeated {
            self.pending = None;
            // Never the same key twice.
            if self.ptk.as_ref() != Some(&ptk) { out.push(Out::InstallPtk(ptk.tk)); }
            self.ptk = Some(ptk);
        }
        self.install_gtk(gtk, k.rsc, out);
        out.push(Out::Done);
    }

    fn group(&mut self, k: &KeyFrame, out: &mut Vec<Out>) {
        let Some(ptk) = self.ptk.clone() else { return };
        let want = MIC | SECURE | ENCRYPTED;
        if k.info & want != want || !k.mic_ok(&ptk.kck) { return; }
        self.replay = Some(k.replay);
        let Some(gtk) = key_unwrap(&ptk.kek, k.data).and_then(|d| find_gtk(&d)) else { return };
        out.push(Out::Send(key_frame(MIC | SECURE, k.replay, &[0; 32], 0, &[], Some(&ptk.kck))));
        self.install_gtk(gtk, k.rsc, out);
    }

    fn install_gtk(&mut self, gtk: (u8, [u8; 16]), rsc: u64, out: &mut Vec<Out>) {
        if self.gtk == Some(gtk) { return; }
        self.gtk = Some(gtk);
        out.push(Out::InstallGtk { id: gtk.0, key: gtk.1, rsc });
    }
}

/// The group key data element: vendor element 00-0F-AC type 1, key id, reserved, key.
fn find_gtk(data: &[u8]) -> Option<(u8, [u8; 16])> {
    ies(data).find(|(id, v)| *id == IE_VENDOR && v.starts_with(&[0x00, 0x0F, 0xAC, 1]))
        .and_then(|(_, v)| Some((v.get(4)? & 3, v.get(6..)?.try_into().ok()?)))
}

/// For an access point (ap.rs): message 3's key data, before wrapping.
pub fn gtk_data(rsn: &[u8], id: u8, gtk: &[u8; 16]) -> Vec<u8> {
    let mut d = Vec::new();
    if !rsn.is_empty() { super::frame::put_ie(&mut d, IE_RSN, rsn); }
    let mut v = alloc::vec![0x00, 0x0F, 0xAC, 1, id, 0];
    v.extend_from_slice(gtk);
    super::frame::put_ie(&mut d, IE_VENDOR, &v);
    // Padding to a multiple of 8: 0xDD, then zeros.
    if d.len() % 8 != 0 { d.push(IE_VENDOR); d.resize(d.len().next_multiple_of(8), 0); }
    d
}
