//! Generic netlink (NETLINK_GENERIC): the controller "nlctrl", which tells programs the
//! ids of the families by name, and the families themselves: nl80211 (WiFi
//! configuration, net/wifi/nl80211.rs) and MAC80211_HWSIM (simulated radios,
//! net/wifi/hwsim.rs).
//!
//! Requests are answered without the stack's lock (a family may sleep: start a radio,
//! wait for its thread), then the replies are queued on the socket as for rtnetlink:
//! each answer and acknowledgement in a datagram of its own, dumps packed.
use super::netlink::{self, attrs, cstr, get, get_u32, Msg, NLMSG_DONE, NLM_F_ACK, NLM_F_DUMP, NLM_F_MULTI, NLM_F_REQUEST};
use super::SockRef;
use crate::syscall::errno::*;
use alloc::vec::Vec;

pub const GENL_ID_CTRL: u16 = 0x10;
pub const NL80211_ID: u16 = 0x1b;
pub const HWSIM_ID: u16 = 0x1c;

const CTRL_CMD_NEWFAMILY: u8 = 1;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_CMD_GETPOLICY: u8 = 10;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const CTRL_ATTR_VERSION: u16 = 3;
const CTRL_ATTR_HDRSIZE: u16 = 4;
const CTRL_ATTR_MAXATTR: u16 = 5;
const CTRL_ATTR_OPS: u16 = 6;
const CTRL_ATTR_MCAST_GROUPS: u16 = 7;
const CTRL_ATTR_OP_ID: u16 = 1;
const CTRL_ATTR_OP_FLAGS: u16 = 2;
const CTRL_ATTR_MCAST_GRP_NAME: u16 = 1;
const CTRL_ATTR_MCAST_GRP_ID: u16 = 2;
/// Op flags: GENL_CMD_CAP_DO | GENL_CMD_CAP_DUMP.
const OP_DO_DUMP: u32 = 0x2 | 0x4;

/// Multicast groups (ids 1 to 32: what a socket's group mask holds).
pub const GRP_NLCTRL_NOTIFY: u32 = 16;
pub const GRP_NL80211_CONFIG: u32 = 17;
pub const GRP_NL80211_SCAN: u32 = 18;
pub const GRP_NL80211_REGULATORY: u32 = 19;
pub const GRP_NL80211_MLME: u32 = 20;
pub const GRP_NL80211_VENDOR: u32 = 21;
pub const GRP_NL80211_NAN: u32 = 22;
pub const GRP_NL80211_TESTMODE: u32 = 23;
pub const GRP_HWSIM_CONFIG: u32 = 24;

struct Family {
    id: u16,
    name: &'static str,
    version: u32,
    maxattr: u32,
    cmds: &'static [u8],
    groups: &'static [(&'static str, u32)],
    handle: fn(&Req, &mut Vec<Vec<u8>>) -> Result<(), i64>,
}

static FAMILIES: [Family; 3] = [
    Family { id: GENL_ID_CTRL, name: "nlctrl", version: 2, maxattr: 10, cmds: &[CTRL_CMD_GETFAMILY], groups: &[("notify", GRP_NLCTRL_NOTIFY)], handle: ctrl },
    Family {
        id: NL80211_ID, name: "nl80211", version: 1, maxattr: 330, cmds: crate::net::wifi::nl80211::CMDS,
        groups: &[("config", GRP_NL80211_CONFIG), ("scan", GRP_NL80211_SCAN), ("regulatory", GRP_NL80211_REGULATORY), ("mlme", GRP_NL80211_MLME),
            ("vendor", GRP_NL80211_VENDOR), ("nan", GRP_NL80211_NAN), ("testmode", GRP_NL80211_TESTMODE)],
        handle: crate::net::wifi::nl80211::request,
    },
    Family { id: HWSIM_ID, name: "MAC80211_HWSIM", version: 1, maxattr: 30, cmds: crate::net::wifi::hwsim::CMDS, groups: &[("config", GRP_HWSIM_CONFIG)], handle: crate::net::wifi::hwsim::request },
];

/// WiFi radios stay in the initial network namespace: elsewhere there is only nlctrl.
fn families(initial: bool) -> &'static [Family] { if initial { &FAMILIES } else { &FAMILIES[..1] } }

/// One request to a family.
pub struct Req<'a> {
    pub cmd: u8,
    pub flags: u16,
    pub seq: u32,
    /// The requester's port id.
    pub pid: u32,
    /// The requester's socket.
    pub sock: u32,
    /// It is in the initial network namespace.
    initial: bool,
    pub attrs: Vec<(u16, &'a [u8])>,
    family: u16,
}

impl Req<'_> {
    pub fn dump(&self) -> bool { self.flags & NLM_F_DUMP == NLM_F_DUMP }
    /// A reply (or, `multi`, part of a dump) with the family's header.
    pub fn reply(&self, cmd: u8, multi: bool) -> Msg {
        let mut m = Msg::new(self.family, if multi { NLM_F_MULTI } else { 0 }, self.seq, self.pid);
        m.put(&[cmd, 1, 0, 0]);
        m
    }
    pub fn done(&self) -> Vec<u8> { netlink::done_msg(self.seq, self.pid) }
    pub fn get(&self, t: u16) -> Option<&[u8]> { get(&self.attrs, t) }
    pub fn u32(&self, t: u16) -> Option<u32> { get_u32(&self.attrs, t) }
    pub fn has(&self, t: u16) -> bool { self.get(t).is_some() }
}

/// A notification to a family's multicast group: a message with the family's header.
pub fn notify(family: u16, cmd: u8, group: u32, fill: impl FnOnce(&mut Msg)) {
    let mut m = Msg::new(family, 0, 0, 0);
    m.put(&[cmd, 1, 0, 0]);
    fill(&mut m);
    let msg = m.done();
    let _ = super::with(|n| { netlink::multicast(n, netlink::NETLINK_GENERIC, group, msg); Ok(()) });
}

/// Handle a datagram a NETLINK_GENERIC socket sent. Called without the stack's lock.
pub fn request(s: &SockRef, data: &[u8]) {
    let sock = s.id;
    let Ok(Some(pid)) = s.with(|n| Ok(netlink::autobind(n, sock))) else { return };
    let mut replies = Vec::new();
    for (ty, flags, seq, m) in netlink::messages(data) {
        if flags & NLM_F_REQUEST == 0 || ty < GENL_ID_CTRL { continue; }
        let before = replies.len();
        let r = match families(s.ns.is_none()).iter().find(|f| f.id == ty) {
            None => Err(ENOENT),
            Some(_) if m.len() < 20 => Err(EINVAL),
            Some(f) => {
                let req = Req { cmd: m[16], flags, seq, pid, sock, initial: s.ns.is_none(), attrs: attrs(&m[20..]), family: f.id };
                (f.handle)(&req, &mut replies)
            }
        };
        match r {
            Err(e) => replies.push(netlink::ack(m, seq, pid, e)),
            // A dump answers with its messages and NLMSG_DONE, no acknowledgement.
            Ok(()) if flags & NLM_F_ACK != 0 && !replies[before..].last().is_some_and(|r| u16::from_ne_bytes([r[4], r[5]]) == NLMSG_DONE) => {
                replies.push(netlink::ack(m, seq, pid, 0))
            }
            Ok(()) => {}
        }
    }
    let _ = s.with(|n| { netlink::send_replies(n, sock, replies); Ok(()) });
}

/// A socket closed: families that remember sockets forget it.
pub fn closed(sock: u32) { crate::net::wifi::hwsim::closed(sock); }

fn family_msg(r: &Req, f: &Family, multi: bool) -> Vec<u8> {
    let mut m = r.reply(CTRL_CMD_NEWFAMILY, multi);
    m.attr_str(CTRL_ATTR_FAMILY_NAME, f.name);
    m.attr(CTRL_ATTR_FAMILY_ID, &f.id.to_ne_bytes());
    m.attr_u32(CTRL_ATTR_VERSION, f.version);
    m.attr_u32(CTRL_ATTR_HDRSIZE, 0);
    m.attr_u32(CTRL_ATTR_MAXATTR, f.maxattr);
    let ops = m.nest(CTRL_ATTR_OPS);
    for (k, &c) in f.cmds.iter().enumerate() {
        let o = m.nest(k as u16 + 1);
        m.attr_u32(CTRL_ATTR_OP_ID, c as u32);
        m.attr_u32(CTRL_ATTR_OP_FLAGS, OP_DO_DUMP);
        m.end(o);
    }
    m.end(ops);
    if !f.groups.is_empty() {
        let gs = m.nest(CTRL_ATTR_MCAST_GROUPS);
        for (k, (name, id)) in f.groups.iter().enumerate() {
            let g = m.nest(k as u16 + 1);
            m.attr_str(CTRL_ATTR_MCAST_GRP_NAME, name);
            m.attr_u32(CTRL_ATTR_MCAST_GRP_ID, *id);
            m.end(g);
        }
        m.end(gs);
    }
    m.done()
}

/// nlctrl: which families there are.
fn ctrl(r: &Req, out: &mut Vec<Vec<u8>>) -> Result<(), i64> {
    match r.cmd {
        CTRL_CMD_GETFAMILY if r.dump() => {
            for f in families(r.initial) { out.push(family_msg(r, f, true)); }
            out.push(r.done());
            Ok(())
        }
        CTRL_CMD_GETFAMILY => {
            let by_id = r.get(CTRL_ATTR_FAMILY_ID).filter(|v| v.len() >= 2).map(|v| u16::from_ne_bytes([v[0], v[1]]));
            let by_name = r.get(CTRL_ATTR_FAMILY_NAME).map(cstr);
            let f = match (by_id, by_name) {
                (Some(id), _) => families(r.initial).iter().find(|f| f.id == id),
                (None, Some(n)) => families(r.initial).iter().find(|f| f.name == n),
                (None, None) => return Err(EINVAL),
            };
            out.push(family_msg(r, f.ok_or(ENOENT)?, false));
            Ok(())
        }
        CTRL_CMD_GETPOLICY => Err(EOPNOTSUPP),
        _ => Err(EOPNOTSUPP),
    }
}
