//! Two ad-hoc members over simulated air.
use crate::frame::*;
use crate::ibss::*;
use crate::station::*;

const A: Mac = [2, 0, 0, 0, 0, 0xA];
const B: Mac = [2, 0, 0, 0, 0, 0xB];
const BSSID: Mac = [0x50; 6];

fn rng(b: &mut [u8]) { for (k, b) in b.iter_mut().enumerate() { *b = k as u8 * 7 + 1; } }

fn member(mac: Mac, now: u64) -> Ibss {
    let caps = Caps { mac, ghz5: false, ht: None };
    Ibss::join(&caps, now, Params { ssid: b"adhoc".to_vec(), bssid: Some(BSSID), channel: Channel(1), beacon_interval: 100 }, rng)
}

/// Carry out `from`'s acts: frames go to `to`; returns the Ethernet frames `from` received
/// and whether it has a carrier.
fn settle(from: &mut Ibss, air: &mut Vec<Vec<u8>>, eth: &mut Vec<Vec<u8>>, carrier: &mut bool) {
    while let Some(a) = from.acts.pop_front() {
        match a {
            Act::Tx(f) => air.push(f.data),
            Act::Eth(e) => eth.push(e),
            Act::Carrier(c) => *carrier = c,
            Act::Tune(c) => assert_eq!(c, Channel(1)),
            _ => {}
        }
    }
}

fn rx(m: &mut Ibss, now: u64, f: Vec<u8>) { m.rx(now, &RxFrame { data: f, channel: Channel(1), signal: -40 }); }

#[test]
fn members_beacon_and_exchange_data() {
    let (mut a, mut b) = (member(A, 0), member(B, 0));
    let (mut air_a, mut air_b, mut eth_a, mut eth_b) = (vec![], vec![], vec![], vec![]);
    let (mut ca, mut cb) = (false, false);
    settle(&mut a, &mut air_a, &mut eth_a, &mut ca);
    settle(&mut b, &mut air_b, &mut eth_b, &mut cb);
    assert!(ca && cb, "carrier on joining");
    for now in [0, 103, 206] {
        a.tick(now);
        b.tick(now);
        settle(&mut a, &mut air_a, &mut eth_a, &mut ca);
        settle(&mut b, &mut air_b, &mut eth_b, &mut cb);
    }
    assert_eq!(air_a.len(), 3, "a beacon every interval");
    let h = Hdr::parse(&air_a[0]).unwrap();
    assert_eq!((h.kind(), h.a3), (BEACON, BSSID));
    for f in air_a.drain(..) { rx(&mut b, 300, f); }
    for f in air_b.drain(..) { rx(&mut a, 300, f); }
    assert_eq!((a.peers(), b.peers()), (1, 1));
    // An Ethernet frame from A to B.
    let mut e = B.to_vec();
    e.extend_from_slice(&A);
    e.extend_from_slice(&[0x08, 0x00]);
    e.extend_from_slice(b"hello");
    a.tx_eth(&e);
    settle(&mut a, &mut air_a, &mut eth_a, &mut ca);
    let f = air_a.pop().unwrap();
    let h = Hdr::parse(&f).unwrap();
    assert!(h.is_data() && !h.has(FC_TO_DS | FC_FROM_DS));
    rx(&mut b, 301, f.clone());
    settle(&mut b, &mut air_b, &mut eth_b, &mut cb);
    assert_eq!(eth_b, vec![e]);
    // Not ours: another network's BSSID, or for someone else.
    let mut other = f.clone();
    other[16..22].copy_from_slice(&[0x51; 6]);
    rx(&mut b, 302, other);
    let mut elsewhere = f;
    elsewhere[4..10].copy_from_slice(&[2, 0, 0, 0, 0, 0xC]);
    rx(&mut b, 302, elsewhere);
    settle(&mut b, &mut air_b, &mut eth_b, &mut cb);
    assert_eq!(eth_b.len(), 1);
    b.leave();
    settle(&mut b, &mut air_b, &mut eth_b, &mut cb);
    assert!(!cb);
}

#[test]
fn answers_probes_and_authentication() {
    let mut a = member(A, 0);
    let (mut air, mut eth, mut c) = (vec![], vec![], false);
    settle(&mut a, &mut air, &mut eth, &mut c);
    let mut p = header(PROBE_REQ, &BROADCAST, &B, &BROADCAST);
    put_ie(&mut p, IE_SSID, b"adhoc");
    rx(&mut a, 1, p);
    let mut wrong = header(PROBE_REQ, &BROADCAST, &B, &BROADCAST);
    put_ie(&mut wrong, IE_SSID, b"other");
    rx(&mut a, 1, wrong);
    let mut auth = header(AUTH, &A, &B, &BSSID);
    auth.extend_from_slice(&[0, 0, 1, 0, 0, 0]);
    rx(&mut a, 1, auth);
    settle(&mut a, &mut air, &mut eth, &mut c);
    assert_eq!(air.len(), 2, "a probe response and an authentication reply");
    let r = Hdr::parse(&air[0]).unwrap();
    assert_eq!((r.kind(), r.a1), (PROBE_RESP, B));
    let r = Hdr::parse(&air[1]).unwrap();
    assert_eq!((r.kind(), r.a1, &air[1][24..28]), (AUTH, B, &[0u8, 0, 2, 0][..]));
}

#[test]
fn survives_garbage() {
    let mut a = member(A, 0);
    let mut x: u64 = 0x1234_5678;
    for n in 0..20_000 {
        let mut f = Vec::new();
        for _ in 0..(x % 80) { x ^= x << 13; x ^= x >> 7; x ^= x << 17; f.push(x as u8); }
        if n % 3 == 0 && f.len() >= 24 { f[16..22].copy_from_slice(&BSSID); f[0] = [0x08, 0x88, 0x80, 0x40, 0xB0][n % 5]; f[1] = 0; }
        rx(&mut a, n as u64, f);
        a.acts.clear();
    }
}
