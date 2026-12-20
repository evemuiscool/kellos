//! ioctls of 32-bit Linux programs whose structures hold longs, pointers or times: the
//! argument is converted, the 64-bit command run on a copy, and the result converted
//! back. Everything else has one layout for both and goes through as it is, NVIDIA's
//! commands included (its driver uses 64-bit fields for pointers throughout).
//!
//! The command's number encodes its structure's size, so the 32-bit commands differ
//! from the 64-bit ones and can't be mistaken for them.
use super::{native, Scratch};
use crate::syscall::errno::*;
use crate::syscall::{nr, read_user, user_bytes, write_user, copy_to_user, SysResult};
use alloc::vec::Vec;

/// One field, or run of them, of a structure, in the order they come.
#[derive(Clone, Copy)]
enum F {
    /// Bytes that are the same in both.
    Same(usize),
    /// `n` unsigned longs, sizes or pointers: 4 bytes / 8 bytes.
    Long(usize),
    /// `n` signed longs, times included.
    Slong(usize),
    /// Padding only the 64-bit structure has.
    Pad64(usize),
    /// Padding only the 32-bit structure has.
    Pad32(usize),
}
use F::*;

fn widen(l: &[F], b: &[u8]) -> Vec<u8> {
    let (mut out, mut at) = (Vec::new(), 0);
    for f in l {
        match *f {
            Same(n) => { out.extend_from_slice(&b[at..at + n]); at += n; }
            Long(n) | Slong(n) => for _ in 0..n {
                let v = u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
                let v = if matches!(f, Slong(_)) { v as i32 as i64 as u64 } else { v as u64 };
                out.extend_from_slice(&v.to_le_bytes());
                at += 4;
            },
            Pad64(n) => out.resize(out.len() + n, 0),
            Pad32(n) => at += n,
        }
    }
    out
}

fn narrow(l: &[F], b: &[u8]) -> Vec<u8> {
    let (mut out, mut at) = (Vec::new(), 0);
    for f in l {
        match *f {
            Same(n) => { out.extend_from_slice(&b[at..at + n]); at += n; }
            Long(n) | Slong(n) => for _ in 0..n { out.extend_from_slice(&b[at..at + 4]); at += 8; },
            Pad64(n) => at += n,
            Pad32(n) => out.resize(out.len() + n, 0),
        }
    }
    out
}

/// (32-bit size, 64-bit size).
const fn sizes(l: &[F]) -> (usize, usize) {
    let (mut a, mut b, mut i) = (0, 0, 0);
    while i < l.len() {
        match l[i] {
            Same(n) => { a += n; b += n; }
            Long(n) | Slong(n) => { a += 4 * n; b += 8 * n; }
            Pad64(n) => b += n,
            Pad32(n) => a += n,
        }
        i += 1;
    }
    (a, b)
}

/// A command whose argument only needs its fields resized.
struct Conv { cmd32: u32, cmd64: u64, layout: &'static [F] }

// ---- ALSA (include/uapi/sound/asound.h) ----
const HW_PARAMS: &[F] = &[Same(536), Long(1), Same(64)]; // fifo_size
const SW_PARAMS: &[F] = &[Same(12), Pad64(4), Long(7), Same(8), Same(56)];
const TS: F = Slong(2);
/// (reserved: 36 bytes of 32-bit padding, 20 of 64-bit.)
const PCM_STATUS: &[F] = &[Same(4), Pad64(4), TS, TS, Long(2), Slong(1), Long(3), Same(8), TS, TS, Same(4), Same(20), Pad32(16)];
/// flags, then status and control, each in a 64-byte union.
const SYNC_PTR: &[F] = &[Same(4), Pad64(4), Same(8), Long(1), TS, Same(4), Pad64(4), TS, Pad64(8), Pad32(32), Long(2), Pad64(48), Pad32(56)];
const CHANNEL_INFO: &[F] = &[Same(4), Pad64(4), Slong(1), Same(8)];
const XFERI: &[F] = &[Slong(1), Long(2)];
const ELEM_LIST: &[F] = &[Same(16), Long(1), Same(50), Pad32(2), Pad64(6)];
const ELEM_INFO: &[F] = &[Same(64), Same(16), Slong(3), Pad64(104), Pad32(116), Same(64)];
const ELEM_VALUE: &[F] = &[Same(64), Same(4), Pad64(4), Slong(128), Same(128)];

const CONVS: &[Conv] = &[
    Conv { cmd32: 0xc25c_4110, cmd64: 0xc260_4110, layout: HW_PARAMS }, // HW_REFINE
    Conv { cmd32: 0xc25c_4111, cmd64: 0xc260_4111, layout: HW_PARAMS },
    Conv { cmd32: 0xc068_4113, cmd64: 0xc088_4113, layout: SW_PARAMS },
    Conv { cmd32: 0x806c_4120, cmd64: 0x8098_4120, layout: PCM_STATUS },
    Conv { cmd32: 0xc06c_4124, cmd64: 0xc098_4124, layout: PCM_STATUS }, // STATUS_EXT
    Conv { cmd32: 0x8004_4121, cmd64: 0x8008_4121, layout: &[Slong(1)] }, // DELAY
    Conv { cmd32: 0xc084_4123, cmd64: 0xc088_4123, layout: SYNC_PTR },
    Conv { cmd32: 0x8010_4132, cmd64: 0x8018_4132, layout: CHANNEL_INFO },
    Conv { cmd32: 0x4004_4146, cmd64: 0x4008_4146, layout: &[Long(1)] }, // REWIND
    Conv { cmd32: 0x4004_4149, cmd64: 0x4008_4149, layout: &[Long(1)] }, // FORWARD
    Conv { cmd32: 0x400c_4150, cmd64: 0x4018_4150, layout: XFERI }, // WRITEI_FRAMES
    Conv { cmd32: 0x800c_4151, cmd64: 0x8018_4151, layout: XFERI }, // READI_FRAMES
    Conv { cmd32: 0xc048_5510, cmd64: 0xc050_5510, layout: ELEM_LIST },
    Conv { cmd32: 0xc110_5511, cmd64: 0xc110_5511, layout: ELEM_INFO },
    Conv { cmd32: 0xc2c4_5512, cmd64: 0xc4c8_5512, layout: ELEM_VALUE }, // ELEM_READ
    Conv { cmd32: 0xc2c4_5513, cmd64: 0xc4c8_5513, layout: ELEM_VALUE }, // ELEM_WRITE
    // ---- frame buffer ----
    Conv { cmd32: 0x4602, cmd64: 0x4602, layout: &[Same(16), Long(1), Same(28), Pad64(4), Long(1), Same(14), Pad32(2), Pad64(2)] }, // FBIOGET_FSCREENINFO
    // ---- block devices: the size of a pointer is in their numbers, not their argument ----
    Conv { cmd32: 0x8004_1272, cmd64: 0x8008_1272, layout: &[Same(8)] }, // BLKGETSIZE64
    Conv { cmd32: 0x1260, cmd64: 0x1260, layout: &[Long(1)] }, // BLKGETSIZE
];

const _: () = {
    // Each 32-bit layout is as long as its command number says; so is each 64-bit one.
    let mut i = 0;
    while i < CONVS.len() {
        let c = &CONVS[i];
        let (a, b) = sizes(c.layout);
        let (want32, want64) = ((c.cmd32 as usize >> 16) & 0x3fff, (c.cmd64 as usize >> 16) & 0x3fff);
        assert!(c.cmd32 & 0xffff == 0x1272 || ((want32 == 0 || a == want32) && (want64 == 0 || b == want64)));
        i += 1;
    }
};

pub fn ioctl(fd: u32, cmd: u32, arg: u32) -> SysResult {
    let call = |cmd: u64, arg: u64| native(nr::IOCTL, [fd as u64, cmd, arg, 0, 0, 0]);
    if let Some(c) = CONVS.iter().find(|c| c.cmd32 == cmd) {
        let (n32, n64) = sizes(c.layout);
        let mut s = Scratch::new()?;
        let p = s.put_bytes(&widen(c.layout, &user_bytes(arg as u64, n32 as u64)?))?;
        let r = call(c.cmd64, p);
        // Back even after an error: WRITEI_FRAMES reports it in the structure too.
        if r.is_ok() || cmd & 0xffff == 0x4150 { copy_to_user(arg as u64, &narrow(c.layout, &user_bytes(p, n64 as u64)?))?; }
        return r;
    }
    match cmd {
        SIOCGIFCONF => ifconf(fd, arg),
        // rtentry has pointers; these are for configuring the network, which has 64-bit tools.
        0x890B | 0x890C => Err(ENOTTY), // SIOCADDRT, SIOCDELRT
        // struct ifreq: 32 bytes, 40 in 64-bit programs (its union holds a struct with
        // longs). What the kernel uses of it is in the first 32.
        0x8910..=0x8951 | 0x8970..=0x897f | 0x89a0..=0x89a3 | 0x89b0..=0x89b1 if is_ip_socket(fd) => {
            let mut s = Scratch::new()?;
            let b: [u8; 32] = read_user(arg as u64)?;
            let p = s.alloc(40)?;
            write_user(p, b)?;
            write_user(p + 32, 0u64)?;
            let r = call(cmd as u64, p)?;
            write_user(arg as u64, read_user::<[u8; 32]>(p)?)?;
            Ok(r)
        }
        _ => call(cmd as u64, arg as u64),
    }
}

/// On an IP socket, where 0x89xx commands take an ifreq (a terminal has none of them).
fn is_ip_socket(fd: u32) -> bool { crate::vfs::syscalls::socket_of(fd as u64).is_ok() }

const SIOCGIFCONF: u32 = 0x8912;

/// SIOCGIFCONF: { int len; pointer } and an array of ifreq.
fn ifconf(fd: u32, arg: u32) -> SysResult {
    let [len, buf]: [u32; 2] = read_user(arg as u64)?;
    let n = (len as i32).max(0) as u64 / 32;
    let mut s = Scratch::new()?;
    let room = n.min(1024) * 40;
    let arr = if buf != 0 { s.alloc(room)? } else { 0 };
    let c = s.put([room, arr])?;
    native(nr::IOCTL, [fd as u64, SIOCGIFCONF as u64, c, 0, 0, 0])?;
    let got = read_user::<u32>(c)? as u64 / 40;
    if buf != 0 {
        for i in 0..got { write_user(buf as u64 + i * 32, read_user::<[u8; 32]>(arr + i * 40)?)?; }
    }
    write_user(arg as u64, got as u32 * 32)?;
    Ok(0)
}

#[test_case]
fn layouts_convert_both_ways() {
    for c in CONVS {
        let (n32, n64) = sizes(c.layout);
        // Small values: a byte that lands in padding is lost, the others must survive.
        let b: Vec<u8> = (0..n32).map(|i| if i % 4 == 0 { (i / 4 % 100) as u8 + 1 } else { 0 }).collect();
        let w = widen(c.layout, &b);
        assert_eq!(w.len(), n64, "{:#x}", c.cmd32);
        let back = narrow(c.layout, &w);
        assert_eq!(back.len(), n32, "{:#x}", c.cmd32);
        assert_eq!(widen(c.layout, &back), w, "{:#x}", c.cmd32);
    }
    // snd_pcm_status: avail (32-bit offset 32) is at 64 in the 64-bit structure.
    let mut b = alloc::vec![0u8; 108];
    b[32] = 77;
    assert_eq!(widen(PCM_STATUS, &b)[64], 77);
    // snd_pcm_sync_ptr: hw_ptr 12 -> 16, appl_ptr 68 -> 72.
    let mut b = alloc::vec![0u8; 132];
    (b[12], b[68]) = (5, 6);
    let w = widen(SYNC_PTR, &b);
    assert_eq!((w[16], w[72]), (5, 6));
}
