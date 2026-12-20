//! The station against the simulated access point, over simulated air and time.
use crate::ap::{Ap, Peer};
use crate::frame::*;
use crate::station::*;
use std::cell::Cell;

const ME: Mac = [2, 0, 0, 0, 0, 1];
const PEER: Mac = [2, 0, 0, 0, 0, 9];

thread_local!(static SEED: Cell<u64> = const { Cell::new(1) });
fn next() -> u64 {
    SEED.with(|s| { let mut x = s.get(); x ^= x << 13; x ^= x >> 7; x ^= x << 17; s.set(x); x })
}
fn rng(b: &mut [u8]) { for b in b { *b = next() as u8; } }

struct World {
    now: u64,
    sta: Station,
    aps: Vec<Ap>,
    tuned: Channel,
    carrier: bool,
    eth: Vec<Vec<u8>>,
    log: Vec<String>,
    /// Every frame sent by the station.
    sent: Vec<(Channel, Vec<u8>)>,
    /// Every frame the station received.
    heard: Vec<Vec<u8>>,
    /// One frame in this many is lost, each way (0: none).
    loss: u64,
}

impl World {
    fn new(aps: Vec<Ap>) -> World {
        let caps = Caps { mac: ME, ghz5: true, ht: None };
        World { now: 1000, sta: Station::new(caps, rng), aps, tuned: Channel(0), carrier: false, eth: vec![], log: vec![], sent: vec![], heard: vec![], loss: 0 }
    }
    fn lost(&self) -> bool { self.loss != 0 && next() % self.loss == 0 }
    fn hear(&mut self, data: Vec<u8>) {
        self.heard.push(data.clone());
        self.sta.rx(self.now, &RxFrame { data, channel: self.tuned, signal: -40 });
        self.settle();
    }
    fn settle(&mut self) {
        while let Some(a) = self.sta.acts.pop_front() {
            match a {
                Act::Tune(c) => self.tuned = c,
                Act::Tx(f) => {
                    self.sent.push((self.tuned, f.data.clone()));
                    if self.lost() { continue; }
                    for ap in self.aps.iter_mut().filter(|a| a.channel == self.tuned) { ap.rx(self.now, &f.data); }
                }
                Act::Link(_) => {}
                Act::Eth(e) => self.eth.push(e),
                Act::Carrier(c) => { assert_ne!(self.carrier, c); self.carrier = c; }
                Act::Log(l) => self.log.push(format!("{} {l}", self.now)),
            }
        }
    }
    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.now += 1;
            if self.now >= self.sta.deadline() { self.sta.tick(self.now); }
            self.settle();
            for i in 0..self.aps.len() {
                self.aps[i].tick(self.now);
                for f in std::mem::take(&mut self.aps[i].air) {
                    if self.aps[i].channel == self.tuned && !self.lost() { self.hear(f); }
                }
            }
        }
    }
    fn connect(&mut self, ssid: &str, pw: &str) {
        self.sta.connect(self.now, Network::new(ssid.as_bytes(), pw.as_bytes()).unwrap());
        self.settle();
    }
    fn send(&mut self, e: &[u8]) { self.sta.tx_eth(self.now, e); self.settle(); }
}

fn eth(dst: Mac, src: Mac, text: &str) -> Vec<u8> { [&dst[..], &src, &[8, 0], text.as_bytes()].concat() }
fn home() -> Ap { Ap::new(b"home", b"correct horse", Channel(6)) }

/// Traffic passes both ways, and what isn't ours doesn't.
fn check_traffic(w: &mut World, ap: usize) {
    w.eth.clear();
    w.aps[ap].lan.clear();
    let up = eth(PEER, ME, "up");
    w.send(&up);
    assert_eq!(w.aps[ap].lan, [up]);
    let (down, all, other) = (eth(ME, PEER, "down"), eth(BROADCAST, PEER, "all"), eth(BROADCAST, ME, "echo"));
    for e in [&down, &all, &other] { w.aps[ap].send_eth(e); }
    w.run(1);
    assert_eq!(w.eth, [down, all]);
}

#[test]
fn wpa2() {
    let mut w = World::new(vec![home(), Ap::new(b"other", b"something", Channel(1))]);
    w.connect("home", "correct horse");
    w.run(5000);
    assert!(w.carrier, "{:?}", w.log);
    assert_eq!(w.aps[0].handshakes, 1);
    check_traffic(&mut w, 0);
    // A new group key, then traffic again.
    w.aps[0].rekey();
    w.run(1);
    assert_eq!(w.aps[0].rekeys, 1);
    check_traffic(&mut w, 0);
    // Half an hour later: still the same connection.
    w.run(1_800_000);
    assert!(w.carrier && w.aps[0].handshakes == 1, "{:?}", w.log);
    check_traffic(&mut w, 0);
    w.sta.disconnect(w.now);
    w.settle();
    assert!(!w.carrier && w.aps[0].peer == Peer::Nobody);
}

#[test]
fn open_and_5ghz() {
    let mut w = World::new(vec![Ap::new(b"cafe", b"", Channel(149))]);
    w.connect("cafe", "");
    w.run(10_000);
    assert!(w.carrier, "{:?}", w.log);
    check_traffic(&mut w, 0);
    // Nothing was sent on a 5 GHz channel where no access point had been heard.
    assert!(w.sent.iter().all(|(c, _)| c.0 <= 11 || c.0 == 149));
}

#[test]
fn hidden() {
    for ch in [3, 13, 64] {
        let mut ap = Ap::new(b"secret", b"correct horse", Channel(ch));
        ap.tricks.hidden = true;
        let mut w = World::new(vec![ap]);
        w.connect("secret", "correct horse");
        w.run(15_000);
        assert!(w.carrier, "channel {ch}: {:?}", w.log);
    }
}

#[test]
fn wrong_password() {
    let mut w = World::new(vec![home()]);
    w.connect("home", "incorrect horse");
    w.run(60_000);
    assert!(!w.carrier);
    assert_eq!(w.sta.error.as_deref(), Some("wrong password?"));
    assert_eq!(w.sta.state(), State::Idle); // gave up
    w.connect("home", "correct horse");
    w.run(5000);
    assert!(w.carrier, "{:?}", w.log);
}

#[test]
fn not_there_then_there() {
    let mut w = World::new(vec![home()]);
    w.aps[0].tricks.silent = true;
    w.connect("home", "correct horse");
    w.run(20_000);
    assert_eq!(w.sta.error.as_deref(), Some("network not found"));
    w.aps[0].tricks.silent = false;
    w.run(40_000);
    assert!(w.carrier, "{:?}", w.log);
    // The access point goes away without a word, and comes back.
    w.aps[0].tricks.silent = true;
    w.run(5000);
    assert!(!w.carrier);
    w.aps[0].tricks.silent = false;
    w.run(40_000);
    assert!(w.carrier, "{:?}", w.log);
    // It throws us out: back in.
    w.aps[0].deauth(4);
    w.run(1);
    assert!(!w.carrier);
    w.run(10_000);
    assert!(w.carrier, "{:?}", w.log);
    check_traffic(&mut w, 0);
}

#[test]
fn unsupported_security_is_named() {
    let mut w = World::new(vec![home()]);
    w.connect("home", "");
    w.run(5000);
    assert_eq!(w.sta.error.as_deref(), Some("this network needs a password"));
    let mut w = World::new(vec![Ap::new(b"cafe", b"", Channel(1))]);
    w.connect("cafe", "a password");
    w.run(5000);
    assert_eq!(w.sta.error.as_deref(), Some("this network is open: it has no password"));
}

#[test]
fn scan_while_connected() {
    let mut w = World::new(vec![home(), Ap::new(b"other", b"something", Channel(100))]);
    w.sta.start_scan(w.now);
    w.run(6000);
    assert_eq!(w.sta.scans, 1);
    assert_eq!(w.sta.networks().len(), 2);
    w.connect("home", "correct horse");
    w.run(5000);
    w.sta.start_scan(w.now);
    w.run(10);
    assert!(!w.sta.ready());
    w.run(6000);
    assert!(w.carrier && w.sta.ready(), "{:?}", w.log);
    assert_eq!(w.aps[0].handshakes, 1);
    check_traffic(&mut w, 0);
}

#[test]
fn lossy_air() {
    for seed in 1..40 {
        SEED.set(seed);
        let mut w = World::new(vec![home()]);
        w.loss = 5;
        w.connect("home", "correct horse");
        w.run(60_000);
        assert!(w.aps[0].handshakes > 0, "seed {seed}: {:?}", w.log);
        assert!(!w.aps[0].nonce_reuse, "seed {seed}");
    }
}

// ---------------- attacks ----------------

#[test]
fn krack_repeated_message_3() {
    let mut w = World::new(vec![home()]);
    w.aps[0].tricks.lose_msg4 = 2;
    w.connect("home", "correct horse");
    // Traffic goes out between the repeats: its packet numbers must never start again.
    for _ in 0..6000 { w.run(1); w.send(&eth(PEER, ME, "x")); }
    assert_eq!(w.aps[0].handshakes, 1, "{:?}", w.log);
    assert!(!w.aps[0].nonce_reuse);
    check_traffic(&mut w, 0);
}

#[test]
fn downgrade_in_message_3() {
    let mut w = World::new(vec![home()]);
    w.aps[0].tricks.lie_in_msg3 = true;
    w.connect("home", "correct horse");
    w.run(5000);
    assert!(!w.carrier);
    assert!(w.log.iter().any(|l| l.contains("differ from its beacon")), "{:?}", w.log);
}

#[test]
fn replays_and_plaintext_are_dropped() {
    let mut w = World::new(vec![home()]);
    w.connect("home", "correct horse");
    w.run(5000);
    check_traffic(&mut w, 0);
    w.eth.clear();
    // Everything ever received, again.
    let (carrier_frames, sent) = (w.heard.clone(), w.sent.len());
    for f in carrier_frames { if Hdr::parse(&f).unwrap().is_data() { w.hear(f); } }
    assert!(w.eth.is_empty() && w.carrier);
    assert!(w.sent[sent..].iter().all(|(_, f)| Hdr::parse(f).unwrap().kind() != QOS_DATA), "answered a replay");
    // Unencrypted data, unicast and broadcast, plain and aggregated.
    let mut lan = Ap::new(b"home", b"", Channel(6));
    for dst in [ME, BROADCAST] { lan.send_eth(&eth(dst, PEER, "injected")); }
    let mut a = lan.air[0].clone();
    a[24] |= 0x80;
    lan.air.push(a);
    for f in lan.air { w.hear(f); }
    // Damaged.
    w.aps[0].send_eth(&eth(ME, PEER, "damaged"));
    let mut f = w.aps[0].air.pop().unwrap();
    *f.last_mut().unwrap() ^= 1;
    w.hear(f);
    assert!(w.eth.is_empty());
    check_traffic(&mut w, 0);
}

#[test]
fn amsdu_injection() {
    // A single frame with the (unauthenticated) aggregate bit set.
    let body = eth_body(&eth(ME, PEER, "some text that could be read as an aggregate's headers"));
    assert!(amsdu(&body).is_empty());
    // A real aggregate of two.
    let mut a = vec![];
    for t in ["one", "two!!"] {
        let e = eth(ME, PEER, t);
        let b = eth_body(&e);
        a.resize(a.len().next_multiple_of(4), 0);
        a.extend([&e[..12], &(b.len() as u16).to_be_bytes(), &b].concat());
    }
    assert_eq!(amsdu(&a), [eth(ME, PEER, "one"), eth(ME, PEER, "two!!")]);
}

/// Damaged and random frames in every state: no panic, nothing delivered that was forged.
#[test]
fn garbage() {
    for seed in 1..60 {
        SEED.set(seed);
        let mut w = World::new(vec![home()]);
        w.connect("home", "correct horse");
        for round in 0..2500 {
            w.run(1);
            let mut f = match w.heard.len() {
                n if n > 0 && round % 4 != 0 => w.heard[next() as usize % n].clone(),
                _ => { let mut f = vec![0; next() as usize % 200]; rng(&mut f); f }
            };
            for _ in 0..1 + next() % 4 {
                if f.is_empty() { break; }
                let i = next() as usize % f.len();
                match next() % 3 { 0 => f[i] = next() as u8, 1 => f.truncate(i), _ => f.insert(i, next() as u8) }
            }
            w.heard.truncate(50);
            w.hear(f);
        }
        assert!(w.eth.is_empty(), "seed {seed}: {:?}", w.eth);
        assert!(!w.aps[0].nonce_reuse);
        assert!(w.sta.networks().len() <= 200);
    }
}
