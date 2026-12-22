//! /proc/net/*: the files `netstat`, `route`, `ifconfig`, `arp` and other tools read,
//! in Linux's formats, plus `stack` (a kellos overview: interfaces, DHCP leases,
//! routes, neighbours, sockets).
use super::addr::*;
use super::iface::{Dad, LO};
use super::socket::Kind;
use super::ns::{self, Ns};
use super::{with, Net};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

pub const FILES: &[&str] = &["arp", "dev", "if_inet6", "ipv6_route", "netstat", "packet", "raw", "raw6", "route", "snmp", "sockstat", "stack", "tcp", "tcp6", "udp", "udp6", "unix"];

/// File `name` for network namespace `ns`.
pub fn generate(ns: &Ns, name: &str) -> Vec<u8> {
    if name == "unix" { return super::unix::proc_net_unix(ns::ino(ns)); }
    ns::with(ns, |n| Ok(file(n, name))).unwrap_or_else(|_| String::from(if name == "stack" { "no network interface\n" } else { "" })).into_bytes()
}

fn file(n: &Net, name: &str) -> String {
    match name {
        "dev" => dev(n),
        "route" => route(n),
        "ipv6_route" => ipv6_route(n),
        "if_inet6" => if_inet6(n),
        "arp" => arp(n),
        "tcp" => inet(n, true, false),
        "tcp6" => inet(n, true, true),
        "udp" => inet(n, false, false),
        "udp6" => inet(n, false, true),
        "raw" => raw(n, false),
        "raw6" => raw(n, true),
        "packet" => packet(n),
        "snmp" => snmp(n),
        "netstat" => String::from("TcpExt: ListenDrops\nTcpExt: 0\n"),
        "sockstat" => sockstat(n),
        "stack" => describe(n),
        _ => String::new(),
    }
}

/// IPv4 address as /proc/net/route and /proc/net/tcp show it: the in_addr as a
/// little-endian u32 in hex.
fn hex4(ip: Ip) -> String { format!("{:08X}", u32::from_le_bytes(ip)) }
/// IPv6 for /proc/net/tcp6: four native-endian u32s.
fn hex6_words(a: &Ip6) -> String {
    let mut s = String::new();
    for w in a.chunks_exact(4) { let _ = write!(s, "{:08X}", u32::from_le_bytes(w.try_into().unwrap())); }
    s
}
/// IPv6 for if_inet6 / ipv6_route: 32 hex digits in network order.
fn hex6(a: &Ip6) -> String { a.iter().map(|b| format!("{:02x}", b)).collect() }

fn dev(n: &Net) -> String {
    let mut s = String::from("Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n");
    for i in &n.ifaces {
        let t = &i.stats;
        let _ = writeln!(s, "{:>6}: {:>7} {:>7} {:>4} {:>4} {:>4} {:>5} {:>10} {:>9} {:>8} {:>7} {:>4} {:>4} {:>4} {:>5} {:>7} {:>10}",
            i.name, t.rx_bytes, t.rx_packets, t.rx_errors, t.rx_dropped, 0, 0, 0, t.rx_multicast,
            t.tx_bytes, t.tx_packets, t.tx_errors, t.tx_dropped, 0, 0, 0, 0);
    }
    s
}

fn route(n: &Net) -> String {
    let mut s = String::from("Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT                                                       \n");
    for r in n.routes.iter().filter(|r| r.is_v4()) {
        let Some(i) = n.iface(r.ifindex) else { continue };
        let gw = r.gw.and_then(|g| v4(&g)).unwrap_or([0; 4]);
        let mut flags = 0x1; // RTF_UP
        if r.gw.is_some() { flags |= 0x2; }
        if r.plen4() == 32 { flags |= 0x4; }
        let _ = writeln!(s, "{}\t{}\t{}\t{:04X}\t0\t0\t{}\t{}\t0\t0\t0                                                                            ",
            i.name, hex4(v4(&r.dst).unwrap()), hex4(gw), flags, r.metric, hex4(v4_mask(r.plen4())));
    }
    s
}

fn ipv6_route(n: &Net) -> String {
    let mut s = String::new();
    let zero = hex6(&ANY6);
    for r in n.routes.iter().filter(|r| !r.is_v4()) {
        let Some(i) = n.iface(r.ifindex) else { continue };
        let mut flags = 0x1u32;
        if r.gw.is_some() { flags |= 0x2; }
        if r.plen == 128 { flags |= 0x4; }
        if r.expires.is_some() { flags |= 0x0040_0000; } // RTF_EXPIRES
        if r.proto == super::route::RTPROT_RA { flags |= 0x0004_0000; } // RTF_ADDRCONF
        let _ = writeln!(s, "{} {:02x} {} 00 {} {:08x} 00000001 00000000 {:08x} {:>8}",
            hex6(&r.dst), r.plen, zero, hex6(&r.gw.unwrap_or(ANY6)), r.metric, flags, i.name);
    }
    // Local addresses and loopback (Linux shows its local table here too).
    for i in &n.ifaces {
        for a in &i.v6 {
            let _ = writeln!(s, "{} 80 {} 00 {} 00000000 00000001 00000000 80200001 {:>8}", hex6(&a.ip), zero, zero, n.iface(LO).map(|l| l.name.as_str()).unwrap_or("lo"));
        }
    }
    s
}

fn if_inet6(n: &Net) -> String {
    let mut s = String::new();
    for i in &n.ifaces {
        for a in &i.v6 {
            let scope = match a.scope() { 254 => 0x10, 253 => 0x20, _ => 0x00 };
            let mut flags = 0u8;
            if !a.auto && a.valid_until.is_none() { flags |= 0x80; }
            match a.dad { Dad::Tentative { .. } => flags |= 0x40, Dad::Failed => flags |= 0x48, Dad::Preferred => {} }
            if a.deprecated() { flags |= 0x20; }
            let _ = writeln!(s, "{} {:02x} {:02x} {:02x} {:02x} {:>8}", hex6(&a.ip), i.index, a.plen, scope, flags, i.name);
        }
    }
    s
}

fn arp(n: &Net) -> String {
    let mut s = String::from("IP address       HW type     Flags       HW address            Mask     Device\n");
    for ((index, ip), e) in n.neigh.iter() {
        let Some(ip4) = v4(ip) else { continue };
        let Some(i) = n.iface(*index) else { continue };
        let flags = if e.mac.is_some() { if e.permanent { 0x6 } else { 0x2 } } else { 0x0 };
        let mac = e.mac.map(fmt_mac).unwrap_or_else(|| String::from("00:00:00:00:00:00"));
        let _ = writeln!(s, "{:<16} 0x1         0x{:<9x} {:<21} *        {}", fmt_ip(ip4), flags, mac, i.name);
    }
    s
}

fn inet(n: &Net, tcp: bool, v6: bool) -> String {
    let mut s = if v6 {
        String::from("  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n")
    } else {
        String::from("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n")
    };
    let mut k = 0;
    for so in n.sockets.values() {
        let ok = match &so.kind { Kind::Tcp(_) => tcp, Kind::Udp => !tcp, _ => false };
        if !ok || (so.family == AF_INET6) != v6 { continue; }
        let (st, txq, rxq) = match &so.kind {
            Kind::Tcp(_) if so.listening.is_some() => (0x0A, 0, n.sockets.values().filter(|c| c.parent.is_some() && so.listening.is_some() && c.local_port == so.local_port).count()),
            Kind::Tcp(t) => (t.state.linux(), t.tx_queued(), t.rx_queued()),
            _ => (if so.remote.is_some() { 1 } else { 7 }, 0, so.rxq.iter().map(|d| d.data.len()).sum()),
        };
        let (ra, rp) = so.remote.unwrap_or((if v6 { ANY6 } else { ANY4 }, 0));
        let fmt = |a: &Addr| if v6 { hex6_words(a) } else { hex4(v4(a).unwrap_or([0; 4])) };
        let _ = writeln!(s, "{:>4}: {}:{:04X} {}:{:04X} {:02X} {:08X}:{:08X} 00:00000000 00000000     0        0 {} 1 0000000000000000 100 0 0 10 0",
            k, fmt(&so.local), so.local_port, fmt(&ra), rp, st, txq, rxq, so.ino);
        k += 1;
    }
    s
}

fn raw(n: &Net, v6: bool) -> String {
    let mut s = if v6 {
        String::from("  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n")
    } else {
        String::from("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n")
    };
    let mut k = 0;
    for so in n.sockets.values() {
        if !matches!(so.kind, Kind::Raw | Kind::Icmp) || (so.family == AF_INET6) != v6 { continue; }
        let fmt = |a: &Addr| if v6 { hex6_words(a) } else { hex4(v4(a).unwrap_or([0; 4])) };
        let (ra, _) = so.remote.unwrap_or((if v6 { ANY6 } else { ANY4 }, 0));
        let port = if matches!(so.kind, Kind::Raw) { so.protocol } else { so.local_port };
        let _ = writeln!(s, "{:>4}: {}:{:04X} {}:0000 07 00000000:{:08X} 00:00000000 00000000     0        0 {} 2 0000000000000000 0",
            k, fmt(&so.local), port, fmt(&ra), so.rxq_bytes, so.ino);
        k += 1;
    }
    s
}

fn packet(n: &Net) -> String {
    let mut s = String::from("sk               RefCnt Type Proto  Iface R Rmem   User   Inode\n");
    for so in n.sockets.values() {
        let Kind::Packet { ifindex, .. } = so.kind else { continue };
        let _ = writeln!(s, "0000000000000000 3      {:<4} {:04x}   {:<5} 1 {:<6} 0      {}", so.ty, so.protocol, ifindex, so.rxq_bytes, so.ino);
    }
    s
}

fn snmp(n: &Net) -> String {
    let t = &n.stats;
    let mut s = String::new();
    let _ = writeln!(s, "Ip: Forwarding DefaultTTL InReceives InHdrErrors InAddrErrors ForwDatagrams InUnknownProtos InDiscards InDelivers OutRequests OutDiscards OutNoRoutes ReasmTimeout ReasmReqds ReasmOKs ReasmFails FragOKs FragFails FragCreates");
    let _ = writeln!(s, "Ip: 2 64 {} {} {} 0 0 0 {} {} 0 0 0 {} {} {} {} 0 {}", t.ip_in_receives, t.ip_in_hdr_errors, t.ip_in_addr_errors,
        t.ip_in_delivers, t.ip_out_requests, t.ip_reasm_reqds, t.ip_reasm_oks, n.frags.failed, t.ip_frag_oks, t.ip_frag_creates);
    let _ = writeln!(s, "Icmp: InMsgs InErrors OutMsgs\nIcmp: {} {} {}", t.icmp_in, t.icmp_in_errors, t.icmp_out);
    let estab = n.sockets.values().filter(|s| s.tcb().is_some_and(|t| t.state == super::tcp::State::Established || t.state == super::tcp::State::CloseWait)).count();
    let retrans: u64 = n.sockets.values().filter_map(|s| s.tcb()).map(|t| t.retransmits).sum::<u64>() + t.tcp_retrans_closed;
    let _ = writeln!(s, "Tcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails EstabResets CurrEstab InSegs OutSegs RetransSegs InErrs OutRsts");
    let _ = writeln!(s, "Tcp: 1 200 120000 -1 {} {} 0 0 {} {} {} {} {} {}", t.tcp_active_opens, t.tcp_passive_opens, estab, t.tcp_in_segs, t.tcp_out_segs, retrans, t.tcp_in_errs, t.tcp_out_rsts);
    let _ = writeln!(s, "Udp: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors\nUdp: {} {} {} {} {}", t.udp_in, t.udp_no_ports, t.udp_in_errors, t.udp_out, t.udp_rcvbuf_errors);
    let _ = writeln!(s, "Ip6: InReceives InAddrErrors InDelivers OutRequests ReasmReqds ReasmOKs FragCreates\nIp6: {} {} {} {} {} {} {}",
        t.ip6_in_receives, t.ip6_in_addr_errors, t.ip6_in_delivers, t.ip6_out_requests, t.ip6_reasm_reqds, t.ip6_reasm_oks, t.ip6_frag_creates);
    let _ = writeln!(s, "Icmp6: InMsgs InErrors OutMsgs\nIcmp6: {} {} {}", t.icmp6_in, t.icmp6_in_errors, t.icmp6_out);
    s
}

fn sockstat(n: &Net) -> String {
    let c = |f: &dyn Fn(&super::socket::Socket) -> bool| n.sockets.values().filter(|s| f(s)).count();
    format!("sockets: used {}\nTCP: inuse {} orphan {} tw {} alloc {} mem 0\nUDP: inuse {} mem 0\nRAW: inuse {}\nFRAG: inuse {} memory 0\n",
        n.sockets.len(), c(&|s| s.is_tcp() && !s.orphan), c(&|s| s.is_tcp() && s.orphan),
        c(&|s| s.tcb().is_some_and(|t| t.state == super::tcp::State::TimeWait)), c(&|s| s.is_tcp()),
        c(&|s| matches!(s.kind, Kind::Udp)), c(&|s| matches!(s.kind, Kind::Raw)), n.frags.pending())
}

/// The overview in /proc/net/stack.
pub fn describe(n: &Net) -> String {
    let mut s = String::new();
    for i in &n.ifaces {
        let dev = i.dev.as_ref().map(|d| d.name()).unwrap_or_else(|| String::from("loopback"));
        let _ = writeln!(s, "{}: {} {}  mtu {}  {}  link {}{}", i.name, dev, fmt_mac(i.mac), i.mtu,
            if i.up() { "UP" } else { "DOWN" }, if i.link { "up" } else { "down" },
            i.dev.as_ref().map(|d| format!("  {}", d.irq_desc())).unwrap_or_default());
        for a in &i.v4 { let _ = writeln!(s, "  inet {}/{} brd {}{}", fmt_ip(a.ip), a.plen, fmt_ip(a.bcast), if a.dynamic { " (DHCP)" } else { "" }); }
        for a in &i.v6 {
            let st = match a.dad { Dad::Tentative { .. } => " tentative", Dad::Failed => " dadfailed", Dad::Preferred => "" };
            let _ = writeln!(s, "  inet6 {}/{}{}{}", fmt_ip6(&a.ip), a.plen, if a.auto { " (auto)" } else { "" }, st);
        }
        if let Some(d) = &i.dhcp {
            let _ = writeln!(s, "  DHCP {:?}, lease {} s from {}", d.state, d.lease.secs, fmt_ip(d.lease.server));
        }
        let t = &i.stats;
        let _ = writeln!(s, "  rx {} packets {} bytes ({} dropped)  tx {} packets {} bytes", t.rx_packets, t.rx_bytes, t.rx_dropped, t.tx_packets, t.tx_bytes);
    }
    let dns: Vec<String> = n.dns_servers().iter().map(fmt_addr).collect();
    let _ = writeln!(s, "dns: {}", if dns.is_empty() { String::from("-") } else { dns.join(" ") });
    if let Some((ip, port)) = n.netconsole { let _ = writeln!(s, "netconsole -> {}:{} ({} lines sent)", fmt_ip(ip), port, n.nc_sent); }
    let _ = writeln!(s, "routes:");
    for r in &n.routes {
        let name = n.iface(r.ifindex).map(|i| i.name.as_str()).unwrap_or("?");
        let _ = writeln!(s, "  {}/{}{} dev {} metric {} proto {}", fmt_addr(&r.dst), r.family_plen(),
            r.gw.map(|g| format!(" via {}", fmt_addr(&g))).unwrap_or_default(), name, r.metric, r.proto);
    }
    let _ = writeln!(s, "neighbours:");
    for ((index, ip), e) in n.neigh.iter() {
        let name = n.iface(*index).map(|i| i.name.as_str()).unwrap_or("?");
        let _ = writeln!(s, "  {:<15} {} {}", fmt_addr(ip), e.mac.map(fmt_mac).unwrap_or_else(|| String::from("(incomplete)")), name);
    }
    let _ = writeln!(s, "sockets:");
    for (id, so) in &n.sockets {
        let (kind, state) = match &so.kind {
            Kind::Icmp => ("icmp", String::new()),
            Kind::Udp => ("udp", String::new()),
            Kind::Raw => ("raw", format!("proto {}", so.protocol)),
            Kind::Packet { ifindex, .. } => ("packet", format!("if {} type {:04x}", ifindex, so.protocol)),
            Kind::Netlink { pid, .. } => ("netlink", format!("pid {}", pid)),
            Kind::Tcp(_) if so.listening.is_some() => ("tcp", String::from("LISTEN")),
            Kind::Tcp(t) => ("tcp", String::from(t.state.name())),
        };
        let remote = so.remote.map(|(ip, p)| format!("{}:{}", fmt_addr(&ip), p)).unwrap_or_else(|| "*".into());
        let fam = match so.family { AF_INET6 => "6", _ => "" };
        let _ = writeln!(s, "  {:>3} {}{:<4} {}:{:<5} -> {:<21} {}", id, kind, fam, fmt_addr(&so.local), so.local_port, remote, state);
    }
    s
}

pub fn stack_overview() -> String { with(|n| Ok(describe(n))).unwrap_or_else(|_| String::from("no network interface\n")) }
