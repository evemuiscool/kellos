//! TCP connection state machine (RFC 9293), family-neutral: the socket layer routes
//! segments in and out and fills in checksums.
//!
//! - Options: MSS, window scaling (RFC 7323; we scale by 7), SACK (RFC 2018).
//! - Receive: segments are trimmed to the window; out-of-order ones are queued and
//!   merged when the hole fills, and reported back in SACK blocks. ACKs are delayed
//!   (every second full segment, or after 40 ms) except for out-of-order data, a filled
//!   hole, a FIN or a window update.
//! - Send: within the peer's window and the congestion window (RFC 5681 slow start
//!   and congestion avoidance, initial window 10 segments). Three duplicate ACKs start
//!   fast retransmit and recovery: NewReno (RFC 6582) partial ACKs, and with SACK the
//!   holes below the recovery point are retransmitted first (RFC 6675, simplified).
//!   Retransmission timeout from smoothed RTT (RFC 6298, Karn's rule), 200 ms..120 s;
//!   on a timeout the window collapses and sending restarts at the oldest unacknowledged
//!   byte, skipping what the peer SACKed. Zero windows are probed (persist timer).
//! - Keepalives (SO_KEEPALIVE, TCP_KEEPIDLE/INTVL/CNT), shutdown(2) in either
//!   direction, RST on close with unread data or SO_LINGER 0.
//! - Not done: timestamps, Nagle's algorithm (every write goes out at once, as with
//!   TCP_NODELAY), urgent data, SYN cookies.
use crate::syscall::errno::*;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;

pub const DEFAULT_BUF: usize = 256 * 1024;
pub const MAX_BUF: usize = 4 * 1024 * 1024;
const OUR_WSCALE: u8 = 7;
const RTO_INITIAL_MS: u64 = 1000;
const RTO_MIN_MS: u64 = 200;
const RTO_MAX_MS: u64 = 120_000;
const SYN_RETRIES: u32 = 6;
const SYNACK_RETRIES: u32 = 5;
const DATA_RETRIES: u32 = 15;
const DELACK_MS: u64 = 40;
const TIMEWAIT_MS: u64 = 1000;
const INIT_CWND_SEGS: usize = 10;

pub fn now_ms() -> u64 { crate::time::monotonic_ns() / 1_000_000 }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State { Closed, SynSent, SynReceived, Established, FinWait1, FinWait2, CloseWait, Closing, LastAck, TimeWait }

impl State {
    /// Linux's TCP_* state numbers (/proc/net/tcp, TCP_INFO).
    pub fn linux(self) -> u8 {
        match self {
            State::Established => 1, State::SynSent => 2, State::SynReceived => 3, State::FinWait1 => 4,
            State::FinWait2 => 5, State::TimeWait => 6, State::Closed => 7, State::CloseWait => 8,
            State::LastAck => 9, State::Closing => 11,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            State::Established => "ESTABLISHED", State::SynSent => "SYN_SENT", State::SynReceived => "SYN_RECV",
            State::FinWait1 => "FIN_WAIT1", State::FinWait2 => "FIN_WAIT2", State::TimeWait => "TIME_WAIT",
            State::Closed => "CLOSE", State::CloseWait => "CLOSE_WAIT", State::LastAck => "LAST_ACK", State::Closing => "CLOSING",
        }
    }
}

#[derive(Default, Clone, Debug)]
pub struct Opts {
    pub mss: Option<u16>,
    pub wscale: Option<u8>,
    pub sack_ok: bool,
    pub sacks: Vec<(u32, u32)>,
}

pub struct Segment<'a> { pub seq: u32, pub ack: u32, pub flags: u8, pub wnd: u16, pub data: &'a [u8], pub opts: Opts }

impl<'a> Segment<'a> {
    pub fn parse(t: &'a [u8]) -> Option<Segment<'a>> {
        if t.len() < 20 { return None; }
        let off = (t[12] >> 4) as usize * 4;
        if off < 20 || off > t.len() { return None; }
        let mut o = Opts::default();
        let mut i = 20;
        while i < off {
            match t[i] {
                0 => break,
                1 => { i += 1; continue; }
                _ => {}
            }
            let l = *t.get(i + 1)? as usize;
            if l < 2 || i + l > off { break; }
            let v = &t[i + 2..i + l];
            match (t[i], l) {
                (2, 4) => o.mss = Some(u16::from_be_bytes([v[0], v[1]])),
                (3, 3) => o.wscale = Some(v[0].min(14)),
                (4, 2) => o.sack_ok = true,
                (5, _) if (l - 2) % 8 == 0 => {
                    for b in v.chunks_exact(8) {
                        o.sacks.push((u32::from_be_bytes(b[..4].try_into().unwrap()), u32::from_be_bytes(b[4..].try_into().unwrap())));
                    }
                }
                _ => {}
            }
            i += l;
        }
        Some(Segment {
            seq: u32::from_be_bytes(t[4..8].try_into().unwrap()),
            ack: u32::from_be_bytes(t[8..12].try_into().unwrap()),
            flags: t[13],
            wnd: u16::from_be_bytes([t[14], t[15]]),
            data: &t[off..],
            opts: o,
        })
    }
    /// Sequence space the segment occupies (SYN and FIN count one each).
    pub fn len(&self) -> u32 { self.data.len() as u32 + (self.flags & SYN != 0) as u32 + (self.flags & FIN != 0) as u32 }
}

/// A segment to transmit (ports, addresses and checksum are added by the socket layer).
#[derive(Debug)]
pub struct Out { pub seq: u32, pub ack: u32, pub flags: u8, pub wnd: u16, pub opts: Vec<u8>, pub data: Vec<u8> }

/// The TCP header and payload; checksum left 0.
pub fn build(sport: u16, dport: u16, o: &Out) -> Vec<u8> {
    let hlen = 20 + o.opts.len();
    let mut t = Vec::with_capacity(hlen + o.data.len());
    t.extend_from_slice(&sport.to_be_bytes());
    t.extend_from_slice(&dport.to_be_bytes());
    t.extend_from_slice(&o.seq.to_be_bytes());
    t.extend_from_slice(&o.ack.to_be_bytes());
    t.push(((hlen / 4) as u8) << 4);
    t.push(o.flags);
    t.extend_from_slice(&o.wnd.to_be_bytes());
    t.extend_from_slice(&[0, 0, 0, 0]); // checksum, urgent pointer
    t.extend_from_slice(&o.opts);
    t.extend_from_slice(&o.data);
    t
}

/// The reset answering a segment that reached no connection (RFC 9293 3.10.7.1).
pub fn reset_for(s: &Segment) -> Option<Out> {
    if s.flags & RST != 0 { return None; }
    Some(if s.flags & ACK != 0 {
        Out { seq: s.ack, ack: 0, flags: RST, wnd: 0, opts: Vec::new(), data: Vec::new() }
    } else {
        Out { seq: 0, ack: s.seq.wrapping_add(s.len()), flags: RST | ACK, wnd: 0, opts: Vec::new(), data: Vec::new() }
    })
}

/// a < b in sequence space
pub fn lt(a: u32, b: u32) -> bool { (a.wrapping_sub(b) as i32) < 0 }
pub fn le(a: u32, b: u32) -> bool { a == b || lt(a, b) }
fn max_seq(a: u32, b: u32) -> u32 { if lt(a, b) { b } else { a } }

#[derive(Clone, Copy, Debug)]
pub struct Keepalive { pub on: bool, pub idle_s: u32, pub intvl_s: u32, pub cnt: u32 }
impl Default for Keepalive { fn default() -> Self { Keepalive { on: false, idle_s: 7200, intvl_s: 75, cnt: 9 } } }

/// Per-connection settings from the socket.
#[derive(Clone, Copy, Debug)]
pub struct Config { pub mss: usize, pub rcvbuf: usize, pub sndbuf: usize, pub ka: Keepalive }

pub struct Tcb {
    pub state: State,
    iss: u32,
    irs: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_max: u32,
    snd_wnd: u32,
    snd_wl1: u32,
    snd_wl2: u32,
    rcv_nxt: u32,
    /// Send MSS (the peer's, capped by our path) and the one we announce.
    pub mss: usize,
    our_mss: usize,
    snd_shift: u8,
    rcv_shift: u8,
    pub sack_ok: bool,
    /// Bytes from snd_una on: sent-but-unacknowledged, then not yet sent.
    tx: VecDeque<u8>,
    rx: VecDeque<u8>,
    /// Out-of-order data: (sequence number, bytes), sorted and not overlapping.
    ooo: Vec<(u32, Vec<u8>)>,
    ooo_bytes: usize,
    /// The out-of-order block most recently added to (reported first in SACK).
    last_ooo: Option<u32>,
    pub rcvbuf: usize,
    pub sndbuf: usize,
    /// close()/shutdown(SHUT_WR) asked for a FIN; its sequence number once sent.
    fin_queued: bool,
    fin_seq: Option<u32>,
    /// The peer's FIN: its sequence number, and whether we have consumed it.
    peer_fin_seq: Option<u32>,
    pub peer_fin: bool,
    // Congestion control.
    pub cwnd: usize,
    pub ssthresh: usize,
    dupacks: u32,
    in_recovery: bool,
    recover: u32,
    high_rxt: u32,
    /// Ranges above snd_una the peer has SACKed.
    scoreboard: Vec<(u32, u32)>,
    // RTT and timers (ms).
    srtt: Option<u64>,
    rttvar: u64,
    pub rto_ms: u64,
    rtt_sample: Option<(u32, u64)>,
    rto_at: Option<u64>,
    retries: u32,
    persist_at: Option<u64>,
    persist_backoff: u64,
    force_probe: bool,
    delack_at: Option<u64>,
    ack_now: bool,
    unacked_segs: u32,
    last_wnd: u32,
    timewait_until: u64,
    // Keepalive.
    pub ka: Keepalive,
    last_rx: u64,
    ka_probes: u32,
    ka_next: u64,
    /// Fatal error for the socket; soft error (ICMP) reported if the connection times out.
    pub err: Option<i64>,
    pub soft_err: Option<i64>,
    pub shut_rd: bool,
    pub retransmits: u64,
    pub segs_in: u64,
    pub segs_out: u64,
}

impl Tcb {
    pub fn new(iss: u32, c: Config) -> Tcb {
        let our_mss = c.mss.min(65495);
        Tcb {
            state: State::Closed, iss, irs: 0, snd_una: iss, snd_nxt: iss, snd_max: iss, snd_wnd: 0, snd_wl1: 0, snd_wl2: 0,
            rcv_nxt: 0, mss: 536.min(our_mss), our_mss, snd_shift: 0, rcv_shift: 0, sack_ok: false,
            tx: VecDeque::new(), rx: VecDeque::new(), ooo: Vec::new(), ooo_bytes: 0, last_ooo: None,
            rcvbuf: c.rcvbuf, sndbuf: c.sndbuf, fin_queued: false, fin_seq: None, peer_fin_seq: None, peer_fin: false,
            cwnd: INIT_CWND_SEGS * 536, ssthresh: usize::MAX / 2, dupacks: 0, in_recovery: false, recover: iss, high_rxt: iss,
            scoreboard: Vec::new(), srtt: None, rttvar: 0, rto_ms: RTO_INITIAL_MS, rtt_sample: None, rto_at: None, retries: 0,
            persist_at: None, persist_backoff: 0, force_probe: false, delack_at: None, ack_now: false, unacked_segs: 0,
            last_wnd: 0, timewait_until: 0, ka: c.ka, last_rx: now_ms(), ka_probes: 0, ka_next: 0,
            err: None, soft_err: None, shut_rd: false, retransmits: 0, segs_in: 0, segs_out: 0,
        }
    }

    pub fn established(&self) -> bool { self.state == State::Established }
    pub fn synchronized(&self) -> bool { !matches!(self.state, State::Closed | State::SynSent | State::SynReceived) }
    pub fn finished(&self) -> bool {
        self.state == State::Closed || (self.state == State::TimeWait && now_ms() >= self.timewait_until)
    }
    pub fn rx_queued(&self) -> usize { self.rx.len() }
    /// Bytes not yet acknowledged (SIOCOUTQ).
    pub fn tx_queued(&self) -> usize { self.tx.len() }
    pub fn tx_unsent(&self) -> usize { self.tx.len().saturating_sub(self.snd_nxt.wrapping_sub(self.snd_una) as usize) }
    pub fn srtt_ms(&self) -> u64 { self.srtt.unwrap_or(0) }

    fn data_end(&self) -> u32 { self.snd_una.wrapping_add(self.tx.len() as u32) }
    fn fin_acked(&self) -> bool { self.fin_seq.is_some_and(|f| lt(f, self.snd_una)) }

    /// Free receive space, and the window we would announce (unscaled).
    /// Free receive buffer. Out-of-order data does not count: it lies inside the window
    /// already offered, and shrinking the window for it would turn the duplicate ACKs
    /// that report the hole into window updates (no fast retransmit).
    fn rcv_space(&self) -> usize { self.rcvbuf.saturating_sub(self.rx.len()) }
    fn wnd_field(&self) -> u16 { (self.rcv_space() >> self.rcv_shift).min(65535) as u16 }

    /// Bytes believed in flight: sent (up to snd_nxt, which a timeout pulls back to
    /// snd_una) minus what the peer has SACKed.
    fn pipe(&self) -> usize {
        let nxt = self.snd_nxt;
        let sacked: u32 = self.scoreboard.iter()
            .map(|&(s, e)| if le(e, nxt) { e.wrapping_sub(s) } else if lt(s, nxt) { nxt.wrapping_sub(s) } else { 0 })
            .sum();
        (nxt.wrapping_sub(self.snd_una).saturating_sub(sacked)) as usize
    }

    fn sack_blocks(&self) -> Vec<(u32, u32)> {
        if !self.sack_ok { return Vec::new(); }
        let mut v: Vec<(u32, u32)> = self.ooo.iter().map(|(s, d)| (*s, s.wrapping_add(d.len() as u32))).collect();
        // Merge touching blocks.
        let mut merged: Vec<(u32, u32)> = Vec::new();
        for b in v.drain(..) {
            match merged.last_mut() { Some(l) if l.1 == b.0 => l.1 = b.1, _ => merged.push(b) }
        }
        if let Some(first) = self.last_ooo.and_then(|s| merged.iter().position(|b| le(b.0, s) && lt(s, b.1))) {
            let b = merged.remove(first);
            merged.insert(0, b);
        }
        merged.truncate(3);
        merged
    }

    fn ack_opts(&self) -> Vec<u8> {
        let blocks = self.sack_blocks();
        if blocks.is_empty() { return Vec::new(); }
        let mut o = Vec::with_capacity(4 + 8 * blocks.len());
        o.extend_from_slice(&[1, 1, 5, 2 + 8 * blocks.len() as u8]);
        for (s, e) in blocks { o.extend_from_slice(&s.to_be_bytes()); o.extend_from_slice(&e.to_be_bytes()); }
        o
    }

    fn seg(&mut self, seq: u32, flags: u8, data: Vec<u8>) -> Out {
        let wnd = self.wnd_field();
        if flags & ACK != 0 {
            self.last_wnd = (wnd as u32) << self.rcv_shift;
            self.ack_now = false;
            self.delack_at = None;
            self.unacked_segs = 0;
        }
        let opts = if flags & ACK != 0 && flags & SYN == 0 { self.ack_opts() } else { Vec::new() };
        self.segs_out += 1;
        Out { seq, ack: if flags & ACK != 0 { self.rcv_nxt } else { 0 }, flags, wnd, opts, data }
    }

    /// SYN or SYN-ACK with our options (window scaling and SACK offered when we start,
    /// echoed when the peer offered them).
    fn syn(&mut self, ack: bool) -> Out {
        let mut opts = Vec::with_capacity(12);
        opts.extend_from_slice(&[2, 4]);
        opts.extend_from_slice(&(self.our_mss as u16).to_be_bytes());
        if !ack || self.rcv_shift > 0 { opts.extend_from_slice(&[1, 3, 3, OUR_WSCALE]); }
        if !ack || self.sack_ok { opts.extend_from_slice(&[1, 1, 4, 2]); }
        let wnd = self.rcvbuf.min(65535) as u16;
        self.segs_out += 1;
        Out { seq: self.iss, ack: if ack { self.rcv_nxt } else { 0 }, flags: if ack { SYN | ACK } else { SYN }, wnd, opts, data: Vec::new() }
    }

    fn arm_rto(&mut self) {
        if self.rto_at.is_none() { self.rto_at = Some(now_ms() + self.rto_ms); }
    }

    fn fail(&mut self, e: i64) {
        self.err = Some(e);
        self.state = State::Closed;
        self.rto_at = None;
        self.persist_at = None;
        self.delack_at = None;
    }

    fn rtt_update(&mut self, r: u64) {
        let r = r.max(1);
        match self.srtt {
            None => { self.srtt = Some(r); self.rttvar = r / 2; }
            Some(s) => {
                let d = s.abs_diff(r);
                self.rttvar = (3 * self.rttvar + d) / 4;
                self.srtt = Some((7 * s + r) / 8);
            }
        }
        self.rto_ms = (self.srtt.unwrap() + (4 * self.rttvar).max(10)).clamp(RTO_MIN_MS, RTO_MAX_MS);
    }

    fn apply_syn_opts(&mut self, o: &Opts, syn_ack: bool) {
        self.mss = (o.mss.map(|m| m as usize).unwrap_or(536)).min(self.our_mss).max(64);
        match o.wscale {
            Some(w) => { self.snd_shift = w; self.rcv_shift = OUR_WSCALE; }
            None => { self.snd_shift = 0; self.rcv_shift = 0; }
        }
        self.sack_ok = o.sack_ok;
        let _ = syn_ack;
        self.cwnd = INIT_CWND_SEGS * self.mss;
    }

    // ---------------- opening ----------------

    /// Active open: send the SYN.
    pub fn connect(&mut self, out: &mut Vec<Out>) {
        self.state = State::SynSent;
        self.snd_una = self.iss;
        self.snd_nxt = self.iss.wrapping_add(1);
        self.snd_max = self.snd_nxt;
        let s = self.syn(false);
        out.push(s);
        self.rtt_sample = Some((self.snd_nxt, now_ms()));
        self.arm_rto();
    }

    /// Passive open: a SYN arrived at a listening socket. Queues the SYN-ACK.
    pub fn accept_syn(iss: u32, c: Config, syn: &Segment, out: &mut Vec<Out>) -> Tcb {
        let mut t = Tcb::new(iss, c);
        t.state = State::SynReceived;
        t.irs = syn.seq;
        t.rcv_nxt = syn.seq.wrapping_add(1);
        t.snd_nxt = iss.wrapping_add(1);
        t.snd_max = t.snd_nxt;
        t.snd_wnd = syn.wnd as u32;
        t.snd_wl1 = syn.seq;
        t.apply_syn_opts(&syn.opts, true);
        let s = t.syn(true);
        out.push(s);
        t.rtt_sample = Some((t.snd_nxt, now_ms()));
        t.arm_rto();
        t
    }

    pub fn connect_result(&self) -> Result<Option<()>, i64> {
        match self.state {
            State::SynSent | State::SynReceived => Ok(None),
            State::Closed => Err(self.err.unwrap_or(ECONNREFUSED)),
            _ => Ok(Some(())),
        }
    }

    // ---------------- input ----------------

    pub fn input(&mut self, s: &Segment, out: &mut Vec<Out>) {
        self.segs_in += 1;
        let now = now_ms();
        self.last_rx = now;
        self.ka_probes = 0;
        match self.state {
            State::Closed => return,
            State::SynSent => return self.input_syn_sent(s, out),
            _ => {}
        }
        // Acceptability (RFC 9293 3.10.7.4).
        let wnd = self.rcv_space() as u32;
        let seg_len = s.len();
        let end = s.seq.wrapping_add(seg_len);
        let acceptable = if seg_len == 0 {
            if wnd == 0 { s.seq == self.rcv_nxt } else { le(self.rcv_nxt, s.seq) && lt(s.seq, self.rcv_nxt.wrapping_add(wnd)) }
        } else if wnd == 0 {
            false
        } else {
            (le(self.rcv_nxt, s.seq) && lt(s.seq, self.rcv_nxt.wrapping_add(wnd)))
                || (lt(self.rcv_nxt, end) && le(end, self.rcv_nxt.wrapping_add(wnd)))
                || (lt(s.seq, self.rcv_nxt) && lt(self.rcv_nxt, end))
        };
        if !acceptable {
            // Old duplicates, zero-window probes, keepalives: answer with an ACK (but a
            // window probe while we have room was acceptable above).
            if s.flags & RST == 0 { self.ack_now = true; }
            // A keepalive / probe still carries a valid ACK and window: use them.
            if s.flags & ACK != 0 && self.synchronized() { self.process_ack(s, out); }
            return;
        }
        if s.flags & RST != 0 {
            if s.seq == self.rcv_nxt {
                let e = if self.state == State::SynReceived { ECONNREFUSED } else { ECONNRESET };
                if self.state == State::TimeWait { self.state = State::Closed; } else { self.fail(e); }
            } else {
                self.ack_now = true; // challenge ACK (RFC 5961)
            }
            return;
        }
        if s.flags & SYN != 0 {
            if self.state == State::SynReceived && s.seq == self.irs {
                let o = self.syn(true); // our SYN-ACK was lost: the client resent its SYN
                out.push(o);
            } else {
                self.ack_now = true; // challenge ACK
            }
            return;
        }
        if s.flags & ACK == 0 { return; }
        if self.state == State::SynReceived {
            if lt(self.snd_una, s.ack) && le(s.ack, self.snd_max) {
                self.state = State::Established;
                self.snd_wnd = (s.wnd as u32) << self.snd_shift;
                self.snd_wl1 = s.seq;
                self.snd_wl2 = s.ack;
            } else {
                out.push(Out { seq: s.ack, ack: 0, flags: RST, wnd: 0, opts: Vec::new(), data: Vec::new() });
                return;
            }
        }
        if !self.process_ack(s, out) { return; }
        if self.state == State::Closed { return; }

        // Data and FIN.
        if matches!(self.state, State::Established | State::FinWait1 | State::FinWait2) {
            if !s.data.is_empty() { self.receive_data(s.seq, s.data); }
            if s.flags & FIN != 0 && self.peer_fin_seq.is_none() {
                self.peer_fin_seq = Some(s.seq.wrapping_add(s.data.len() as u32));
            }
            self.try_consume_fin();
        } else if s.flags & FIN != 0 || !s.data.is_empty() {
            // Retransmitted FIN or data after the peer's FIN (CLOSE_WAIT, CLOSING,
            // LAST_ACK, TIME_WAIT): acknowledge again.
            self.ack_now = true;
            if self.state == State::TimeWait { self.timewait_until = now + TIMEWAIT_MS; }
        }
    }

    fn input_syn_sent(&mut self, s: &Segment, out: &mut Vec<Out>) {
        let ack_ok = s.flags & ACK != 0 && lt(self.iss, s.ack) && le(s.ack, self.snd_max);
        if s.flags & ACK != 0 && !ack_ok {
            if s.flags & RST == 0 { out.push(Out { seq: s.ack, ack: 0, flags: RST, wnd: 0, opts: Vec::new(), data: Vec::new() }); }
            return;
        }
        if s.flags & RST != 0 {
            if ack_ok { self.fail(ECONNREFUSED); }
            return;
        }
        if s.flags & SYN == 0 { return; }
        self.irs = s.seq;
        self.rcv_nxt = s.seq.wrapping_add(1);
        self.apply_syn_opts(&s.opts, false);
        self.snd_wnd = s.wnd as u32; // never scaled in a SYN
        self.snd_wl1 = s.seq;
        self.snd_wl2 = s.ack;
        if ack_ok {
            self.snd_una = s.ack;
            self.state = State::Established;
            match self.rtt_sample.take() {
                Some((seq, t)) if self.retries == 0 && le(seq, s.ack) => self.rtt_update(now_ms().saturating_sub(t)),
                _ => self.rto_ms = 3000, // the SYN was retransmitted (RFC 6298 5.7)
            }
            self.rto_at = None;
            self.retries = 0;
            self.ack_now = true;
            if !s.data.is_empty() { self.receive_data(s.seq.wrapping_add(1), s.data); }
            self.output(out);
        } else {
            // Simultaneous open.
            self.state = State::SynReceived;
            let o = self.syn(true);
            out.push(o);
        }
    }

    /// The ACK field, window update and SACK blocks. Returns false when the segment
    /// should be dropped (it acknowledges something we never sent).
    fn process_ack(&mut self, s: &Segment, out: &mut Vec<Out>) -> bool {
        if lt(self.snd_max, s.ack) { self.ack_now = true; return false; }
        let now = now_ms();
        let old_wnd = self.snd_wnd;
        // Window update (RFC 9293 3.10.7.4, SND.WL1/WL2).
        if lt(self.snd_wl1, s.seq) || (self.snd_wl1 == s.seq && le(self.snd_wl2, s.ack)) {
            self.snd_wnd = (s.wnd as u32) << self.snd_shift;
            self.snd_wl1 = s.seq;
            self.snd_wl2 = s.ack;
        }
        // SACK scoreboard.
        let mut new_sack = false;
        if self.sack_ok {
            for &(a, b) in &s.opts.sacks {
                if !(lt(self.snd_una, b) && le(b, self.snd_max) && lt(a, b)) { continue; }
                let a = max_seq(a, self.snd_una);
                if self.sack_add(a, b) { new_sack = true; }
            }
        }
        if lt(self.snd_una, s.ack) {
            let acked = s.ack.wrapping_sub(self.snd_una);
            let data_acked = (acked as usize).min(self.tx.len());
            self.tx.drain(..data_acked);
            // RTT sample (Karn: only from segments never retransmitted).
            if let Some((seq, t)) = self.rtt_sample {
                if le(seq, s.ack) { self.rtt_sample = None; self.rtt_update(now.saturating_sub(t)); }
            }
            let prev_una = self.snd_una;
            self.snd_una = s.ack;
            if lt(self.snd_nxt, self.snd_una) { self.snd_nxt = self.snd_una; }
            self.scoreboard.retain_mut(|r| { if lt(r.0, s.ack) { r.0 = s.ack; } lt(r.0, r.1) });
            self.retries = 0;
            self.dupacks = 0;
            // Congestion control.
            if self.in_recovery {
                if le(self.recover, s.ack) {
                    self.in_recovery = false;
                    self.cwnd = self.ssthresh.min(self.pipe() + self.mss).max(self.mss);
                } else {
                    // Partial ACK (NewReno): retransmit the next hole now, deflate.
                    self.retransmit_at(s.ack, out);
                    self.cwnd = self.cwnd.saturating_sub(acked as usize).saturating_add(self.mss).max(self.mss);
                }
            } else if self.cwnd < self.ssthresh {
                self.cwnd += (acked as usize).min(2 * self.mss);
            } else {
                self.cwnd += (self.mss * self.mss / self.cwnd.max(1)).max(1);
            }
            self.cwnd = self.cwnd.min(MAX_BUF * 2);
            let _ = prev_una;
            self.rto_at = None;
            if self.snd_una != self.snd_max { self.arm_rto(); }
            if self.fin_acked() {
                match self.state {
                    State::FinWait1 => self.state = State::FinWait2,
                    State::Closing => { self.state = State::TimeWait; self.timewait_until = now + TIMEWAIT_MS; }
                    State::LastAck => { self.state = State::Closed; self.rto_at = None; }
                    _ => {}
                }
            }
        } else if s.ack == self.snd_una && self.snd_max != self.snd_una && s.data.is_empty() && s.flags & (SYN | FIN) == 0
            && (self.snd_wnd == old_wnd || new_sack)
        {
            // Duplicate ACK.
            self.dupacks += 1;
            if self.in_recovery {
                if !self.sack_ok { self.cwnd += self.mss; } // inflation (NewReno)
            } else if self.dupacks == 3 || (self.sack_ok && self.dupacks < 3 && self.sacked_bytes() >= 3 * self.mss) {
                if lt(self.recover, s.ack) || self.recover == self.iss {
                    self.ssthresh = (self.pipe() / 2).max(2 * self.mss);
                    self.cwnd = if self.sack_ok { self.ssthresh } else { self.ssthresh + 3 * self.mss };
                    self.recover = self.snd_max;
                    self.in_recovery = true;
                    self.high_rxt = self.snd_una;
                    self.retransmit_at(self.snd_una, out);
                }
            }
        }
        if self.snd_wnd > 0 { self.persist_at = None; self.persist_backoff = 0; }
        true
    }

    /// SACKed bytes above `seq`.
    fn sacked_above(&self, seq: u32) -> usize {
        self.scoreboard.iter().map(|&(s, e)| if le(e, seq) { 0 } else if lt(s, seq) { e.wrapping_sub(seq) as usize } else { e.wrapping_sub(s) as usize }).sum()
    }

    fn sacked_bytes(&self) -> usize { self.scoreboard.iter().map(|&(s, e)| e.wrapping_sub(s) as usize).sum() }

    /// Add [a, b) to the scoreboard; true if it covered anything new.
    fn sack_add(&mut self, mut a: u32, mut b: u32) -> bool {
        let before = self.sacked_bytes();
        let mut keep = Vec::with_capacity(self.scoreboard.len() + 1);
        for &(s, e) in &self.scoreboard {
            if lt(e, a) || lt(b, s) { keep.push((s, e)); } else { if lt(s, a) { a = s; } if lt(b, e) { b = e; } }
        }
        keep.push((a, b));
        keep.sort_by(|x, y| if lt(x.0, y.0) { core::cmp::Ordering::Less } else if x.0 == y.0 { core::cmp::Ordering::Equal } else { core::cmp::Ordering::Greater });
        self.scoreboard = keep;
        self.sacked_bytes() > before
    }

    fn is_sacked(&self, seq: u32) -> Option<u32> {
        self.scoreboard.iter().find(|&&(s, e)| le(s, seq) && lt(seq, e)).map(|r| r.1)
    }

    /// Resend one segment starting at `seq` (fast retransmit, partial ACKs, holes).
    fn retransmit_at(&mut self, seq: u32, out: &mut Vec<Out>) -> usize {
        let off = seq.wrapping_sub(self.snd_una) as usize;
        if off < self.tx.len() {
            let mut n = (self.tx.len() - off).min(self.mss);
            // Up to the next SACKed block.
            if let Some(&(s, _)) = self.scoreboard.iter().find(|&&(s, _)| lt(seq, s)) {
                n = n.min(s.wrapping_sub(seq) as usize);
            }
            if n == 0 { return 0; }
            let data: Vec<u8> = self.tx.range(off..off + n).copied().collect();
            let o = self.seg(seq, ACK | PSH, data);
            out.push(o);
            self.retransmits += 1;
            self.rtt_sample = None;
            self.arm_rto();
            if lt(self.high_rxt, seq.wrapping_add(n as u32)) { self.high_rxt = seq.wrapping_add(n as u32); }
            n
        } else if self.fin_seq == Some(seq) {
            let o = self.seg(seq, FIN | ACK, Vec::new());
            out.push(o);
            self.retransmits += 1;
            self.arm_rto();
            0
        } else {
            0
        }
    }

    fn receive_data(&mut self, seq: u32, data: &[u8]) {
        // Trim what we already have.
        let (mut seq, mut data) = (seq, data);
        if lt(seq, self.rcv_nxt) {
            let skip = self.rcv_nxt.wrapping_sub(seq) as usize;
            if skip >= data.len() { self.ack_now = true; return; }
            data = &data[skip..];
            seq = self.rcv_nxt;
        }
        let room = self.rcv_space();
        if seq == self.rcv_nxt {
            let take = data.len().min(room);
            if self.shut_rd {
                // shutdown(SHUT_RD): acknowledged and dropped.
            } else {
                self.rx.extend(&data[..take]);
            }
            self.rcv_nxt = self.rcv_nxt.wrapping_add(take as u32);
            let filled = self.drain_ooo();
            if filled || !self.ooo.is_empty() { self.ack_now = true; }
            self.unacked_segs += 1;
            if take >= self.mss.min(536) * 1 && self.unacked_segs >= 2 { self.ack_now = true; }
            if take < data.len() { self.ack_now = true; } // window full
            if !self.ack_now && self.delack_at.is_none() { self.delack_at = Some(now_ms() + DELACK_MS); }
        } else {
            // Out of order: keep what fits in the window.
            let off = seq.wrapping_sub(self.rcv_nxt) as usize;
            if off >= room { self.ack_now = true; return; }
            let n = data.len().min(room - off);
            self.ooo_insert(seq, &data[..n]);
            self.last_ooo = Some(seq);
            self.ack_now = true; // duplicate ACK with SACK blocks
        }
    }

    fn ooo_insert(&mut self, seq: u32, data: &[u8]) {
        // Cut the new data around existing blocks so the list stays disjoint.
        let mut pieces: Vec<(u32, Vec<u8>)> = alloc::vec![(seq, data.to_vec())];
        for (s, d) in &self.ooo {
            let e = s.wrapping_add(d.len() as u32);
            let mut next = Vec::new();
            for (ps, pd) in pieces {
                let pe = ps.wrapping_add(pd.len() as u32);
                if le(pe, *s) || le(e, ps) { next.push((ps, pd)); continue; }
                if lt(ps, *s) { next.push((ps, pd[..s.wrapping_sub(ps) as usize].to_vec())); }
                if lt(e, pe) { next.push((e, pd[e.wrapping_sub(ps) as usize..].to_vec())); }
            }
            pieces = next;
        }
        for p in pieces {
            if p.1.is_empty() { continue; }
            self.ooo_bytes += p.1.len();
            self.ooo.push(p);
        }
        let base = self.rcv_nxt;
        self.ooo.sort_by_key(|(s, _)| s.wrapping_sub(base));
    }

    /// Move out-of-order data that now follows rcv_nxt into the receive buffer.
    fn drain_ooo(&mut self) -> bool {
        let mut did = false;
        loop {
            let Some(pos) = self.ooo.iter().position(|(s, d)| le(*s, self.rcv_nxt) && lt(self.rcv_nxt, s.wrapping_add(d.len() as u32))) else {
                // Drop blocks entirely below rcv_nxt.
                let rn = self.rcv_nxt;
                let before = self.ooo.len();
                let mut freed = 0;
                self.ooo.retain(|(s, d)| { let keep = lt(rn, s.wrapping_add(d.len() as u32)); if !keep { freed += d.len(); } keep });
                self.ooo_bytes -= freed;
                if self.ooo.len() != before { did = true; }
                break;
            };
            let (s, d) = self.ooo.remove(pos);
            self.ooo_bytes -= d.len();
            let skip = self.rcv_nxt.wrapping_sub(s) as usize;
            if !self.shut_rd { self.rx.extend(&d[skip..]); }
            self.rcv_nxt = self.rcv_nxt.wrapping_add((d.len() - skip) as u32);
            did = true;
        }
        if self.ooo.is_empty() { self.last_ooo = None; }
        did
    }

    fn try_consume_fin(&mut self) {
        let Some(f) = self.peer_fin_seq else { return };
        if self.peer_fin || f != self.rcv_nxt { return; }
        self.peer_fin = true;
        self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
        self.ack_now = true;
        let now = now_ms();
        self.state = match self.state {
            State::Established => State::CloseWait,
            State::FinWait1 if self.fin_acked() => { self.timewait_until = now + TIMEWAIT_MS; State::TimeWait }
            State::FinWait1 => State::Closing,
            State::FinWait2 => { self.timewait_until = now + TIMEWAIT_MS; State::TimeWait }
            st => st,
        };
    }

    // ---------------- output ----------------

    /// Transmit what the windows allow (retransmissions in recovery first, then new
    /// data, then the FIN), and any ACK that is due.
    pub fn output(&mut self, out: &mut Vec<Out>) {
        let sending = matches!(self.state, State::Established | State::CloseWait | State::FinWait1 | State::LastAck | State::Closing);
        if sending {
            // SACK recovery: fill the holes below the recovery point.
            if self.in_recovery && self.sack_ok {
                let mut guard = 0;
                while self.pipe() < self.cwnd && guard < 64 {
                    guard += 1;
                    let mut seq = max_seq(self.high_rxt, self.snd_una);
                    while let Some(e) = self.is_sacked(seq) { seq = e; }
                    if !lt(seq, self.recover) || !lt(seq, self.snd_nxt) { break; }
                    // Only holes deemed lost (RFC 6675 IsLost: 3 segments' worth SACKed
                    // above them); later ones may simply still be in flight.
                    if self.sacked_above(seq) < 3 * self.mss { break; }
                    if self.retransmit_at(seq, out) == 0 { break; }
                }
            }
            let mut guard = 0;
            loop {
                guard += 1;
                if guard > 4096 { break; }
                // Skip ranges the peer already has (after a timeout's go-back-N).
                while lt(self.snd_nxt, self.snd_max) {
                    match self.is_sacked(self.snd_nxt) { Some(e) => self.snd_nxt = e, None => break }
                }
                let off = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
                if off >= self.tx.len() { break; }
                let unsent = self.tx.len() - off;
                let wnd_left = (self.snd_una.wrapping_add(self.snd_wnd)).wrapping_sub(self.snd_nxt) as i32;
                let wnd_left = if self.force_probe && wnd_left <= 0 { 1 } else { wnd_left.max(0) as usize };
                let cwnd_left = self.cwnd.saturating_sub(self.pipe());
                let retrans = lt(self.snd_nxt, self.snd_max);
                let mut n = unsent.min(wnd_left).min(self.mss);
                if !retrans || !self.in_recovery { n = n.min(cwnd_left.max(if self.force_probe { 1 } else { 0 })); }
                if retrans {
                    if let Some(&(s, _)) = self.scoreboard.iter().find(|&&(s, _)| lt(self.snd_nxt, s)) {
                        n = n.min(s.wrapping_sub(self.snd_nxt) as usize);
                    }
                    n = n.min(self.snd_max.wrapping_sub(self.snd_nxt) as usize).max(if n > 0 { 1 } else { 0 });
                }
                // Receiver-side silly window avoidance: don't send a runt into a
                // nearly closed window while data is in flight.
                if n < self.mss && n < unsent && self.snd_una != self.snd_max && !retrans && !self.force_probe { break; }
                if n == 0 { break; }
                self.force_probe = false;
                let seq = self.snd_nxt;
                let data: Vec<u8> = self.tx.range(off..off + n).copied().collect();
                let flags = if off + n == self.tx.len() { ACK | PSH } else { ACK };
                let o = self.seg(seq, flags, data);
                out.push(o);
                if retrans { self.retransmits += 1; } else if self.rtt_sample.is_none() { self.rtt_sample = Some((seq.wrapping_add(n as u32), now_ms())); }
                self.snd_nxt = self.snd_nxt.wrapping_add(n as u32);
                if lt(self.snd_max, self.snd_nxt) { self.snd_max = self.snd_nxt; }
                self.arm_rto();
            }
            // FIN once all data has gone out.
            if self.fin_queued && self.snd_nxt == self.data_end() && !self.fin_acked() {
                let fin = self.data_end();
                if self.fin_seq.is_none() || lt(self.snd_nxt, self.snd_max) || self.snd_max == fin {
                    let o = self.seg(fin, FIN | ACK, Vec::new());
                    out.push(o);
                    if self.fin_seq.is_some() { self.retransmits += 1; }
                    self.fin_seq = Some(fin);
                    self.snd_nxt = fin.wrapping_add(1);
                    if lt(self.snd_max, self.snd_nxt) { self.snd_max = self.snd_nxt; }
                    self.arm_rto();
                }
            }
            // Zero window with data waiting: probe it.
            if self.snd_wnd == 0 && self.tx_unsent() > 0 && self.snd_una == self.snd_max && self.persist_at.is_none() {
                self.persist_backoff = self.persist_backoff.max(self.rto_ms.max(RTO_MIN_MS));
                self.persist_at = Some(now_ms() + self.persist_backoff);
            }
        }
        if !self.synchronized() { return; }
        // Window update once the reader has made real room.
        let wnd_now = ((self.wnd_field() as u32) << self.rcv_shift) as usize;
        let grew = wnd_now >= self.last_wnd as usize + (2 * self.our_mss).min(self.rcvbuf / 2);
        let delack_due = self.delack_at.is_some_and(|t| now_ms() >= t);
        if self.ack_now || delack_due || grew {
            let o = self.seg(self.snd_nxt, ACK, Vec::new());
            out.push(o);
        }
    }

    /// Timers: retransmission, persist, delayed ACK, keepalive. Then `output`.
    pub fn timer(&mut self, out: &mut Vec<Out>) {
        let now = now_ms();
        if let Some(at) = self.rto_at {
            if now >= at {
                self.rto_at = None;
                self.retries += 1;
                self.rto_ms = (self.rto_ms * 2).min(RTO_MAX_MS);
                self.rtt_sample = None;
                match self.state {
                    State::SynSent => {
                        if self.retries > SYN_RETRIES { return self.fail(self.soft_err.unwrap_or(ETIMEDOUT)); }
                        let o = self.syn(false);
                        out.push(o);
                        self.retransmits += 1;
                        self.arm_rto();
                    }
                    State::SynReceived => {
                        if self.retries > SYNACK_RETRIES { return self.fail(ETIMEDOUT); }
                        let o = self.syn(true);
                        out.push(o);
                        self.retransmits += 1;
                        self.arm_rto();
                    }
                    _ if self.snd_una != self.snd_max => {
                        if self.retries > DATA_RETRIES { return self.fail(self.soft_err.unwrap_or(ETIMEDOUT)); }
                        self.ssthresh = (self.pipe() / 2).max(2 * self.mss);
                        self.cwnd = self.mss;
                        self.in_recovery = false;
                        self.dupacks = 0;
                        self.recover = self.snd_max;
                        self.snd_nxt = self.snd_una;
                        if self.state == State::Closed { return; }
                    }
                    _ => {}
                }
            }
        }
        if let Some(at) = self.persist_at {
            if now >= at {
                self.persist_at = None;
                if self.snd_wnd == 0 && self.tx_unsent() > 0 {
                    self.force_probe = true;
                    self.persist_backoff = (self.persist_backoff * 2).min(RTO_MAX_MS);
                }
            }
        }
        if self.ka.on && self.state == State::Established && self.snd_una == self.snd_max {
            let idle = now.saturating_sub(self.last_rx);
            let first = self.ka.idle_s as u64 * 1000;
            if idle >= first && now >= self.ka_next {
                if self.ka_probes >= self.ka.cnt { return self.fail(ETIMEDOUT); }
                self.ka_probes += 1;
                self.ka_next = now + self.ka.intvl_s.max(1) as u64 * 1000;
                // seq = SND.UNA - 1: the peer must answer with an ACK.
                let o = self.seg(self.snd_una.wrapping_sub(1), ACK, Vec::new());
                out.push(o);
            }
        } else {
            self.ka_next = 0;
        }
        self.output(out);
    }

    // ---------------- user calls ----------------

    /// Queue data for sending. Ok(None) = buffer full, try again later.
    pub fn queue(&mut self, data: &[u8]) -> Result<Option<usize>, i64> {
        if let Some(e) = self.err { return Err(e); }
        match self.state {
            State::Established | State::CloseWait if !self.fin_queued => {}
            State::SynSent | State::SynReceived => return Ok(None),
            State::Closed => return Err(ENOTCONN),
            _ => return Err(EPIPE),
        }
        let n = data.len().min(self.sndbuf.saturating_sub(self.tx.len()));
        if n == 0 && !data.is_empty() { return Ok(None); }
        self.tx.extend(&data[..n]);
        Ok(Some(n))
    }

    /// Ok(None) = no data yet; Ok(Some(0)) = end of stream.
    pub fn read(&mut self, out: &mut [u8], peek: bool) -> Result<Option<usize>, i64> {
        if !self.rx.is_empty() {
            let n = out.len().min(self.rx.len());
            if peek {
                for (o, b) in out.iter_mut().zip(self.rx.iter()) { *o = *b; }
            } else {
                for (o, b) in out.iter_mut().zip(self.rx.drain(..n)) { *o = b; }
            }
            return Ok(Some(n));
        }
        if self.peer_fin || self.shut_rd { return Ok(Some(0)); }
        match (self.state, self.err) {
            (State::Closed, Some(e)) => { self.err = None; Err(e) }
            (State::Closed, None) => Ok(Some(0)),
            _ => Ok(None),
        }
    }

    /// Does this connection have a timer running that needs prompt polling?
    pub fn timer_active(&self) -> bool {
        self.rto_at.is_some() || self.persist_at.is_some() || self.delack_at.is_some() || self.ack_now
            || self.state == State::TimeWait || self.force_probe
    }

    pub fn poll_state(&self) -> (bool, bool, bool) {
        let closed = self.state == State::Closed;
        let readable = !self.rx.is_empty() || self.peer_fin || closed || self.shut_rd || self.err.is_some();
        let writable = matches!(self.state, State::Established | State::CloseWait) && !self.fin_queued
            && self.tx.len() < self.sndbuf;
        (readable, writable || closed || self.err.is_some(), closed || self.peer_fin)
    }

    /// shutdown(SHUT_WR): send a FIN after the queued data.
    pub fn shutdown_write(&mut self) {
        match self.state {
            State::Established => { self.fin_queued = true; self.state = State::FinWait1; }
            State::CloseWait => { self.fin_queued = true; self.state = State::LastAck; }
            State::SynSent => self.state = State::Closed,
            _ => {}
        }
    }

    pub fn shutdown_read(&mut self) { self.shut_rd = true; self.rx.clear(); }

    /// close(): orderly release, or a reset when data the user never read is left
    /// (like Linux) or the caller wants an abort (SO_LINGER 0).
    pub fn close(&mut self, abort: bool, out: &mut Vec<Out>) {
        if (abort || !self.rx.is_empty() || self.ooo_bytes > 0) && self.synchronized() && self.state != State::TimeWait {
            let o = Out { seq: self.snd_nxt, ack: self.rcv_nxt, flags: RST | ACK, wnd: 0, opts: Vec::new(), data: Vec::new() };
            out.push(o);
            self.state = State::Closed;
            self.rto_at = None;
            return;
        }
        match self.state {
            State::Established | State::CloseWait => self.shutdown_write(),
            State::SynSent | State::SynReceived => { self.state = State::Closed; self.rto_at = None; }
            _ => {}
        }
    }

    /// A hard ICMP error (or the neighbour never answered): fail a connection still
    /// opening; for one that is open, remember it in case it times out.
    pub fn icmp_error(&mut self, e: i64) {
        match self.state {
            State::SynSent | State::SynReceived => self.fail(e),
            _ => self.soft_err = Some(e),
        }
    }

    /// struct tcp_info (the first 104 bytes: through tcpi_total_retrans).
    pub fn tcp_info(&self) -> Vec<u8> {
        let mut b = alloc::vec![0u8; 104];
        b[0] = self.state.linux();
        b[1] = if self.in_recovery { 3 } else { 0 }; // TCP_CA_Recovery / Open
        b[2] = self.retries.min(255) as u8;
        b[5] = (if self.sack_ok { 2 } else { 0 }) | (if self.rcv_shift > 0 { 4 } else { 0 }); // TCPI_OPT_SACK, _WSCALE
        b[6] = self.snd_shift | self.rcv_shift << 4;
        let put = |b: &mut Vec<u8>, off: usize, v: u64| b[off..off + 4].copy_from_slice(&(v.min(u32::MAX as u64) as u32).to_ne_bytes());
        put(&mut b, 8, self.rto_ms * 1000);
        put(&mut b, 12, DELACK_MS * 1000);
        put(&mut b, 16, self.mss as u64);
        put(&mut b, 20, self.our_mss as u64);
        put(&mut b, 24, (self.snd_max.wrapping_sub(self.snd_una) as u64).div_ceil(self.mss.max(1) as u64));
        put(&mut b, 28, (self.sacked_bytes() as u64).div_ceil(self.mss.max(1) as u64));
        put(&mut b, 60, (self.our_mss + 40) as u64);
        put(&mut b, 64, self.rcvbuf as u64);
        put(&mut b, 68, self.srtt.unwrap_or(0) * 1000);
        put(&mut b, 72, self.rttvar * 1000);
        put(&mut b, 76, self.ssthresh.min(u32::MAX as usize) as u64 / self.mss.max(1) as u64);
        put(&mut b, 80, (self.cwnd / self.mss.max(1)) as u64);
        put(&mut b, 84, self.our_mss as u64);
        put(&mut b, 88, 3);
        put(&mut b, 96, self.rcv_space() as u64);
        put(&mut b, 100, self.retransmits);
        b
    }
}

#[cfg(test)]
mod tests {
    //! Two connections wired back to back through a lossy, reordering "link".
    use super::*;

    fn cfg() -> Config { Config { mss: 1000, rcvbuf: 64 * 1024, sndbuf: 64 * 1024, ka: Keepalive::default() } }

    /// Segments as bytes, the way the stack would carry them (options included).
    fn wire(o: &Out) -> Vec<u8> { build(1, 2, o) }

    struct Pair { a: Tcb, b: Tcb, a2b: Vec<Vec<u8>>, b2a: Vec<Vec<u8>> }

    impl Pair {
        fn new() -> Pair {
            let mut a = Tcb::new(1000, cfg());
            let mut out = Vec::new();
            a.connect(&mut out);
            let syn = wire(&out.remove(0));
            let s = Segment::parse(&syn).unwrap();
            let mut out = Vec::new();
            let b = Tcb::accept_syn(5000, cfg(), &s, &mut out);
            let synack = wire(&out.remove(0));
            let mut out = Vec::new();
            a.input(&Segment::parse(&synack).unwrap(), &mut out);
            let mut p = Pair { a, b, a2b: out.iter().map(wire).collect(), b2a: Vec::new() };
            p.run(|_, _| true);
            p
        }
        /// Deliver until quiet; `keep(dir, n)` decides whether the n-th segment in a
        /// direction survives.
        fn run(&mut self, mut keep: impl FnMut(bool, usize) -> bool) {
            let (mut na, mut nb) = (0, 0);
            for _ in 0..10_000 {
                if self.a2b.is_empty() && self.b2a.is_empty() {
                    let mut o = Vec::new();
                    self.a.output(&mut o);
                    self.a2b.extend(o.iter().map(wire));
                    let mut o = Vec::new();
                    self.b.output(&mut o);
                    self.b2a.extend(o.iter().map(wire));
                    if self.a2b.is_empty() && self.b2a.is_empty() { return; }
                }
                for seg in core::mem::take(&mut self.a2b) {
                    na += 1;
                    if !keep(true, na) { continue; }
                    let mut o = Vec::new();
                    self.b.input(&Segment::parse(&seg).unwrap(), &mut o);
                    self.b.output(&mut o);
                    self.b2a.extend(o.iter().map(wire));
                }
                for seg in core::mem::take(&mut self.b2a) {
                    nb += 1;
                    if !keep(false, nb) { continue; }
                    let mut o = Vec::new();
                    self.a.input(&Segment::parse(&seg).unwrap(), &mut o);
                    self.a.output(&mut o);
                    self.a2b.extend(o.iter().map(wire));
                }
            }
        }
        fn expire(&mut self) {
            if let Some(t) = self.a.rto_at.as_mut() { *t = 0; }
            if let Some(t) = self.a.delack_at.as_mut() { *t = 0; }
            if let Some(t) = self.b.delack_at.as_mut() { *t = 0; }
            let mut o = Vec::new();
            self.a.timer(&mut o);
            self.a2b.extend(o.iter().map(wire));
            let mut o = Vec::new();
            self.b.timer(&mut o);
            self.b2a.extend(o.iter().map(wire));
        }
        fn read_all_b(&mut self) -> Vec<u8> {
            let mut v = alloc::vec![0u8; 1 << 20];
            let n = self.b.read(&mut v, false).unwrap().unwrap_or(0);
            v.truncate(n);
            v
        }
    }

    fn pattern(n: usize) -> Vec<u8> { (0..n).map(|i| (i * 7 + i / 251) as u8).collect() }

    #[test_case]
    fn tcp_handshake_negotiates_options() {
        let p = Pair::new();
        assert!(p.a.established() && p.b.established());
        assert!(p.a.sack_ok && p.b.sack_ok);
        assert_eq!((p.a.snd_shift, p.a.rcv_shift), (OUR_WSCALE, OUR_WSCALE));
        assert_eq!(p.a.mss, 1000);
        // The scaled window: 64 KiB of buffer advertised as 512 units of 128.
        assert_eq!(p.a.snd_wnd as usize, 64 * 1024);
    }

    #[test_case]
    fn tcp_out_of_order_and_sack_recovery() {
        let mut p = Pair::new();
        let data = pattern(20_000);
        p.a.queue(&data).unwrap();
        // Lose the 3rd and 7th data segments once: the receiver queues what follows,
        // SACKs it, and the sender fills only the holes.
        let mut seen = 0;
        p.run(|a2b, _| { if a2b { seen += 1; !(seen == 3 || seen == 7) } else { true } });
        p.expire();
        p.run(|_, _| true);
        let got = p.read_all_b();
        assert_eq!(got.len(), data.len());
        assert!(got == data, "data corrupted");
        assert!(p.a.retransmits >= 2 && p.a.retransmits <= 4, "{} retransmits", p.a.retransmits);
        assert!(p.b.ooo.is_empty());
    }

    #[test_case]
    fn tcp_fast_retransmit_without_sack() {
        let mut p = Pair::new();
        p.a.sack_ok = false;
        p.b.sack_ok = false;
        let data = pattern(30_000);
        p.a.queue(&data).unwrap();
        let mut seen = 0;
        p.run(|a2b, _| { if a2b { seen += 1; seen != 2 } else { true } });
        // Recovered by duplicate ACKs alone (no timeout fired).
        assert_eq!(p.b.rx.len(), data.len());
        assert!(p.a.ssthresh < usize::MAX / 2, "no congestion response");
        assert!(p.read_all_b() == data);
    }

    #[test_case]
    fn tcp_shutdown_both_ways() {
        let mut p = Pair::new();
        p.a.queue(b"hello").unwrap();
        p.a.shutdown_write();
        p.run(|_, _| true);
        p.expire();
        p.run(|_, _| true);
        assert_eq!(p.b.state, State::CloseWait);
        assert_eq!(p.read_all_b(), b"hello");
        let mut buf = [0u8; 4];
        assert_eq!(p.b.read(&mut buf, false), Ok(Some(0)), "EOF after the FIN");
        assert!(p.b.queue(b"bye").is_ok(), "the other direction stays open");
        p.run(|_, _| true);
        p.expire();
        p.run(|_, _| true);
        let mut buf = [0u8; 8];
        assert_eq!(p.a.read(&mut buf, false), Ok(Some(3)));
        let mut o = Vec::new();
        p.b.close(false, &mut o);
        p.b2a.extend(o.iter().map(wire));
        p.run(|_, _| true);
        assert_eq!(p.b.state, State::Closed);
        assert_eq!(p.a.state, State::TimeWait);
    }

    #[test_case]
    fn tcp_keepalive_gives_up() {
        let mut p = Pair::new();
        p.a.ka = Keepalive { on: true, idle_s: 0, intvl_s: 0, cnt: 2 };
        for _ in 0..3 {
            p.a.ka_next = 0;
            let mut o = Vec::new();
            p.a.timer(&mut o);
            assert!(o.iter().any(|s| s.seq == p.a.snd_una.wrapping_sub(1)) || p.a.state == State::Closed);
            // The peer's answers are lost.
        }
        assert_eq!(p.a.state, State::Closed);
        assert_eq!(p.a.err, Some(ETIMEDOUT));
    }

    #[test_case]
    fn tcp_zero_window_is_probed() {
        let mut p = Pair::new();
        p.b.rcvbuf = 4000;
        let data = pattern(10_000);
        p.a.queue(&data).unwrap();
        p.run(|_, _| true);
        assert_eq!(p.b.rx.len(), 4000);
        assert_eq!(p.a.snd_wnd, 0);
        // The reader drains; the window update gets the rest moving.
        let mut got = p.read_all_b();
        for _ in 0..20 {
            p.run(|_, _| true);
            p.expire();
            if let Some(t) = p.a.persist_at.as_mut() { *t = 0; }
            p.run(|_, _| true);
            got.extend(p.read_all_b());
            if got.len() == data.len() { break; }
        }
        assert!(got == data);
    }
}
