//! nl80211, the generic netlink family Linux WiFi tools (iw, wpa_supplicant) and
//! syzkaller configure radios with, for the commands our stack has an answer to:
//! wiphys and interfaces (GET_WIPHY, GET_INTERFACE, SET_INTERFACE between station and
//! ad-hoc), scanning (TRIGGER_SCAN, GET_SCAN, the "scan" multicast group), joining open
//! networks (CONNECT, DISCONNECT) and ad-hoc networks (JOIN_IBSS, LEAVE_IBSS). Others
//! answer EOPNOTSUPP. One interface per radio: NEW_INTERFACE and DEL_INTERFACE are
//! refused. Protected networks are joined through /dev/wifiN (the station does the WPA2
//! handshake itself, with the password).
//!
//! The checks come in Linux's order: find the device (EINVAL with nothing naming one,
//! ENODEV if there's none), the capability (EPERM), the interface being up (ENETDOWN),
//! then the command's own.
use super::frame::{Channel, Mac, IE_RATES, IE_RSN, IE_SSID};
use super::{devs, ibss, Dev, IFTYPE_ADHOC, IFTYPE_STATION};
use crate::net::genetlink::{notify, Req, GRP_NL80211_SCAN, NL80211_ID};
use crate::net::netlink::Msg;
use crate::syscall::errno::*;
use alloc::sync::Arc;
use alloc::vec::Vec;

const CMD_GET_WIPHY: u8 = 1;
const CMD_NEW_WIPHY: u8 = 3;
const CMD_GET_INTERFACE: u8 = 5;
const CMD_SET_INTERFACE: u8 = 6;
const CMD_NEW_INTERFACE: u8 = 7;
const CMD_GET_REG: u8 = 31;
const CMD_GET_SCAN: u8 = 32;
const CMD_TRIGGER_SCAN: u8 = 33;
const CMD_NEW_SCAN_RESULTS: u8 = 34;
const CMD_JOIN_IBSS: u8 = 43;
const CMD_LEAVE_IBSS: u8 = 44;
const CMD_CONNECT: u8 = 46;
const CMD_DISCONNECT: u8 = 48;
const CMD_GET_PROTOCOL_FEATURES: u8 = 95;
pub const CMDS: &[u8] = &[
    CMD_GET_WIPHY, CMD_GET_INTERFACE, CMD_SET_INTERFACE, CMD_GET_REG, CMD_GET_SCAN, CMD_TRIGGER_SCAN,
    CMD_JOIN_IBSS, CMD_LEAVE_IBSS, CMD_CONNECT, CMD_DISCONNECT, CMD_GET_PROTOCOL_FEATURES,
];

const ATTR_WIPHY: u16 = 1;
const ATTR_WIPHY_NAME: u16 = 2;
const ATTR_IFINDEX: u16 = 3;
const ATTR_IFNAME: u16 = 4;
const ATTR_IFTYPE: u16 = 5;
const ATTR_MAC: u16 = 6;
const ATTR_BEACON_INTERVAL: u16 = 12;
const ATTR_WIPHY_BANDS: u16 = 22;
const ATTR_SUPPORTED_IFTYPES: u16 = 32;
const ATTR_REG_ALPHA2: u16 = 33;
const ATTR_WIPHY_FREQ: u16 = 38;
const ATTR_MAX_NUM_SCAN_SSIDS: u16 = 43;
const ATTR_GENERATION: u16 = 46;
const ATTR_BSS: u16 = 47;
const ATTR_SUPPORTED_COMMANDS: u16 = 50;
const ATTR_SSID: u16 = 52;
const ATTR_MAX_SCAN_IE_LEN: u16 = 56;
const ATTR_CIPHER_SUITES: u16 = 57;
const ATTR_4ADDR: u16 = 83;
const ATTR_WDEV: u16 = 153;
const ATTR_PROTOCOL_FEATURES: u16 = 173;

const BAND_ATTR_FREQS: u16 = 1;
const BAND_ATTR_RATES: u16 = 2;
const FREQ_ATTR_FREQ: u16 = 1;
const FREQ_ATTR_MAX_TX_POWER: u16 = 6;
const BITRATE_ATTR_RATE: u16 = 1;

const BSS_BSSID: u16 = 1;
const BSS_FREQUENCY: u16 = 2;
const BSS_TSF: u16 = 3;
const BSS_BEACON_INTERVAL: u16 = 4;
const BSS_CAPABILITY: u16 = 5;
const BSS_INFORMATION_ELEMENTS: u16 = 6;
const BSS_SIGNAL_MBM: u16 = 7;
const BSS_STATUS: u16 = 9;
const BSS_SEEN_MS_AGO: u16 = 10;
const BSS_STATUS_ASSOCIATED: u32 = 1;

const ENOLINK: i64 = 67;
/// WLAN_CIPHER_SUITE_CCMP.
const CIPHER_CCMP: u32 = 0x000F_AC04;

/// The channel at `mhz`, if radios here can use it.
pub fn channel_of(mhz: u32) -> Option<Channel> {
    match mhz {
        2484 => Some(Channel(14)),
        2412..=2472 if (mhz - 2407) % 5 == 0 => Some(Channel(((mhz - 2407) / 5) as u8)),
        5000..=5900 if mhz % 5 == 0 => {
            let n = ((mhz - 5000) / 5) as u8;
            Channel::GHZ5.contains(&n).then_some(Channel(n))
        }
        _ => None,
    }
}

fn wdev_id(d: &Dev) -> u64 { (d.phy as u64) << 32 | 1 }

/// The radios of the requester's network namespace.
fn radios(r: &Req) -> impl Iterator<Item = Arc<Dev>> {
    let ino = crate::net::ns::ino(r.ns);
    devs().into_iter().filter(move |d| d.ns_ino == ino)
}
fn by_ifindex(r: &Req, i: u32) -> Option<Arc<Dev>> { radios(r).find(|d| d.ifindex == i) }
fn by_phy(r: &Req, p: u32) -> Option<Arc<Dev>> { radios(r).find(|d| d.phy == p) }

/// The radio a request names by interface, wiphy or wireless device.
fn find(r: &Req) -> Result<Arc<Dev>, i64> {
    if let Some(i) = r.u32(ATTR_IFINDEX) { return by_ifindex(r, i).ok_or(ENODEV); }
    if let Some(w) = r.get(ATTR_WDEV).filter(|v| v.len() == 8) {
        let w = u64::from_ne_bytes(w.try_into().unwrap());
        return by_phy(r, (w >> 32) as u32).filter(|d| wdev_id(d) == w).ok_or(ENODEV);
    }
    if let Some(p) = r.u32(ATTR_WIPHY) { return by_phy(r, p).ok_or(ENODEV); }
    Err(EINVAL)
}

/// The interface a request names (ENODEV for one that isn't a radio's).
fn find_netdev(r: &Req) -> Result<Arc<Dev>, i64> {
    if let Some(i) = r.u32(ATTR_IFINDEX) { return by_ifindex(r, i).ok_or(ENODEV); }
    if r.has(ATTR_WDEV) { return find(r); }
    Err(EINVAL)
}

fn admin(r: &Req) -> Result<(), i64> {
    if crate::net::ns::capable(r.ns, crate::cred::CAP_NET_ADMIN) { Ok(()) } else { Err(EPERM) }
}

/// For the commands that need the interface up.
fn up(d: &Dev) -> Result<(), i64> { if d.is_up() { Ok(()) } else { Err(ENETDOWN) } }

pub fn request(r: &Req, out: &mut Vec<Vec<u8>>) -> Result<(), i64> {
    match r.cmd {
        CMD_GET_WIPHY if r.dump() => {
            for d in radios(r) { out.push(wiphy_msg(r, &d, true)); }
            out.push(r.done());
            Ok(())
        }
        CMD_GET_WIPHY => { let d = find(r)?; out.push(wiphy_msg(r, &d, false)); Ok(()) }
        CMD_GET_INTERFACE if r.dump() => {
            // Optionally of one wiphy.
            let only = r.u32(ATTR_WIPHY);
            for d in radios(r).filter(|d| only.is_none_or(|p| p == d.phy)) {
                let mut m = r.reply(CMD_NEW_INTERFACE, true);
                interface(&mut m, &d);
                out.push(m.done());
            }
            out.push(r.done());
            Ok(())
        }
        CMD_GET_INTERFACE => {
            let d = find_netdev(r)?;
            let mut m = r.reply(CMD_NEW_INTERFACE, false);
            interface(&mut m, &d);
            out.push(m.done());
            Ok(())
        }
        CMD_SET_INTERFACE => {
            let d = find_netdev(r)?;
            admin(r)?;
            if let Some(t) = r.u32(ATTR_IFTYPE) { d.set_iftype(t)?; }
            if r.get(ATTR_4ADDR).is_some_and(|v| v.first().is_some_and(|&x| x != 0)) { return Err(EOPNOTSUPP); }
            Ok(())
        }
        CMD_GET_REG => {
            let mut m = r.reply(CMD_GET_REG, false);
            m.attr(ATTR_REG_ALPHA2, b"00\0");
            out.push(m.done());
            Ok(())
        }
        CMD_GET_SCAN if r.dump() => {
            let d = find_netdev(r)?;
            let (connected, _, bssid, _) = d.link();
            let now = super::now_ms();
            for b in d.networks() {
                let mut m = r.reply(CMD_NEW_SCAN_RESULTS, true);
                m.attr_u32(ATTR_GENERATION, d.scans() as u32);
                m.attr_u32(ATTR_IFINDEX, d.ifindex);
                m.attr_u64(ATTR_WDEV, wdev_id(&d));
                let n = m.nest(ATTR_BSS);
                m.attr(BSS_BSSID, &b.bssid);
                m.attr_u32(BSS_FREQUENCY, b.channel.mhz() as u32);
                m.attr_u64(BSS_TSF, 0);
                m.attr(BSS_BEACON_INTERVAL, &b.beacon_interval.to_ne_bytes());
                m.attr(BSS_CAPABILITY, &b.caps.to_ne_bytes());
                let mut ies = Vec::new();
                super::frame::put_ie(&mut ies, IE_SSID, &b.ssid);
                if !b.rates.is_empty() { super::frame::put_ie(&mut ies, IE_RATES, &b.rates[..b.rates.len().min(8)]); }
                if !b.rsn_ie.is_empty() && b.rsn_ie.len() < 256 { super::frame::put_ie(&mut ies, IE_RSN, &b.rsn_ie); }
                m.attr(BSS_INFORMATION_ELEMENTS, &ies);
                m.attr(BSS_SIGNAL_MBM, &(b.signal as i32 * 100).to_ne_bytes());
                m.attr_u32(BSS_SEEN_MS_AGO, now.saturating_sub(b.seen) as u32);
                if connected && b.bssid == bssid { m.attr_u32(BSS_STATUS, BSS_STATUS_ASSOCIATED); }
                m.end(n);
                out.push(m.done());
            }
            out.push(r.done());
            Ok(())
        }
        CMD_TRIGGER_SCAN => {
            let d = find_netdev(r)?;
            admin(r)?;
            up(&d)?;
            if d.iftype() != IFTYPE_STATION { return Err(EOPNOTSUPP); }
            d.scan();
            notify(&d, NL80211_ID, CMD_TRIGGER_SCAN, GRP_NL80211_SCAN, |m| ids(m, &d));
            Ok(())
        }
        CMD_CONNECT => {
            let d = find_netdev(r)?;
            admin(r)?;
            up(&d)?;
            let ssid = r.get(ATTR_SSID).filter(|s| !s.is_empty() && s.len() <= 32).ok_or(EINVAL)?;
            if d.iftype() != IFTYPE_STATION { return Err(EOPNOTSUPP); }
            let (_, wanted, _, _) = d.link();
            if !wanted.is_empty() { return Err(EALREADY); }
            d.connect(super::station::Network::new(ssid, b"").map_err(|_| EINVAL)?);
            Ok(())
        }
        CMD_DISCONNECT => {
            let d = find_netdev(r)?;
            admin(r)?;
            up(&d)?;
            if d.iftype() != IFTYPE_STATION { return Err(EOPNOTSUPP); }
            let (_, wanted, _, _) = d.link();
            if wanted.is_empty() { return Err(ENOTCONN); }
            d.disconnect();
            Ok(())
        }
        CMD_JOIN_IBSS => {
            let d = find_netdev(r)?;
            admin(r)?;
            up(&d)?;
            let ssid = r.get(ATTR_SSID).filter(|s| !s.is_empty()).ok_or(EINVAL)?;
            let beacon_interval = match r.u32(ATTR_BEACON_INTERVAL) {
                Some(b) if !(10..=10_000).contains(&b) => return Err(EINVAL),
                Some(b) => b as u16,
                None => 100,
            };
            if d.iftype() != IFTYPE_ADHOC { return Err(EOPNOTSUPP); }
            let bssid: Option<Mac> = match r.get(ATTR_MAC) { Some(m) => Some(m.try_into().map_err(|_| EINVAL)?), None => None };
            if ssid.len() > 32 { return Err(EINVAL); }
            let channel = r.u32(ATTR_WIPHY_FREQ).ok_or(EINVAL).and_then(|f| channel_of(f).ok_or(EINVAL))?;
            if channel.is_5ghz() && !d.ghz5 { return Err(EINVAL); }
            d.join_ibss(ibss::Params { ssid: ssid.to_vec(), bssid, channel, beacon_interval })
        }
        CMD_LEAVE_IBSS => {
            let d = find_netdev(r)?;
            admin(r)?;
            up(&d)?;
            match d.leave_ibss() { Err(ENOTCONN) => Err(ENOLINK), x => x }
        }
        CMD_GET_PROTOCOL_FEATURES => {
            let mut m = r.reply(CMD_GET_PROTOCOL_FEATURES, false);
            m.attr_u32(ATTR_PROTOCOL_FEATURES, 0);
            out.push(m.done());
            Ok(())
        }
        _ => Err(EOPNOTSUPP),
    }
}

fn ids(m: &mut Msg, d: &Dev) {
    m.attr_u32(ATTR_WIPHY, d.phy);
    m.attr_u32(ATTR_IFINDEX, d.ifindex);
    m.attr_u64(ATTR_WDEV, wdev_id(d));
}

fn interface(m: &mut Msg, d: &Dev) {
    m.attr_u32(ATTR_IFINDEX, d.ifindex);
    m.attr_str(ATTR_IFNAME, &d.ifname());
    m.attr_u32(ATTR_IFTYPE, d.iftype());
    m.attr_u32(ATTR_WIPHY, d.phy);
    m.attr_u64(ATTR_WDEV, wdev_id(d));
    m.attr(ATTR_MAC, &d.mac);
    m.attr_u32(ATTR_GENERATION, 0);
    m.attr(ATTR_4ADDR, &[0]);
    let (ssid, channel) = match d.ibss() {
        Some(p) => (p.ssid, p.channel.0 as u32),
        None => { let (ready, ssid, _, ch) = d.link(); if ready { (ssid, ch) } else { (Vec::new(), 0) } }
    };
    if !ssid.is_empty() { m.attr(ATTR_SSID, &ssid); }
    if channel != 0 { m.attr_u32(ATTR_WIPHY_FREQ, Channel(channel as u8).mhz() as u32); }
}

fn wiphy_msg(r: &Req, d: &Dev, multi: bool) -> Vec<u8> {
    let mut m = r.reply(CMD_NEW_WIPHY, multi);
    m.attr_u32(ATTR_WIPHY, d.phy);
    m.attr_str(ATTR_WIPHY_NAME, &d.phy_name);
    m.attr_u32(ATTR_GENERATION, 0);
    m.attr(ATTR_MAX_NUM_SCAN_SSIDS, &[1]);
    m.attr(ATTR_MAX_SCAN_IE_LEN, &0u16.to_ne_bytes());
    let t = m.nest(ATTR_SUPPORTED_IFTYPES);
    m.flag(IFTYPE_ADHOC as u16);
    m.flag(IFTYPE_STATION as u16);
    m.end(t);
    let bands = m.nest(ATTR_WIPHY_BANDS);
    let band = |m: &mut Msg, id: u16, chans: &[u8], rates: &[u32]| {
        let b = m.nest(id);
        let f = m.nest(BAND_ATTR_FREQS);
        for (k, &c) in chans.iter().enumerate() {
            let e = m.nest(k as u16);
            m.attr_u32(FREQ_ATTR_FREQ, Channel(c).mhz() as u32);
            m.attr_u32(FREQ_ATTR_MAX_TX_POWER, 2000);
            m.end(e);
        }
        m.end(f);
        let rs = m.nest(BAND_ATTR_RATES);
        for (k, &rate) in rates.iter().enumerate() {
            let e = m.nest(k as u16);
            m.attr_u32(BITRATE_ATTR_RATE, rate);
            m.end(e);
        }
        m.end(rs);
        m.end(b);
    };
    let ofdm = [60, 90, 120, 180, 240, 360, 480, 540];
    let mut g = Vec::from([10, 20, 55, 110]);
    g.extend_from_slice(&ofdm);
    band(&mut m, 0, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14], &g);
    if d.ghz5 { band(&mut m, 1, &Channel::GHZ5, &ofdm); }
    m.end(bands);
    let c = m.nest(ATTR_SUPPORTED_COMMANDS);
    for (k, &cmd) in [CMD_JOIN_IBSS, CMD_LEAVE_IBSS, CMD_TRIGGER_SCAN, CMD_CONNECT, CMD_DISCONNECT].iter().enumerate() {
        m.attr_u32(k as u16 + 1, cmd as u32);
    }
    m.end(c);
    m.attr(ATTR_CIPHER_SUITES, &CIPHER_CCMP.to_ne_bytes());
    m.done()
}

/// A radio's scan finished: tell the "scan" group (iw waits for this).
pub fn scan_done(d: &Dev) {
    notify(d, NL80211_ID, CMD_NEW_SCAN_RESULTS, GRP_NL80211_SCAN, |m| ids(m, d));
}
