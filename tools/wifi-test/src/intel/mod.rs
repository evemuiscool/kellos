//! The Intel driver against a simulated card. The card here does what we understood from
//! Linux's driver: this finds our mistakes in applying that, not those in understanding.
//! Uses the real firmware files if the host has them (Debian: firmware-iwlwifi).
#[path = "../../../../src/drivers/net/wifi/intel/device.rs"]
pub mod device;
#[path = "../../../../src/drivers/net/wifi/intel/fw.rs"]
pub mod fw;
#[path = "../../../../src/drivers/net/wifi/intel/msg.rs"]
pub mod msg;

mod card;
use crate::ap::{Ap, Peer};
use crate::frame::*;
use crate::station::*;
use card::{Card, World};
use device::Device;
use msg::*;

const OUR_MAC: Mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];

pub fn file(ax210: bool) -> Option<Vec<u8>> {
    let name = if ax210 { "iwlwifi-ty-a0-gf-a0-72.ucode" } else { "iwlwifi-cc-a0-72.ucode" };
    let f = std::fs::read(format!("/lib/firmware/{name}")).ok();
    if f.is_none() { println!("no {name}: not tested"); }
    f
}
pub fn pnvm(ax210: bool) -> Option<Vec<u8>> { ax210.then(|| std::fs::read("/lib/firmware/iwlwifi-ty-a0-gf-a0.pnvm").unwrap()) }

fn link(channel: u8, aid: u16) -> Link {
    let mut ht = [0; 26];
    ht[0] = 0x2D; ht[1] = 1; ht[2] = 0x17; ht[3] = 0xFF; ht[4] = 0xFF;
    Link { bssid: [2, 0, 0, 0, 0xA9, channel], channel: Channel(channel), aid, beacon_interval: 100,
        rates: vec![0x82, 0x84, 0x8B, 0x96, 12, 18, 24, 36, 48, 72, 96, 108], ht: Some(ht), qos: true, short_slot: true, signal: -50 }
}

/// Sizes and offsets as the C compiler has them for Linux 6.12's headers.
#[test]
fn layouts() {
    let l = link(6, 7);
    let b = Beacon { tsf: 0x1122_3344_5566, heard: 0x0102_0304, dtim_count: 2, dtim_period: 3 };
    let u32_at = |m: &[u8], at| le32(m, at).unwrap();
    let m = mac_context(MODIFY, &OUR_MAC, Some(&l), Some(&b));
    assert_eq!(m.len(), 148);
    assert_eq!(m[16..22], OUR_MAC);
    assert_eq!(m[24..30], l.bssid);
    assert_eq!(u32_at(&m, 32), 0xF); // CCK answer rates
    assert_eq!(u32_at(&m, 36), 0x15); // OFDM: 6, 12, 24
    assert_eq!((u32_at(&m, 44), u32_at(&m, 48)), (0, 1 << 4)); // preamble, slot
    assert_eq!(u32_at(&m, 52), 1 << 2);
    assert_eq!(u32_at(&m, 56), 3);
    assert_eq!(m[60..68], [15, 0, 0xFF, 3, 7, 1 << 1, 0, 0]); // background
    assert_eq!(m[84..92], [3, 0, 7, 0, 2, 1 << 4, 0xE0, 5]); // voice
    assert_eq!(u32_at(&m, 100), 1);
    assert_eq!(u32_at(&m, 104), b.heard + 204_800);
    assert_eq!(le64(&m, 108).unwrap(), b.tsf + 204_800);
    assert_eq!((u32_at(&m, 116), u32_at(&m, 124), u32_at(&m, 128), u32_at(&m, 132), u32_at(&m, 136), u32_at(&m, 140)), (100, 300, 0, 10, 7, b.heard));

    let m = station(&l, true);
    assert_eq!((m.len(), m[0], &m[8..14], m[16], m[35], m[36]), (48, 1, &l.bssid[..], 0, 0, 7));
    assert_eq!((u32_at(&m, 20), u32_at(&m, 24)), (1 << 28 | 3 << 19 | 5 << 23, 3 << 26 | 3 << 28 | 1 << 17 | 0xF << 19 | 7 << 23));
    assert_eq!(binding(ADD, 0).len(), 28);
    let m = phy_context(ADD, Channel(36), 3, 1);
    assert_eq!((m.len(), m[8], m[12], u32_at(&m, 16), u32_at(&m, 20)), (32, 36, 0, 1, 3 << 1 | 2 << 10 | 2 << 12));
    assert_eq!(session_protection(ADD, 900), Msg::new().u32(0).u32(1).u32(0).u32(878).u64(0).0);
    let m = msg::queue(15, 256, 0x1000, 0x2000);
    assert_eq!((m.len(), m[1], u32_at(&m, 4), le64(&m, 8), le64(&m, 16)), (24, 15, 5, Some(0x1000), Some(0x2000)));
    let m = rate_control(&l, 3);
    assert_eq!((m.len(), m[5], m[6], m[7], le16(&m, 8), le16(&m, 10)), (28, 1, 3, 1, Some(3), Some(0xFFF)));
    assert_eq!((le16(&m, 12), le16(&m, 18), le16(&m, 24)), (Some(0xFF), Some(0xFF), Some(0)));
    assert_eq!(rate_control(&link(6, 0), 3)[5], 0); // no HT before the association
    assert_eq!((flush().len(), mac_power().len(), mac_power()[6], multicast(&l.bssid).len()), (8, 40, 25, 12));
    assert_eq!(country(0x5A5A, 0x10).len(), 28);

    let names = [vec![], b"hidden".to_vec()];
    let m = scan(&OUR_MAC, Channel(6), &names, &[0; 26], true);
    assert_eq!(m.len(), 1940);
    assert_eq!((le16(&m, 8), le16(&m, 18), u32_at(&m, 36), m[40], m[41]), (Some(0x82), Some(300), 6, 110, 110));
    assert_eq!((m[44], m[45], u32_at(&m, 48), m[52], m[53], m[54]), (0x20, 1, 3, 6, 1, 1));
    assert_eq!((m[584 + 2], le16(&m, 596), le16(&m, 598)), (1, Some(0), Some(26)));
    assert_eq!((m[616], m[640], m[641]), (0x40, 0, 0)); // a probe request, with an empty name
    assert_eq!((m[1133], m[1134 + 33], &m[1134 + 34..1134 + 40]), (0, 6, &b"hidden"[..]));
    assert_eq!(le16(&scan(&OUR_MAC, Channel(36), &[], &[0; 26], false), 8).unwrap() & 0x800, 0x800); // passive

    let mut f = header(QOS_DATA | FC_TO_DS, &l.bssid, &OUR_MAC, &l.bssid);
    f.extend_from_slice(&[0, 0]);
    let t = transmit(&f, 26, Some(1 << 14), false, 0x0203);
    assert_eq!((t.len(), t[0], le16(&t, 2), le16(&t, 4), le16(&t, 6), u32_at(&t, 8), u32_at(&t, 20)), (24 + 28, TX, Some(0x203), Some(26), Some(13 << 8 | 1 << 13), 7, 1 << 14));
    let t = transmit(&f, 26, None, true, 0);
    assert_eq!((t.len(), le16(&t, 6), u32_at(&t, 8)), (32 + 28, Some(2), 13 << 8 | 1 << 13));
}

#[test]
fn rates() {
    assert_eq!(answer_rates(&[0x82, 0x84, 11, 22]), (3, 0x15));
    assert_eq!(answer_rates(&[0x8C, 18, 0x98, 36, 0xB0]), (0xF, 0x15));
    assert_eq!(slow_rate(&[0x8C, 18], Channel(36)), 1 << 14 | 1 << 8);
    assert_eq!(slow_rate(&[0x82, 4], Channel(1)), 1 << 14);
}

#[test]
fn firmware_files() {
    for ax210 in [false, true] {
        let Some(f) = file(ax210) else { continue };
        let fw = fw::Firmware::parse(&f).unwrap();
        assert_eq!(fw.loader.is_empty(), !ax210);
        for &(g, c, cmd, answer) in VERSIONS {
            let v = fw.version(g, c).unwrap();
            assert!((cmd == 0 || v.0 == cmd) && (answer == 0 || v.1 == answer), "{g:x}.{c:02x}: {v:?}");
        }
        assert!(capa::NEEDED.iter().all(|c| fw.has(c.0)));
        // Damaged ones are refused or read as something, but nothing breaks.
        for n in (0..f.len()).step_by(4099).chain(0..2000) { let _ = fw::Firmware::parse(&f[..n]); }
    }
    let Some(p) = pnvm(true) else { return };
    let c = fw::calibration(&p, [0x610D0, 0, 0], 0x42, 0x10D).unwrap();
    assert_eq!(c.len(), 1660 - 4 + 12008 - 4);
    assert!(fw::calibration(&p, [0x610D0, 0, 0], 0x42, 0x10E).is_none());
    assert!(fw::calibration(&p, [1, 0, 0], 0x42, 0x10D).is_none());
    for n in (0..p.len()).step_by(97) { let _ = fw::calibration(&p[..n], [0x610D0, 0, 0], 0x42, 0x10D); }
}

/// Whatever the air brings, the parser of received frames survives it.
#[test]
fn received_junk() {
    let mut x = 1u64;
    for _ in 0..200_000 {
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        let len = (x % 140) as usize;
        let mut b: Vec<u8> = (0..len).map(|i| (x.rotate_left(i as u32 * 7) >> 3) as u8).collect();
        if len > 16 { b[0] = (x >> 40) as u8 % 100; b[1] = 0; b[12] |= 3; }
        for ax210 in [false, true] { let _ = received(&b, ax210); }
        let _ = (transmitted(&b), block_acked(&b), nvm(&b), country_answer(&b), alive(&b));
    }
}

fn world(ax210: bool, aps: Vec<Ap>) -> Option<World> {
    let f = file(ax210)?;
    let card = Card::new(ax210, OUR_MAC, aps, &f, pnvm(ax210));
    let mut d = Device::new(card.clone(), crate::dma::DmaDevice, ax210);
    d.start(&f, pnvm(ax210).as_deref()).unwrap();
    assert_eq!(d.mac, OUR_MAC);
    let caps = Caps { mac: d.mac, ghz5: d.nvm.as_ref().unwrap().ghz5, ht: Some(d.ht()) };
    assert!(caps.ghz5);
    Some(World::new(card, d, caps))
}

fn eth(dst: Mac, src: Mac, len: usize) -> Vec<u8> {
    let mut e = [&dst[..], &src, &[8, 0]].concat();
    e.extend((0..len).map(|i| i as u8));
    e
}
const PEER: Mac = [2, 0, 0, 0, 0, 9];

fn traffic(w: &mut World, ap: usize) {
    for len in [1, 47, 48, 49, 50, 800, 1500] {
        let (up, down) = (eth(PEER, OUR_MAC, len), eth(OUR_MAC, PEER, len));
        w.card.ap(ap, |a| a.lan.clear());
        w.sta.tx_eth(w.now(), &up);
        w.act();
        w.card.ap(ap, |a| a.send_eth(&down));
        assert!(w.until(500, |w| w.eth.contains(&down)), "nothing came down ({len})");
        assert!(w.until(500, |w| w.card.ap(ap, |a| a.lan.contains(&up))), "nothing went up ({len})");
        w.eth.clear();
    }
}

fn whole_story(ax210: bool) {
    let aps = vec![Ap::new(b"home", b"correct horse", Channel(6)), Ap::new(b"upstairs", b"battery staple", Channel(44)), Ap::new(b"cafe", b"", Channel(1))];
    let Some(mut w) = world(ax210, aps) else { return };
    w.connect("home", "correct horse");
    assert!(w.until(15_000, |w| w.sta.ready()), "{:?}", w.log);
    assert!(w.until(500, |w| w.card.settled()), "never told about the association");
    traffic(&mut w, 0);
    // Many frames: every index wraps, and the rings fill.
    w.card.ap(0, |a| a.lan.clear());
    for i in 0..1500 {
        while !w.dev.room() { w.step(); }
        w.sta.tx_eth(w.now(), &eth(PEER, OUR_MAC, 60 + i % 7));
        w.act();
        if i % 5 == 0 { w.step(); }
    }
    assert!(w.until(2000, |w| w.card.ap(0, |a| a.lan.len() >= 1500)), "{}", w.card.ap(0, |a| a.lan.len()));
    traffic(&mut w, 0);
    assert!(!w.card.ap(0, |a| a.nonce_reuse));

    // A scan while connected, and still connected.
    w.sta.start_scan(w.now());
    w.act();
    assert!(w.until(15_000, |w| w.card.scanned(44) >= 2));
    assert!(w.until(15_000, |w| w.sta.ready() && !w.card.scanning()));
    traffic(&mut w, 0);

    // The firmware falls over: back without the access point noticing.
    let shakes = w.card.ap(0, |a| a.handshakes);
    w.card.crash();
    assert!(w.until(500, |w| w.dev.broken.is_some()));
    let f = file(ax210).unwrap();
    w.dev.restart(&f, pnvm(ax210).as_deref()).unwrap();
    assert!(w.until(500, |w| w.card.settled()));
    traffic(&mut w, 0);
    assert_eq!(w.card.ap(0, |a| a.handshakes), shakes);

    // The other band; then goodbye.
    w.connect("upstairs", "battery staple");
    assert!(w.until(15_000, |w| w.sta.ready()), "{:?}", w.log);
    assert_eq!(w.card.ap(0, |a| a.peer), Peer::Nobody);
    traffic(&mut w, 1);
    w.sta.disconnect(w.now());
    w.act();
    assert_eq!(w.card.ap(1, |a| a.peer), Peer::Nobody);
    w.connect("cafe", "");
    assert!(w.until(15_000, |w| w.sta.ready()), "{:?}", w.log);
    traffic(&mut w, 2);
    w.dev.stop();
    assert!(w.card.is_off());
    println!("{}", w.dev.trace());
}

#[test]
fn ax200() { whole_story(false) }
#[test]
fn ax210() { whole_story(true) }

/// A firmware that stops answering, at any point, gives an error and no hang.
#[test]
fn refusals() {
    let Some(f) = file(false) else { return };
    let card = Card::new(false, OUR_MAC, vec![], &f, None);
    card.mute_after(3);
    let mut d = Device::new(card.clone(), crate::dma::DmaDevice, false);
    let e = d.start(&f, None).unwrap_err();
    assert!(e.contains("no answer"), "{e}");
    card.mute_after(usize::MAX);
    d.stop();
    d.start(&f, None).unwrap();
}
