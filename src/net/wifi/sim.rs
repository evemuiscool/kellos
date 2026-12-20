//! A radio without hardware, for tests: it hears one simulated access point (ap.rs),
//! behind which is a tiny network (10.9.0.0/24) with a DHCP server and a host, 10.9.0.1,
//! that answers ARP and ping.
use super::ap::Ap;
use super::frame::{Channel, Mac};
use super::station::{Caps, Link, RxFrame, TxFrame};
use super::{now_ms, Radio};
use crate::net::{addr::checksum, dhcp};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub type SharedAp = Arc<crate::sync::SpinLockNoIrq<Ap>>;

pub struct Sim { ap: SharedAp, channel: Channel }

const HOST: Mac = [2, 0, 0, 0, 0, 0x77];
pub const HOST_IP: [u8; 4] = [10, 9, 0, 1];
pub const LEASE_IP: [u8; 4] = [10, 9, 0, 50];

/// Add a simulated radio in range of `ap`.
pub fn add(ap: Ap) -> SharedAp {
    let ap = Arc::new(crate::sync::SpinLockNoIrq::new(ap));
    super::add_radio(alloc::boxed::Box::new(Sim { ap: ap.clone(), channel: Channel(0) }));
    ap
}

impl Radio for Sim {
    fn name(&self) -> String { String::from("sim") }
    fn caps(&self) -> Caps { Caps { mac: [2, 0, 0, 0, 0, 1], ghz5: true, ht: None } }
    fn start(&mut self) -> Result<(), String> {
        // Stands in for the interrupts beacons would cause.
        static TICK: spin::Once<crate::workqueue::DelayedWork> = spin::Once::new();
        let w = TICK.call_once(|| crate::workqueue::DelayedWork::new("wifi-sim", || { super::irq_wake(); TICK.get().unwrap().queue(10); }));
        w.queue(0);
        Ok(())
    }
    fn tune(&mut self, channel: Channel) { self.channel = channel; }
    fn link(&mut self, _link: Option<&Link>) {}
    fn stop(&mut self) {}
    fn room(&mut self) -> bool { true }
    fn send(&mut self, f: TxFrame) {
        let mut ap = self.ap.lock();
        if ap.channel != self.channel { return; }
        ap.rx(now_ms(), &f.data);
        for e in core::mem::take(&mut ap.lan) { if let Some(r) = answer(&e) { ap.send_eth(&r); } }
        drop(ap);
        super::irq_wake();
    }
    fn poll(&mut self, rx: &mut Vec<RxFrame>) {
        let mut ap = self.ap.lock();
        ap.tick(now_ms());
        let air = core::mem::take(&mut ap.air);
        if ap.channel == self.channel { rx.extend(air.into_iter().map(|data| RxFrame { data, channel: self.channel, signal: -42 })); }
    }
}

/// What the network behind the access point says to an Ethernet frame.
fn answer(e: &[u8]) -> Option<Vec<u8>> {
    let mut r = e[6..12].to_vec();
    r.extend_from_slice(&HOST);
    r.extend_from_slice(&e[12..14]);
    let p = &e[14..];
    match e[12..14] {
        [8, 6] if p.len() >= 28 && p[7] == 1 && p[24..28] == HOST_IP => {
            r.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]);
            r.extend_from_slice(&HOST);
            r.extend_from_slice(&HOST_IP);
            r.extend_from_slice(&p[8..18]);
            Some(r)
        }
        [8, 0] if p.len() >= 28 && p[0] == 0x45 => {
            let len = u16::from_be_bytes([p[2], p[3]]) as usize;
            let body = p.get(20..len)?;
            let (dst, reply): ([u8; 4], Vec<u8>) = match p[9] {
                1 if body[0] == 8 && p[16..20] == HOST_IP => {
                    let mut b = body.to_vec();
                    b[0] = 0;
                    b[2..4].fill(0);
                    let c = checksum(&[&b]);
                    b[2..4].copy_from_slice(&c.to_be_bytes());
                    (p[12..16].try_into().unwrap(), b)
                }
                17 if body[2..4] == [0, 67] => ([255; 4], dhcp_reply(body.get(8..)?)?),
                _ => return None,
            };
            let mut ip = alloc::vec![0x45, 0, 0, 0, 0, 0, 0, 0, 64, p[9], 0, 0];
            ip[2..4].copy_from_slice(&((20 + reply.len()) as u16).to_be_bytes());
            ip.extend_from_slice(&HOST_IP);
            ip.extend_from_slice(&dst);
            let c = checksum(&[&ip]);
            ip[10..12].copy_from_slice(&c.to_be_bytes());
            r.extend_from_slice(&ip);
            r.extend_from_slice(&reply);
            Some(r)
        }
        _ => None,
    }
}

/// UDP header and DHCP offer or acknowledgement for a request.
fn dhcp_reply(q: &[u8]) -> Option<Vec<u8>> {
    let kind = { let mut o = q.get(240..)?; loop { match o { [53, 1, k, ..] => break *k, [0, rest @ ..] => o = rest, [_, n, rest @ ..] => o = rest.get(*n as usize..)?, _ => return None } } };
    let mut b = alloc::vec![0u8; 240];
    b[..4].copy_from_slice(&[2, 1, 6, 0]);
    b[4..8].copy_from_slice(&q[4..8]);
    b[16..20].copy_from_slice(&LEASE_IP);
    b[28..44].copy_from_slice(&q[28..44]);
    b[236..240].copy_from_slice(&[99, 130, 83, 99]);
    b.extend_from_slice(&[53, 1, if kind == 1 { 2 } else { 5 }, 54, 4]);
    b.extend_from_slice(&HOST_IP);
    b.extend_from_slice(&[1, 4, 255, 255, 255, 0, 3, 4]);
    b.extend_from_slice(&HOST_IP);
    b.extend_from_slice(&[51, 4, 0, 0, 14, 16, 255]);
    let mut u = Vec::new();
    for v in [dhcp::SERVER_PORT, dhcp::CLIENT_PORT, 8 + b.len() as u16, 0] { u.extend_from_slice(&v.to_be_bytes()); }
    u.extend_from_slice(&b);
    Some(u)
}
