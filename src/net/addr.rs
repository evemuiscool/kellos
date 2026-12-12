//! Addresses. The stack keeps every IP address as 16 bytes: IPv6 as is, IPv4 as an
//! IPv4-mapped IPv6 address (::ffff:a.b.c.d), like a dual-stack Linux socket sees it.
//! One socket table, one route table and one neighbour cache then serve both families.
use alloc::format;
use alloc::string::String;

/// An IPv4 address.
pub type Ip = [u8; 4];
/// An IPv6 address.
pub type Ip6 = [u8; 16];
/// An address of either family (IPv4 mapped).
pub type Addr = [u8; 16];

pub const AF_UNSPEC: u16 = 0;
pub const AF_UNIX: u16 = 1;
pub const AF_INET: u16 = 2;
pub const AF_INET6: u16 = 10;
pub const AF_NETLINK: u16 = 16;
pub const AF_PACKET: u16 = 17;

pub const PROTO_HOPOPTS: u8 = 0;
pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;
pub const PROTO_ROUTING: u8 = 43;
pub const PROTO_FRAGMENT: u8 = 44;
pub const PROTO_ICMPV6: u8 = 58;
pub const PROTO_NONE: u8 = 59;
pub const PROTO_DSTOPTS: u8 = 60;
pub const PROTO_RAW: u8 = 255;

pub const ETH_P_IP: u16 = 0x0800;
pub const ETH_P_ARP: u16 = 0x0806;
pub const ETH_P_IPV6: u16 = 0x86DD;
pub const ETH_P_ALL: u16 = 0x0003;

/// :: (any IPv6 address).
pub const ANY6: Addr = [0; 16];
/// ::ffff:0.0.0.0 (any IPv4 address).
pub const ANY4: Addr = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 0];
pub const LOOPBACK6: Addr = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

pub fn mapped(ip: Ip) -> Addr {
    let mut a = ANY4;
    a[12..].copy_from_slice(&ip);
    a
}

/// The IPv4 address inside an IPv4-mapped address.
pub fn v4(a: &Addr) -> Option<Ip> {
    (a[..10] == [0; 10] && a[10] == 0xff && a[11] == 0xff).then(|| [a[12], a[13], a[14], a[15]])
}

pub fn is_v4(a: &Addr) -> bool { v4(a).is_some() }
/// 0.0.0.0 or ::.
pub fn is_any(a: &Addr) -> bool { *a == ANY6 || *a == ANY4 }
pub fn is_multicast(a: &Addr) -> bool {
    match v4(a) { Some(ip) => ip[0] >> 4 == 14, None => a[0] == 0xff }
}
pub fn is_link_local6(a: &Addr) -> bool { a[0] == 0xfe && a[1] & 0xc0 == 0x80 }
pub fn is_loopback(a: &Addr) -> bool {
    match v4(a) { Some(ip) => ip[0] == 127, None => *a == LOOPBACK6 }
}

/// Do `a` and `b` agree in their first `plen` bits?
pub fn prefix_eq(a: &Addr, b: &Addr, plen: u8) -> bool {
    let plen = plen.min(128) as usize;
    let (bytes, bits) = (plen / 8, plen % 8);
    if a[..bytes] != b[..bytes] { return false; }
    bits == 0 || (a[bytes] ^ b[bytes]) >> (8 - bits) == 0
}

/// `a` with all but the first `plen` bits cleared.
pub fn mask(a: &Addr, plen: u8) -> Addr {
    let mut out = [0u8; 16];
    for i in 0..16 {
        let keep = (plen as i32 - 8 * i as i32).clamp(0, 8);
        out[i] = if keep == 0 { 0 } else { a[i] & (0xffu16 << (8 - keep)) as u8 };
    }
    out
}

pub fn v4_mask(plen: u8) -> Ip { (if plen == 0 { 0 } else { u32::MAX << (32 - plen.min(32)) }).to_be_bytes() }
pub fn v4_plen(mask: Ip) -> u8 { u32::from_be_bytes(mask).count_ones() as u8 }

pub fn fmt_ip(ip: Ip) -> String { format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]) }

pub fn fmt_mac(m: [u8; 6]) -> String {
    format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
}

/// IPv6 text form (RFC 5952: longest run of zero groups as ::, lowercase hex).
pub fn fmt_ip6(a: &Ip6) -> String {
    let g: [u16; 8] = core::array::from_fn(|i| u16::from_be_bytes([a[2 * i], a[2 * i + 1]]));
    let (mut best, mut best_len, mut i) = (8, 0, 0);
    while i < 8 {
        if g[i] == 0 {
            let start = i;
            while i < 8 && g[i] == 0 { i += 1; }
            if i - start > best_len && i - start > 1 { best = start; best_len = i - start; }
        } else { i += 1; }
    }
    let mut s = String::new();
    let mut i = 0;
    while i < 8 {
        if i == best {
            s.push_str("::");
            i += best_len;
            continue;
        }
        if !s.is_empty() && !s.ends_with(':') { s.push(':'); }
        s.push_str(&format!("{:x}", g[i]));
        i += 1;
    }
    s
}

/// Either family, as text.
pub fn fmt_addr(a: &Addr) -> String { match v4(a) { Some(ip) => fmt_ip(ip), None => fmt_ip6(a) } }

/// Internet checksum (RFC 1071) over several chunks, as if concatenated.
pub fn checksum(chunks: &[&[u8]]) -> u16 {
    let mut sum: u64 = 0;
    let mut odd: Option<u8> = None;
    for c in chunks {
        let mut c: &[u8] = c;
        if let Some(hi) = odd.take() {
            if c.is_empty() { odd = Some(hi); continue; }
            sum += (hi as u64) << 8 | c[0] as u64;
            c = &c[1..];
        }
        let mut words = c.chunks_exact(2);
        for w in &mut words { sum += (w[0] as u64) << 8 | w[1] as u64; }
        if let [b] = words.remainder() { odd = Some(*b); }
    }
    if let Some(hi) = odd { sum += (hi as u64) << 8; }
    while sum >> 16 != 0 { sum = (sum & 0xFFFF) + (sum >> 16); }
    !(sum as u16)
}

/// Checksum of a TCP/UDP/ICMPv6 segment with its pseudo-header (IPv4 or IPv6 by the
/// addresses). Over a segment whose checksum field holds the right value, it is 0.
pub fn l4_checksum(src: &Addr, dst: &Addr, proto: u8, seg: &[u8]) -> u16 {
    match (v4(src), v4(dst)) {
        (Some(s), Some(d)) => checksum(&[&s, &d, &[0, proto], &(seg.len() as u16).to_be_bytes(), seg]),
        _ => checksum(&[src, dst, &(seg.len() as u32).to_be_bytes(), &[0, 0, 0, proto], seg]),
    }
}

pub fn be16(b: &[u8], o: usize) -> u16 { u16::from_be_bytes([b[o], b[o + 1]]) }
pub fn be32(b: &[u8], o: usize) -> u32 { u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

/// Ethernet multicast MAC for a multicast IP address.
pub fn multicast_mac(a: &Addr) -> [u8; 6] {
    match v4(a) {
        Some(ip) => [0x01, 0x00, 0x5e, ip[1] & 0x7f, ip[2], ip[3]],
        None => [0x33, 0x33, a[12], a[13], a[14], a[15]],
    }
}

/// Solicited-node multicast address of an IPv6 address (ff02::1:ffXX:XXXX).
pub fn solicited_node(a: &Ip6) -> Ip6 {
    let mut m = [0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0, 0, 0];
    m[13..].copy_from_slice(&a[13..]);
    m
}

pub const ALL_NODES6: Ip6 = [0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
pub const ALL_ROUTERS6: Ip6 = [0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
pub const MLDV2_ROUTERS6: Ip6 = [0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x16];

/// Modified EUI-64 interface identifier from a MAC (RFC 4291 appendix A).
pub fn eui64(mac: [u8; 6]) -> [u8; 8] { [mac[0] ^ 2, mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5]] }

#[test_case]
fn addresses_format_and_match() {
    assert_eq!(fmt_ip6(&[0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0x50, 0x54, 0, 0xff, 0xfe, 0x12, 0x34, 0x56]), "fe80::5054:ff:fe12:3456");
    assert_eq!(fmt_ip6(&LOOPBACK6), "::1");
    assert_eq!(fmt_ip6(&ANY6), "::");
    assert_eq!(fmt_ip6(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1]), "2001:db8::1:0:0:1");
    assert_eq!(fmt_addr(&mapped([10, 0, 2, 15])), "10.0.2.15");
    assert!(prefix_eq(&mapped([10, 0, 2, 15]), &mapped([10, 0, 2, 0]), 96 + 24));
    assert!(!prefix_eq(&mapped([10, 0, 3, 15]), &mapped([10, 0, 2, 0]), 96 + 24));
    assert!(prefix_eq(&mapped([10, 0, 2, 15]), &mapped([10, 0, 2, 0]), 96 + 31) == false);
    assert_eq!(mask(&mapped([10, 0, 2, 15]), 96 + 24), mapped([10, 0, 2, 0]));
    assert_eq!(v4_mask(24), [255, 255, 255, 0]);
    assert_eq!(v4_plen([255, 255, 240, 0]), 20);
    // RFC 1071 section 3 example.
    assert_eq!(checksum(&[&[0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7]]), 0x220d);
    assert_eq!(checksum(&[&[0x00, 0x01, 0xf2], &[0x03, 0xf4, 0xf5], &[], &[0xf6, 0xf7]]), 0x220d);
}
