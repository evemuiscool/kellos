//! The kernel's random numbers: one cryptographic generator behind getrandom,
//! /dev/random, /dev/urandom, AT_RANDOM and everything in the kernel that wants one.
//!
//! - A pool (a SHA-256 chain) takes in whatever is hard to predict: the CPU's RDSEED and
//!   RDRAND, the jitter in how long the CPU takes over the same work, the time of every
//!   interrupt, and what programs write to /dev/random.
//! - The output is ChaCha20 with a key made from the pool. Every request replaces the
//!   key first ("fast key erasure"), so somebody who reads the kernel's memory later
//!   can't work out what was handed out before. The key is remade from the pool every
//!   minute, more often just after boot.
//!
//! No source is trusted alone: they are hashed together, so a bad one can't spoil the
//! rest. `init` gathers enough before the first program runs. If it could not (no RDRAND
//! and a clock too coarse to measure with), getrandom and /dev/random wait until enough
//! has come in.
use crate::net::wifi::crypto::sha256;
use crate::sync::percpu::{cpu_id, MAX_CPUS};
use crate::sync::SpinLock;
use crate::syscall::errno::*;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

struct State { key: [u8; 32], pool: [u8; 32], seeded_at: Option<u64> }

/// A leaf lock, held for a few block operations; usable in interrupt handlers.
static STATE: SpinLock<State> = SpinLock::new(State { key: [0; 32], pool: [0; 32], seeded_at: None });

/// Enough unpredictable input has gone in for keys.
static READY: AtomicBool = AtomicBool::new(false);

/// Interrupt times, stirred without a lock; hashed into the pool at each reseed.
static IRQ_POOL: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static IRQ_COUNT: AtomicU64 = AtomicU64::new(0);
/// Interrupts that count as enough on their own: 256 bits at a very careful 1/64 bit each.
const IRQS_ENOUGH: u64 = 256 * 64;

fn tsc() -> u64 { unsafe { core::arch::x86_64::_rdtsc() } }

// ---------------- ChaCha20 (RFC 8439's block function) ----------------

/// Key stream block `counter`. The nonce words are the RFC's.
pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: [u32; 3]) -> [u8; 64] {
    let mut s = [0u32; 16];
    s[..4].copy_from_slice(&[0x61707865, 0x3320646e, 0x79622d32, 0x6b206574]);
    for (w, k) in s[4..12].iter_mut().zip(key.chunks_exact(4)) { *w = u32::from_le_bytes(k.try_into().unwrap()); }
    s[12] = counter;
    s[13..].copy_from_slice(&nonce);
    let mut x = s;
    let mut quarter = |a: usize, b: usize, c: usize, d: usize| {
        x[a] = x[a].wrapping_add(x[b]); x[d] = (x[d] ^ x[a]).rotate_left(16);
        x[c] = x[c].wrapping_add(x[d]); x[b] = (x[b] ^ x[c]).rotate_left(12);
        x[a] = x[a].wrapping_add(x[b]); x[d] = (x[d] ^ x[a]).rotate_left(8);
        x[c] = x[c].wrapping_add(x[d]); x[b] = (x[b] ^ x[c]).rotate_left(7);
    };
    for _ in 0..10 {
        quarter(0, 4, 8, 12); quarter(1, 5, 9, 13); quarter(2, 6, 10, 14); quarter(3, 7, 11, 15);
        quarter(0, 5, 10, 15); quarter(1, 6, 11, 12); quarter(2, 7, 8, 13); quarter(3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for (o, (x, s)) in out.chunks_exact_mut(4).zip(x.iter().zip(s)) { o.copy_from_slice(&x.wrapping_add(s).to_le_bytes()); }
    out
}

// ---------------- sources ----------------

fn has_rdrand() -> bool { core::arch::x86_64::__cpuid(1).ecx & 1 << 30 != 0 }
fn has_rdseed() -> bool {
    core::arch::x86_64::__cpuid(0).eax >= 7 && core::arch::x86_64::__cpuid_count(7, 0).ebx & 1 << 18 != 0
}

/// One value from the CPU's generator. Both instructions may have nothing right now.
fn rdrand() -> Option<u64> {
    for _ in 0..10 {
        let (v, ok): (u64, u8);
        unsafe { core::arch::asm!("rdrand {}", "setc {}", out(reg) v, out(reg_byte) ok, options(nomem, nostack)) };
        if ok != 0 { return Some(v); }
    }
    None
}
fn rdseed() -> Option<u64> {
    for _ in 0..10 {
        let (v, ok): (u64, u8);
        unsafe { core::arch::asm!("rdseed {}", "setc {}", out(reg) v, out(reg_byte) ok, options(nomem, nostack)) };
        if ok != 0 { return Some(v); }
        core::hint::spin_loop();
    }
    None
}

/// Does RDRAND work? Some AMD CPUs return all ones, successfully, for ever.
fn rdrand_works() -> bool {
    if !has_rdrand() { return false; }
    let first = rdrand();
    first.is_some() && (0..7).all(|_| { let v = rdrand(); v.is_some() && v != first })
}

/// What the CPU gives (zeros where it has nothing): hashed with the rest, never used bare.
fn hardware() -> [u64; 8] {
    let (rand, seed) = (has_rdrand(), has_rdseed());
    core::array::from_fn(|i| if i < 4 { if rand { rdrand() } else { None } } else if seed { rdseed() } else { None }.unwrap_or(0))
}

/// Time the same work over and over: caches, pipelines, interrupts and, in a virtual
/// machine, the host make the low bits of each time vary. Returns the times hashed, and
/// whether enough of them varied. A time only counts if it, its change and the change of
/// that all differ from the one before (jitterentropy's test for a stuck clock); four are
/// taken for each bit wanted.
fn jitter() -> ([u8; 32], bool) {
    const WANTED: u32 = 256 * 4;
    let mut mem = [0u64; 128];
    let (mut h, mut good) = ([0u8; 32], 0);
    let (mut last, mut d1, mut d2) = (tsc(), 0u64, 0u64);
    for _ in 0..WANTED * 8 {
        for i in 0..mem.len() {
            let at = i * 17 % 128;
            unsafe { core::ptr::write_volatile(&mut mem[at], core::ptr::read_volatile(&mem[at]).wrapping_add(last)) };
        }
        let now = tsc();
        let d = now.wrapping_sub(last);
        let (n1, n2) = (d.wrapping_sub(d1), d.wrapping_sub(d1).wrapping_sub(d2));
        h = sha256(&[&h, &now.to_le_bytes(), &mem[(now % 128) as usize].to_le_bytes()]);
        if d != 0 && n1 != 0 && n2 != 0 { good += 1; }
        (last, d1, d2) = (now, d, n1);
        if good == WANTED { return (h, true); }
    }
    (h, false)
}

/// An interrupt came in: its time goes into this CPU's word. Called for every one, so
/// this is a few instructions and no lock.
#[inline]
pub fn irq(vector: u8) {
    let w = &IRQ_POOL[cpu_id()];
    let x = w.load(Ordering::Relaxed) ^ tsc() ^ (vector as u64) << 56;
    w.store(x.rotate_left(23).wrapping_mul(0x9E37_79B9_7F4A_7C15), Ordering::Relaxed);
    IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Stir `data` into the pool. It can only help, whoever it comes from.
pub fn mix(data: &[u8]) {
    let digest = sha256(&[data]); // the long part, without the lock
    let mut s = STATE.lock();
    s.pool = sha256(&[&s.pool, &digest, &tsc().to_le_bytes()]);
}

/// At least 32 bytes from a source trusted to be random (the host's, virtio-rng): enough
/// for keys by themselves.
pub fn seed(data: &[u8]) {
    mix(data);
    STATE.lock().reseed(crate::time::monotonic_ns());
    if !READY.swap(true, Ordering::Release) { crate::serial_println!("[random] ready: seeded by a device"); }
}

// ---------------- the generator ----------------

impl State {
    /// A new key, out of the old one and the pool.
    fn reseed(&mut self, now: u64) {
        let hw = hardware().map(u64::to_le_bytes);
        let irqs: [[u8; 8]; MAX_CPUS] = core::array::from_fn(|i| IRQ_POOL[i].load(Ordering::Relaxed).to_le_bytes());
        self.pool = sha256(&[&self.pool, hw.as_flattened(), irqs.as_flattened(), &tsc().to_le_bytes()]);
        self.key = sha256(&[b"key", &self.key, &self.pool]);
        // The pool moves on, so it doesn't tell the key.
        self.pool = sha256(&[b"pool", &self.pool]);
        self.seeded_at = Some(now);
    }

    fn reseed_if_due(&mut self) {
        let now = crate::time::monotonic_ns();
        let every = if now < 60_000_000_000 { 5_000_000_000 } else { 60_000_000_000 };
        if self.seeded_at.is_none_or(|t| now.saturating_sub(t) >= every) { self.reseed(now); }
    }

    /// Replace the key; returns 32 more bytes of the old key's stream.
    fn step(&mut self) -> [u8; 32] {
        self.reseed_if_due();
        let b = chacha20_block(&self.key, 0, [0; 3]);
        self.key.copy_from_slice(&b[..32]);
        b[32..].try_into().unwrap()
    }
}

/// Random bytes, good enough for keys once `ready`. Any context.
pub fn fill(out: &mut [u8]) {
    let mut one = STATE.lock().step();
    if out.len() <= 32 {
        out.copy_from_slice(&one[..out.len()]);
    } else {
        // A stream of its own, made without the lock. (The counter alone covers 256 GiB.)
        for (i, o) in out.chunks_mut(64).enumerate() {
            o.copy_from_slice(&chacha20_block(&one, i as u32, [(i as u64 >> 32) as u32, 0, 0])[..o.len()]);
        }
    }
    wipe(&mut one);
}

pub fn u64() -> u64 {
    let mut b = [0; 8];
    fill(&mut b);
    u64::from_le_bytes(b)
}

pub fn u32() -> u32 { u64() as u32 }

/// Overwrite a secret (a plain fill of memory nobody reads again is optimised away).
fn wipe(b: &mut [u8]) { for b in b { unsafe { core::ptr::write_volatile(b, 0) }; } }

/// Gather enough for keys, if this machine has it to give.
fn gather() -> bool {
    let (times, varied) = jitter();
    mix(&times);
    let cpu = rdrand_works();
    let ready = varied || cpu || IRQ_COUNT.load(Ordering::Relaxed) >= IRQS_ENOUGH;
    STATE.lock().reseed(crate::time::monotonic_ns());
    if ready && !READY.swap(true, Ordering::Release) {
        crate::serial_println!("[random] ready: CPU generator {}, timing jitter {}", if cpu { "yes" } else { "no" }, if varied { "yes" } else { "no" });
    }
    ready
}

/// Seed the generator. Early in boot, once the clock runs: no heap needed.
pub fn init() {
    if !gather() { crate::serial_println!("[random] not ready: no CPU generator and a coarse clock; waiting for interrupts"); }
}

pub fn ready() -> bool { READY.load(Ordering::Acquire) }

/// Sleep until the generator is fit for keys: EINTR if a signal comes first, EAGAIN at
/// once with `nonblock`. After a normal boot it always is.
pub fn wait_ready(nonblock: bool) -> Result<(), i64> {
    while !ready() {
        if nonblock { return Err(EAGAIN); }
        if gather() { break; }
        if crate::process::signal_pending() { return Err(EINTR); }
        crate::timer::msleep_interruptible(50);
    }
    Ok(())
}

// ---------------- for programs ----------------

const GRND_NONBLOCK: u64 = 1;
const GRND_RANDOM: u64 = 2;
const GRND_INSECURE: u64 = 4;

pub fn sys_getrandom(buf: u64, len: u64, flags: u64) -> Result<u64, i64> {
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0 { return Err(EINVAL); }
    if flags & (GRND_RANDOM | GRND_INSECURE) == GRND_RANDOM | GRND_INSECURE { return Err(EINVAL); }
    if flags & GRND_INSECURE == 0 { wait_ready(flags & GRND_NONBLOCK != 0)?; }
    let len = len.min(i32::MAX as u64);
    let (mut done, mut page) = (0, [0u8; 1024]);
    let mut r = Ok(());
    while done < len {
        let n = (len - done).min(page.len() as u64);
        fill(&mut page[..n as usize]);
        r = crate::syscall::copy_to_user(buf.wrapping_add(done), &page[..n as usize]);
        if r.is_err() { break; }
        done += n;
        // Up to 256 bytes always arrive whole; a long request may be cut short.
        if done % 4096 == 0 {
            if crate::process::signal_pending() { break; }
            crate::process::cond_resched();
        }
    }
    wipe(&mut page);
    if done == 0 { r?; }
    Ok(done)
}

/// A version 4 UUID.
pub fn uuid() -> String {
    let mut b = [0u8; 16];
    fill(&mut b);
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let mut s = String::new();
    for (i, b) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) { s.push('-'); }
        s.push_str(&alloc::format!("{:02x}", b));
    }
    s
}

/// /proc/sys/kernel/random/boot_id: one UUID for as long as the system is up.
pub fn boot_id() -> String {
    static ID: spin::Once<String> = spin::Once::new();
    ID.call_once(uuid).clone()
}
