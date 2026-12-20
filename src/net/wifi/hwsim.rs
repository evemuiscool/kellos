//! Simulated radios made from user space, through the MAC80211_HWSIM generic netlink
//! family as Linux's mac80211_hwsim has it: HWSIM_CMD_NEW_RADIO makes a radio with a
//! `wlanN` interface, HWSIM_CMD_DEL_RADIO and GET_RADIO, HWSIM_CMD_REGISTER (become the
//! medium simulator, "wmediumd") and HWSIM_CMD_FRAME (hand a radio a frame as if it
//! had been heard). syzkaller's WiFi emulation uses exactly these: it makes two radios,
//! joins them into an ad-hoc network and injects frames (its syz_80211_inject_frame).
//!
//! The air between the radios is perfect: a frame one sends is heard by every other on
//! the same channel. Unlike Linux, a registered medium simulator doesn't get the frames
//! sent instead (nothing here needs that; syzkaller registers only to be allowed to
//! inject).
//!
//! Without network namespaces, each syzkaller executor process makes the same two
//! radios again (same addresses) where Linux would make them in its own namespace: a
//! NEW_RADIO with the address of a radio there is already returns that radio instead,
//! back as it was made (a station on no network, interface down and named as at first).
use super::frame::{Channel, Mac};
use super::station::{Caps, Link, RxFrame, TxFrame};
use super::{Dev, Opts, Radio};
use crate::net::genetlink::{Req, GRP_HWSIM_CONFIG, HWSIM_ID};
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

const CMD_REGISTER: u8 = 1;
const CMD_FRAME: u8 = 2;
const CMD_TX_INFO_FRAME: u8 = 3;
const CMD_NEW_RADIO: u8 = 4;
const CMD_DEL_RADIO: u8 = 5;
const CMD_GET_RADIO: u8 = 6;
pub const CMDS: &[u8] = &[CMD_REGISTER, CMD_FRAME, CMD_TX_INFO_FRAME, CMD_NEW_RADIO, CMD_DEL_RADIO, CMD_GET_RADIO];

const ATTR_ADDR_RECEIVER: u16 = 1;
const ATTR_FRAME: u16 = 3;
const ATTR_RX_RATE: u16 = 5;
const ATTR_SIGNAL: u16 = 6;
const ATTR_CHANNELS: u16 = 9;
const ATTR_RADIO_ID: u16 = 10;
const ATTR_REG_CUSTOM_REG: u16 = 12;
const ATTR_SUPPORT_P2P_DEVICE: u16 = 14;
const ATTR_USE_CHANCTX: u16 = 15;
const ATTR_DESTROY_RADIO_ON_CLOSE: u16 = 16;
const ATTR_RADIO_NAME: u16 = 17;
const ATTR_FREQ: u16 = 19;
const ATTR_PERM_ADDR: u16 = 22;

/// The most radios at once (each has a thread).
const MAX_RADIOS: usize = 32;
/// Frames waiting for a radio's thread, at most.
const INBOX: usize = 256;
/// IEEE80211_MAX_DATA_LEN.
const MAX_FRAME: usize = 2304;
/// Linux's CFG80211_MAX_NUM_DIFFERENT_CHANNELS.
const MAX_CHANNELS: u32 = 2;
/// Linux's custom regulatory domains for hwsim.
const CUSTOM_REGS: u32 = 3;

/// A simulated radio's antenna.
struct Air {
    id: u32,
    mac: Mac,
    /// Tuned to (0: switched off).
    channel: AtomicU8,
    inbox: SpinLockNoIrq<VecDeque<RxFrame>>,
    channels: u32,
    p2p: bool,
    chanctx: bool,
    /// Goes away when this socket is closed (HWSIM_ATTR_DESTROY_RADIO_ON_CLOSE).
    owner: Option<u32>,
}

static AIRS: SpinLockNoIrq<Vec<Arc<Air>>> = SpinLockNoIrq::new(Vec::new());
static NEXT_ID: AtomicU32 = AtomicU32::new(0);
/// The socket registered as the medium simulator (0: none).
static WMEDIUMD: AtomicU32 = AtomicU32::new(0);

impl Air {
    fn hear(&self, data: Vec<u8>, channel: Channel, signal: i8) {
        let mut q = self.inbox.lock();
        if q.len() < INBOX { q.push_back(RxFrame { data, channel, signal }); }
    }
}

struct Hwsim { air: Arc<Air> }

impl Radio for Hwsim {
    fn name(&self) -> String { String::from("mac80211_hwsim") }
    fn caps(&self) -> Caps { Caps { mac: self.air.mac, ghz5: true, ht: None } }
    fn start(&mut self) -> Result<(), String> { Ok(()) }
    fn tune(&mut self, c: Channel) { self.air.channel.store(c.0, Ordering::Relaxed); }
    fn link(&mut self, _link: Option<&Link>) {}
    fn room(&mut self) -> bool { true }
    fn send(&mut self, f: TxFrame) {
        let ch = self.air.channel.load(Ordering::Relaxed);
        if ch == 0 { return; }
        let others: Vec<Arc<Air>> = AIRS.lock().iter().filter(|a| a.id != self.air.id && a.channel.load(Ordering::Relaxed) == ch).cloned().collect();
        for a in &others { a.hear(f.data.clone(), Channel(ch), -50); }
        if !others.is_empty() { super::irq_wake(); }
    }
    fn poll(&mut self, rx: &mut Vec<RxFrame>) { rx.extend(self.air.inbox.lock().drain(..)); }
    fn stop(&mut self) {
        self.air.channel.store(0, Ordering::Relaxed);
        self.air.inbox.lock().clear();
    }
}

fn dev_of(id: u32) -> Option<Arc<Dev>> { super::devs().into_iter().find(|d| d.hwsim == Some(id)) }

fn admin() -> Result<(), i64> {
    if crate::cred::capable(crate::cred::CAP_NET_ADMIN) { Ok(()) } else { Err(EPERM) }
}

pub fn request(r: &Req, out: &mut Vec<Vec<u8>>) -> Result<(), i64> {
    match r.cmd {
        CMD_REGISTER => {
            admin()?;
            if WMEDIUMD.compare_exchange(0, r.sock, Ordering::AcqRel, Ordering::Acquire).is_err() { return Err(EBUSY); }
            Ok(())
        }
        CMD_FRAME => frame(r),
        // We never hand the medium simulator frames, so there is never one to report on.
        CMD_TX_INFO_FRAME => Err(EINVAL),
        CMD_NEW_RADIO => new_radio(r),
        CMD_DEL_RADIO => {
            admin()?;
            let name = r.get(ATTR_RADIO_NAME).map(name_of);
            let dev = match (r.u32(ATTR_RADIO_ID), name) {
                (Some(id), _) => dev_of(id),
                (None, Some(n)) => super::devs().into_iter().find(|d| d.hwsim.is_some() && d.phy_name == n),
                (None, None) => return Err(EINVAL),
            };
            let dev = dev.ok_or(ENODEV)?;
            del_radio(&dev);
            Ok(())
        }
        CMD_GET_RADIO if r.dump() => {
            for a in AIRS.lock().clone() { if let Some(d) = dev_of(a.id) { out.push(radio_msg(r, &a, &d, true)); } }
            out.push(r.done());
            Ok(())
        }
        CMD_GET_RADIO => {
            let id = r.u32(ATTR_RADIO_ID).ok_or(EINVAL)?;
            let a = AIRS.lock().iter().find(|a| a.id == id).cloned().ok_or(ENODEV)?;
            let d = dev_of(id).ok_or(ENODEV)?;
            out.push(radio_msg(r, &a, &d, false));
            Ok(())
        }
        _ => Err(EOPNOTSUPP),
    }
}

/// HWSIM_ATTR_RADIO_NAME: a string without its NUL (one is taken too).
fn name_of(v: &[u8]) -> String {
    let end = v.iter().position(|&b| b == 0).unwrap_or(v.len());
    String::from_utf8_lossy(&v[..end]).into_owned()
}

fn radio_msg(r: &Req, a: &Air, d: &Dev, multi: bool) -> Vec<u8> {
    let mut m = r.reply(CMD_GET_RADIO, multi);
    m.attr_u32(ATTR_RADIO_ID, a.id);
    m.attr(ATTR_RADIO_NAME, d.phy_name.as_bytes());
    m.attr_u32(ATTR_CHANNELS, a.channels);
    if a.p2p { m.flag(ATTR_SUPPORT_P2P_DEVICE); }
    if a.chanctx { m.flag(ATTR_USE_CHANCTX); }
    if a.owner.is_some() { m.flag(ATTR_DESTROY_RADIO_ON_CLOSE); }
    m.done()
}

fn new_radio(r: &Req) -> Result<(), i64> {
    admin()?;
    let mac: Option<Mac> = match r.get(ATTR_PERM_ADDR) {
        Some(v) => {
            let m: Mac = v.try_into().map_err(|_| EINVAL)?;
            if m[0] & 1 != 0 || m == [0; 6] { return Err(EINVAL); }
            Some(m)
        }
        None => None,
    };
    let channels = r.u32(ATTR_CHANNELS).unwrap_or(1);
    if channels < 1 || channels > MAX_CHANNELS { return Err(EINVAL); }
    if r.u32(ATTR_REG_CUSTOM_REG).is_some_and(|i| i >= CUSTOM_REGS) { return Err(EINVAL); }
    // The same radio again (see the top of this file).
    if let Some(m) = mac {
        let same = AIRS.lock().iter().find(|a| a.mac == m).map(|a| a.id);
        if let Some(id) = same {
            let d = dev_of(id).ok_or(EBUSY)?;
            d.reset();
            return Ok(());
        }
    }
    let air = {
        let mut airs = AIRS.lock();
        if airs.len() >= MAX_RADIOS { return Err(ENOSPC); }
        let mut id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        // Linux's address for radio n: 02:00:00:nn:nn:00.
        let pick = |id: u32| mac.unwrap_or([0x02, 0, 0, (id >> 8) as u8, id as u8, 0]);
        while airs.iter().any(|a| a.mac == pick(id)) { id = NEXT_ID.fetch_add(1, Ordering::Relaxed); }
        let air = Arc::new(Air {
            id, mac: pick(id), channel: AtomicU8::new(0), inbox: SpinLockNoIrq::new(VecDeque::new()), channels,
            p2p: r.has(ATTR_SUPPORT_P2P_DEVICE), chanctx: r.has(ATTR_USE_CHANCTX) || channels > 1,
            owner: r.has(ATTR_DESTROY_RADIO_ON_CLOSE).then_some(r.sock),
        });
        airs.push(air.clone());
        air
    };
    let opts = Opts { up: false, dhcp: false, hwsim: Some(air.id), phy_name: r.get(ATTR_RADIO_NAME).map(name_of) };
    match super::add_radio_now(Box::new(Hwsim { air: air.clone() }), opts) {
        Ok(d) => {
            crate::serial_println!("[wifi] {}: simulated radio {} ({})", d.ifname(), air.id, crate::net::fmt_mac(air.mac));
            let id = air.id;
            let name = d.phy_name.clone();
            crate::net::genetlink::notify(HWSIM_ID, CMD_NEW_RADIO, GRP_HWSIM_CONFIG, |m| {
                m.attr_u32(ATTR_RADIO_ID, id);
                m.attr(ATTR_RADIO_NAME, name.as_bytes());
            });
            Ok(())
        }
        Err(e) => {
            AIRS.lock().retain(|a| a.id != air.id);
            Err(e)
        }
    }
}

fn del_radio(d: &Arc<Dev>) {
    let Some(id) = d.hwsim else { return };
    AIRS.lock().retain(|a| a.id != id);
    super::remove(d);
    let name = d.phy_name.clone();
    crate::net::genetlink::notify(HWSIM_ID, CMD_DEL_RADIO, GRP_HWSIM_CONFIG, |m| {
        m.attr_u32(ATTR_RADIO_ID, id);
        m.attr(ATTR_RADIO_NAME, name.as_bytes());
    });
}

/// A frame from the medium simulator for one radio, as if it had heard it.
fn frame(r: &Req) -> Result<(), i64> {
    let (Some(to), Some(f), Some(_), Some(signal)) = (r.get(ATTR_ADDR_RECEIVER), r.get(ATTR_FRAME), r.u32(ATTR_RX_RATE), r.u32(ATTR_SIGNAL)) else {
        return Err(EINVAL);
    };
    if f.len() < 24 || f.len() > MAX_FRAME { return Err(EINVAL); }
    let to: Mac = to.try_into().map_err(|_| EINVAL)?;
    if WMEDIUMD.load(Ordering::Acquire) != r.sock { return Err(EINVAL); }
    let air = AIRS.lock().iter().find(|a| a.mac == to).cloned().ok_or(EINVAL)?;
    // A radio switched off, or whose interface is down, hears nothing.
    let d = dev_of(air.id).ok_or(EINVAL)?;
    if !d.is_up() { return Err(EINVAL); }
    let channel = match r.u32(ATTR_FREQ).and_then(super::nl80211::channel_of) {
        Some(c) => c,
        None => match air.channel.load(Ordering::Relaxed) { 0 => return Err(EINVAL), c => Channel(c) },
    };
    air.hear(f.to_vec(), channel, (signal as i32).clamp(-128, 0) as i8);
    super::irq_wake();
    Ok(())
}

/// A netlink socket closed: it is no longer the medium simulator, and the radios it
/// asked to go with it go.
pub fn closed(sock: u32) {
    let _ = WMEDIUMD.compare_exchange(sock, 0, Ordering::AcqRel, Ordering::Acquire);
    let owned: Vec<u32> = AIRS.lock().iter().filter(|a| a.owner == Some(sock)).map(|a| a.id).collect();
    for id in owned { if let Some(d) = dev_of(id) { del_radio(&d); } }
}
