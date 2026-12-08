//! Minimal TCP (RFC 793): active and passive open (three-way handshake), in-order
//! receive (out-of-order segments are dropped and re-ACKed, the peer retransmits),
//! sending within the peer's window, go-back-N retransmission with exponential
//! backoff, and both close directions. No SACK, no congestion control
//! beyond the peer's window: plenty for a NATed virtual network.
use super::{checksum, local_ip, Ip, PROTO_TCP};
use crate::syscall::errno::*;
use crate::task::timer;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;

const MSS: usize = 1460;
const RX_CAP: usize = 64 * 1024;
const TX_CAP: usize = 64 * 1024;
const RTO_INITIAL_MS: u64 = 500;
const MAX_RETRIES: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State { Closed, SynSent, SynReceived, Established, FinWait1, FinWait2, CloseWait, Closing, LastAck, TimeWait }

pub struct Segment<'a> { pub seq: u32, pub ack: u32, pub flags: u8, pub wnd: u16, pub data: &'a [u8], pub mss: Option<u16> }

impl<'a> Segment<'a> {
    pub fn parse(t: &'a [u8]) -> Segment<'a> {
        let off = ((t[12] >> 4) as usize * 4).clamp(20, t.len());
        let mut mss = None;
        let mut i = 20;
        while i < off {
            match t[i] {
                0 => break,
                1 => i += 1,
                2 if i + 4 <= off => { mss = Some(u16::from_be_bytes([t[i + 2], t[i + 3]])); i += 4; }
                _ => { let l = *t.get(i + 1).unwrap_or(&0) as usize; if l < 2 { break; } i += l; }
            }
        }
        Segment {
            seq: u32::from_be_bytes(t[4..8].try_into().unwrap()),
            ack: u32::from_be_bytes(t[8..12].try_into().unwrap()),
            flags: t[13],
            wnd: u16::from_be_bytes([t[14], t[15]]),
            data: &t[off..],
            mss,
        }
    }
}

/// A segment to transmit (ports and addresses are added by the caller).
pub struct Out { pub seq: u32, pub ack: u32, pub flags: u8, pub wnd: u16, pub data: Vec<u8> }

pub fn build(sport: u16, dport: u16, seq: u32, ack: u32, flags: u8, wnd: u16, data: &[u8], dst: Ip) -> Vec<u8> {
    let syn = flags & SYN != 0;
    let hlen = if syn { 24 } else { 20 };
    let mut t = Vec::with_capacity(hlen + data.len());
    t.extend_from_slice(&sport.to_be_bytes());
    t.extend_from_slice(&dport.to_be_bytes());
    t.extend_from_slice(&seq.to_be_bytes());
    t.extend_from_slice(&ack.to_be_bytes());
    t.push(((hlen / 4) as u8) << 4);
    t.push(flags);
    t.extend_from_slice(&wnd.to_be_bytes());
    t.extend_from_slice(&[0, 0, 0, 0]); // checksum, urgent pointer
    if syn { t.extend_from_slice(&[2, 4]); t.extend_from_slice(&(MSS as u16).to_be_bytes()); }
    t.extend_from_slice(data);
    let len = (t.len() as u16).to_be_bytes();
    let c = checksum(&[&local_ip(), &dst, &[0, PROTO_TCP], &len, &t]);
    t[16..18].copy_from_slice(&c.to_be_bytes());
    t
}

/// a < b in sequence space
fn lt(a: u32, b: u32) -> bool { (a.wrapping_sub(b) as i32) < 0 }
fn le(a: u32, b: u32) -> bool { a == b || lt(a, b) }

pub struct Tcb {
    pub state: State,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    peer_wnd: u32,
    peer_mss: usize,
    /// Bytes from snd_una onwards: sent-but-unacknowledged, then not yet sent.
    tx: VecDeque<u8>,
    rx: VecDeque<u8>,
    fin_queued: bool,
    fin_sent: bool,
    peer_fin: bool,
    rto_ms: u64,
    rto_at: Option<u64>,
    retries: u32,
    timewait_until: u64,
    err: Option<i64>,
    ack_due: bool,
    last_wnd: u16,
}

impl Tcb {
    pub fn new(iss: u32) -> Tcb {
        Tcb {
            state: State::Closed, iss, snd_una: iss, snd_nxt: iss, rcv_nxt: 0, peer_wnd: 0, peer_mss: 536,
            tx: VecDeque::new(), rx: VecDeque::new(), fin_queued: false, fin_sent: false, peer_fin: false,
            rto_ms: RTO_INITIAL_MS, rto_at: None, retries: 0, timewait_until: 0, err: None, ack_due: false, last_wnd: 0,
        }
    }

    pub fn established(&self) -> bool { self.state == State::Established }
    pub fn finished(&self) -> bool {
        self.state == State::Closed || (self.state == State::TimeWait && timer::ticks() >= self.timewait_until)
    }

    fn wnd(&self) -> u16 { (RX_CAP - self.rx.len()).min(65535) as u16 }

    fn seg(&mut self, seq: u32, flags: u8, data: Vec<u8>) -> Out {
        let wnd = self.wnd();
        self.last_wnd = wnd;
        Out { seq, ack: if flags & ACK != 0 { self.rcv_nxt } else { 0 }, flags, wnd, data }
    }

    fn arm_timer(&mut self) {
        if self.rto_at.is_none() { self.rto_at = Some(timer::ticks() + timer::ms_to_ticks(self.rto_ms)); }
    }

    fn fail(&mut self, e: i64) {
        self.err = Some(e);
        self.state = State::Closed;
        self.rto_at = None;
    }

    pub fn connect(&mut self) {
        self.state = State::SynSent;
        self.snd_nxt = self.iss.wrapping_add(1);
        self.rto_at = None;
        // The SYN itself is sent by output()/timer() via the SynSent state.
        self.rto_at = Some(0); // fire immediately
    }

    /// Passive open: a SYN arrived at a listening socket. Queues the SYN-ACK.
    pub fn accept_syn(iss: u32, syn: &Segment, out: &mut Vec<Out>) -> Tcb {
        let mut t = Tcb::new(iss);
        t.state = State::SynReceived;
        t.rcv_nxt = syn.seq.wrapping_add(1);
        t.snd_nxt = iss.wrapping_add(1);
        t.peer_wnd = syn.wnd as u32;
        t.peer_mss = syn.mss.map(|m| m as usize).unwrap_or(536).min(MSS);
        out.push(t.syn_ack());
        t.arm_timer();
        t
    }

    fn syn_ack(&mut self) -> Out { self.seg(self.iss, SYN | ACK, Vec::new()) }

    pub fn connect_result(&self) -> Result<Option<()>, i64> {
        match self.state {
            State::SynSent => Ok(None),
            State::Closed => Err(self.err.unwrap_or(ECONNREFUSED)),
            _ => Ok(Some(())),
        }
    }

    pub fn input(&mut self, s: &Segment, out: &mut Vec<Out>) {
        if s.flags & RST != 0 {
            if self.state == State::SynSent {
                if s.flags & ACK != 0 && s.ack == self.snd_nxt { self.fail(ECONNREFUSED); }
            } else if self.state != State::Closed && le(self.rcv_nxt, s.seq) {
                self.fail(ECONNRESET);
            }
            return;
        }
        if self.state == State::SynSent {
            if s.flags & (SYN | ACK) == SYN | ACK && s.ack == self.snd_nxt {
                self.rcv_nxt = s.seq.wrapping_add(1);
                self.snd_una = s.ack;
                self.peer_wnd = s.wnd as u32;
                self.peer_mss = s.mss.map(|m| m as usize).unwrap_or(536).min(MSS);
                self.state = State::Established;
                self.rto_at = None;
                self.retries = 0;
                self.rto_ms = RTO_INITIAL_MS;
                let a = self.seg(self.snd_nxt, ACK, Vec::new());
                out.push(a);
            }
            return;
        }
        if self.state == State::Closed { return; }
        if self.state == State::SynReceived {
            if s.flags & SYN != 0 && s.flags & ACK == 0 {
                out.push(self.syn_ack()); // our SYN-ACK was lost: the client resent its SYN
                return;
            }
            if s.flags & ACK == 0 || s.ack != self.snd_nxt { return; }
            self.snd_una = s.ack;
            self.peer_wnd = s.wnd as u32;
            self.state = State::Established;
            self.rto_at = None;
            self.retries = 0;
            self.rto_ms = RTO_INITIAL_MS;
            // fall through: the handshake ACK may already carry data
        }

        if s.flags & ACK != 0 && lt(self.snd_una, s.ack) && le(s.ack, self.snd_nxt) {
            let mut acked = s.ack.wrapping_sub(self.snd_una) as usize;
            let fin_acked = self.fin_sent && s.ack == self.snd_nxt;
            if fin_acked { acked -= 1; }
            let acked = acked.min(self.tx.len());
            self.tx.drain(..acked);
            self.snd_una = s.ack;
            self.retries = 0;
            self.rto_ms = RTO_INITIAL_MS;
            self.rto_at = None;
            if self.snd_una != self.snd_nxt { self.arm_timer(); }
            if fin_acked {
                self.state = match self.state {
                    State::FinWait1 => State::FinWait2,
                    State::Closing => { self.timewait_until = timer::ticks() + timer::ms_to_ticks(1000); State::TimeWait }
                    State::LastAck => State::Closed,
                    st => st,
                };
            }
        }
        if s.flags & ACK != 0 { self.peer_wnd = s.wnd as u32; }

        // Data, in order only.
        let mut fin_ok = false;
        if s.seq == self.rcv_nxt {
            let room = RX_CAP - self.rx.len();
            let take = if self.peer_fin { 0 } else { s.data.len().min(room) };
            self.rx.extend(&s.data[..take]);
            self.rcv_nxt = self.rcv_nxt.wrapping_add(take as u32);
            if !s.data.is_empty() { self.ack_due = true; }
            fin_ok = take == s.data.len();
        } else if !s.data.is_empty() || s.flags & FIN != 0 {
            self.ack_due = true; // duplicate or out of order: re-ACK what we have
        }
        if s.flags & FIN != 0 && fin_ok && !self.peer_fin {
            self.peer_fin = true;
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            self.ack_due = true;
            self.state = match self.state {
                State::Established => State::CloseWait,
                State::FinWait1 => State::Closing,
                State::FinWait2 => { self.timewait_until = timer::ticks() + timer::ms_to_ticks(1000); State::TimeWait }
                st => st,
            };
        }
    }

    /// Transmit new data / FIN allowed by the window, and any pending ACK.
    pub fn output(&mut self, out: &mut Vec<Out>) {
        match self.state {
            State::Established | State::CloseWait | State::FinWait1 | State::LastAck | State::Closing => {}
            _ => {
                if self.ack_due && !matches!(self.state, State::Closed | State::SynSent | State::SynReceived) {
                    self.ack_due = false;
                    let a = self.seg(self.snd_nxt, ACK, Vec::new());
                    out.push(a);
                }
                return;
            }
        }
        loop {
            let in_flight = self.snd_nxt.wrapping_sub(self.snd_una) as usize - self.fin_sent as usize;
            let unsent = self.tx.len().saturating_sub(in_flight);
            let window_left = (self.peer_wnd as usize).saturating_sub(in_flight);
            let n = unsent.min(window_left).min(self.peer_mss);
            if n == 0 { break; }
            let data: Vec<u8> = self.tx.range(in_flight..in_flight + n).copied().collect();
            let seq = self.snd_nxt;
            let o = self.seg(seq, ACK | PSH, data);
            out.push(o);
            self.snd_nxt = self.snd_nxt.wrapping_add(n as u32);
            self.ack_due = false;
            self.arm_timer();
        }
        let in_flight = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
        if self.fin_queued && !self.fin_sent && in_flight == self.tx.len() {
            let seq = self.snd_nxt;
            let o = self.seg(seq, FIN | ACK, Vec::new());
            out.push(o);
            self.snd_nxt = self.snd_nxt.wrapping_add(1);
            self.fin_sent = true;
            self.ack_due = false;
            self.arm_timer();
        }
        // Window update after the reader made room, or a pending ACK.
        if self.ack_due || (self.last_wnd < 4 * MSS as u16 && self.wnd() >= 4 * MSS as u16) {
            self.ack_due = false;
            let a = self.seg(self.snd_nxt, ACK, Vec::new());
            out.push(a);
        }
    }

    /// Retransmission timer: go back to the oldest unacknowledged byte.
    pub fn timer(&mut self, out: &mut Vec<Out>) {
        let Some(at) = self.rto_at else { return };
        if timer::ticks() < at { return; }
        if self.retries >= MAX_RETRIES { self.fail(ETIMEDOUT); return; }
        self.retries += 1;
        if self.retries > 1 { self.rto_ms = (self.rto_ms * 2).min(30_000); }
        self.rto_at = None;
        if self.state == State::SynSent {
            let o = Out { seq: self.iss, ack: 0, flags: SYN, wnd: self.wnd(), data: Vec::new() };
            out.push(o);
            self.arm_timer();
            return;
        }
        if self.state == State::SynReceived {
            let o = self.syn_ack();
            out.push(o);
            self.arm_timer();
            return;
        }
        // Go-back-N: resend everything from snd_una (output() does the sending).
        self.snd_nxt = self.snd_una;
        self.fin_sent = false;
        if self.peer_wnd == 0 { self.peer_wnd = 1; } // zero-window probe
    }

    /// Queue data for sending. Ok(None) = buffer full, try again later.
    pub fn queue(&mut self, data: &[u8]) -> Result<Option<usize>, i64> {
        if let Some(e) = self.err { return Err(e); }
        match self.state {
            State::Established | State::CloseWait => {}
            State::SynSent => return Ok(None),
            State::Closed => return Err(ENOTCONN),
            _ => return Err(EPIPE),
        }
        let n = data.len().min(TX_CAP - self.tx.len());
        if n == 0 && !data.is_empty() { return Ok(None); }
        self.tx.extend(&data[..n]);
        Ok(Some(n))
    }

    /// Ok(None) = no data yet; Ok(Some(0)) = end of stream.
    pub fn read(&mut self, out: &mut [u8]) -> Result<Option<usize>, i64> {
        if !self.rx.is_empty() {
            let n = out.len().min(self.rx.len());
            for (o, b) in out.iter_mut().zip(self.rx.drain(..n)) { *o = b; }
            return Ok(Some(n));
        }
        if self.peer_fin { return Ok(Some(0)); }
        match (self.state, self.err) {
            (State::Closed, Some(e)) => Err(e),
            (State::Closed, None) => Ok(Some(0)),
            (State::SynSent, _) => Ok(None),
            _ => Ok(None),
        }
    }

    /// Does this connection have a timer running (retransmission, delayed ACK, TIME_WAIT)?
    pub fn timer_active(&self) -> bool {
        self.rto_at.is_some() || self.ack_due || self.state == State::TimeWait
    }

    pub fn poll_state(&self) -> (bool, bool, bool) {
        let closed = self.state == State::Closed;
        let readable = !self.rx.is_empty() || self.peer_fin || (closed && self.state != State::SynSent);
        let writable = matches!(self.state, State::Established | State::CloseWait) && self.tx.len() < TX_CAP;
        (readable, writable || closed, closed || self.peer_fin)
    }

    pub fn close(&mut self) {
        match self.state {
            State::Established => { self.fin_queued = true; self.state = State::FinWait1; }
            State::CloseWait => { self.fin_queued = true; self.state = State::LastAck; }
            State::SynSent | State::SynReceived => self.state = State::Closed,
            _ => {}
        }
    }
}
