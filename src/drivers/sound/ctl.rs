//! /dev/snd/controlC<n>: ALSA's control interface. Card info, the PCM devices (what
//! `aplay -l` lists), and the mixer elements: "Master Playback Volume" (stereo, the
//! codec's DAC amplifier steps, with a dB scale TLV) and "Master Playback Switch".
//! No events are ever generated (SUBSCRIBE_EVENTS is accepted; read() would block).
use super::pcm::cstr;
use super::Card;
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user};
use crate::vfs::file::{File, FileOps, PollState};
use crate::vfs::Result;
use alloc::sync::Arc;

const CTL_VERSION: u32 = 0x0002_0009;

const IOCTL_PVERSION: u64 = 0x80045500;
const IOCTL_CARD_INFO: u64 = 0x81785501;
const IOCTL_ELEM_LIST: u64 = 0xc0505510;
const IOCTL_ELEM_INFO: u64 = 0xc1105511;
const IOCTL_ELEM_READ: u64 = 0xc4c85512;
const IOCTL_ELEM_WRITE: u64 = 0xc4c85513;
const IOCTL_ELEM_LOCK: u64 = 0x40405514;
const IOCTL_ELEM_UNLOCK: u64 = 0x40405515;
const IOCTL_SUBSCRIBE_EVENTS: u64 = 0xc0045516;
const IOCTL_TLV_READ: u64 = 0xc008551a;
const IOCTL_PCM_NEXT_DEVICE: u64 = 0x80045530;
const IOCTL_PCM_INFO: u64 = 0xc1205531;
const IOCTL_PCM_PREFER_SUBDEVICE: u64 = 0x40045532;
const IOCTL_HWDEP_NEXT_DEVICE: u64 = 0xc0045520;
const IOCTL_RAWMIDI_NEXT_DEVICE: u64 = 0xc0045540;
const IOCTL_UMP_NEXT_DEVICE: u64 = 0xc0045543;
const IOCTL_POWER_STATE: u64 = 0x800455d1;

const IFACE_MIXER: i32 = 2;
const TYPE_BOOLEAN: i32 = 1;
const TYPE_INTEGER: i32 = 2;
const ACCESS_READ: u32 = 1;
const ACCESS_WRITE: u32 = 2;
const ACCESS_TLV_READ: u32 = 0x10;
const TLV_DB_SCALE: u32 = 1;
const TLV_DB_SCALE_MUTE: u32 = 0x10000;

#[repr(C)]
#[derive(Clone, Copy)]
struct CardInfo {
    card: i32,
    _pad: i32,
    id: [u8; 16],
    driver: [u8; 16],
    name: [u8; 32],
    longname: [u8; 80],
    reserved: [u8; 16],
    mixername: [u8; 80],
    components: [u8; 128],
}
const _: () = assert!(core::mem::size_of::<CardInfo>() == 376);

#[repr(C)]
#[derive(Clone, Copy)]
struct ElemId { numid: u32, iface: i32, device: u32, subdevice: u32, name: [u8; 44], index: u32 }
const _: () = assert!(core::mem::size_of::<ElemId>() == 64);

#[repr(C)]
#[derive(Clone, Copy)]
struct ElemList { offset: u32, space: u32, used: u32, count: u32, pids: u64, reserved: [u8; 56] }
const _: () = assert!(core::mem::size_of::<ElemList>() == 80);

#[repr(C)]
#[derive(Clone, Copy)]
struct ElemInfo { id: ElemId, ty: i32, access: u32, count: u32, owner: i32, value: [i64; 16], reserved: [u8; 64] }
const _: () = assert!(core::mem::size_of::<ElemInfo>() == 272);

#[repr(C)]
#[derive(Clone, Copy)]
struct ElemValue { id: ElemId, indirect: u32, _pad: u32, value: [i64; 128], reserved: [u8; 128] }
const _: () = assert!(core::mem::size_of::<ElemValue>() == 1224);

/// The card's elements: (numid, name).
fn elements(card: &Card) -> alloc::vec::Vec<(u32, &'static str)> {
    let mut v = alloc::vec::Vec::new();
    if card.mixer.volume_range().is_some() { v.push((1, "Master Playback Volume")); }
    v.push((2, "Master Playback Switch"));
    v
}

fn name_of(id: &ElemId) -> &[u8] { let n = id.name.iter().position(|&b| b == 0).unwrap_or(44); &id.name[..n] }

/// Resolve an id (by numid, else by interface + name + index) to a numid.
fn lookup(card: &Card, id: &ElemId) -> Result<(u32, &'static str)> {
    elements(card).into_iter()
        .find(|&(n, name)| if id.numid != 0 { n == id.numid } else { id.iface == IFACE_MIXER && id.index == 0 && name_of(id) == name.as_bytes() })
        .ok_or(ENOENT)
}

fn full_id(numid: u32, name: &str) -> ElemId {
    ElemId { numid, iface: IFACE_MIXER, device: 0, subdevice: 0, name: cstr(name), index: 0 }
}

pub struct CtlFile { pub card: Arc<Card> }

impl FileOps for CtlFile {
    fn read(&self, f: &File, _buf: &mut [u8], _pos: &mut u64) -> Result<usize> {
        if f.nonblock() { return Err(EAGAIN); }
        // No events, ever: wait for a signal.
        let wq = crate::sync::WaitQueue::new();
        wq.wait_event_interruptible(|| false).map_err(|_| ERESTARTSYS)?;
        Ok(0)
    }

    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        let card = &self.card;
        match cmd {
            IOCTL_PVERSION => { write_user(arg, CTL_VERSION)?; Ok(0) }
            IOCTL_CARD_INFO => {
                write_user(arg, CardInfo {
                    card: card.index as i32, _pad: 0, id: cstr(&card.id), driver: cstr(card.driver), name: cstr(&card.name),
                    longname: cstr(&card.longname), reserved: [0; 16], mixername: cstr(&card.mixername), components: cstr(&card.components),
                })?;
                Ok(0)
            }
            IOCTL_ELEM_LIST => {
                let mut l: ElemList = read_user(arg)?;
                let els = elements(card);
                l.count = els.len() as u32;
                l.used = 0;
                for (i, &(numid, name)) in els.iter().enumerate().skip(l.offset as usize) {
                    if l.used >= l.space { break; }
                    write_user(l.pids + 64 * (i as u64 - l.offset as u64), full_id(numid, name))?;
                    l.used += 1;
                }
                write_user(arg, l)?;
                Ok(0)
            }
            IOCTL_ELEM_INFO => {
                let mut info: ElemInfo = read_user(arg)?;
                let (numid, name) = lookup(card, &info.id)?;
                info.id = full_id(numid, name);
                info.count = 2;
                info.owner = -1;
                info.value = [0; 16];
                if numid == 1 {
                    let (steps, _, _) = card.mixer.volume_range().ok_or(ENOENT)?;
                    info.ty = TYPE_INTEGER;
                    info.access = ACCESS_READ | ACCESS_WRITE | ACCESS_TLV_READ;
                    info.value[0] = 0;
                    info.value[1] = steps as i64;
                    info.value[2] = 1;
                } else {
                    info.ty = TYPE_BOOLEAN;
                    info.access = ACCESS_READ | ACCESS_WRITE;
                    info.value[0] = 0;
                    info.value[1] = 1;
                }
                write_user(arg, info)?;
                Ok(0)
            }
            IOCTL_ELEM_READ | IOCTL_ELEM_WRITE => {
                let mut v: ElemValue = read_user(arg)?;
                let (numid, name) = lookup(card, &v.id)?;
                let (mut vol, mut on) = card.mixer.volume();
                if cmd == IOCTL_ELEM_WRITE {
                    let (old_vol, old_on) = (vol, on);
                    for ch in 0..2 {
                        if numid == 1 { vol[ch] = v.value[ch].max(0) as u32; } else { on[ch] = v.value[ch] != 0; }
                    }
                    card.mixer.set_volume(vol, on);
                    let (nv, non) = card.mixer.volume();
                    v.id = full_id(numid, name);
                    write_user(arg, v)?;
                    let _changed = nv != old_vol || non != old_on;
                    return Ok(0);
                }
                v.id = full_id(numid, name);
                v.value = [0; 128];
                for ch in 0..2 { v.value[ch] = if numid == 1 { vol[ch] as i64 } else { on[ch] as i64 }; }
                write_user(arg, v)?;
                Ok(0)
            }
            IOCTL_ELEM_LOCK | IOCTL_ELEM_UNLOCK => Ok(0),
            IOCTL_SUBSCRIBE_EVENTS => {
                let v: i32 = read_user(arg)?;
                if v < 0 { write_user(arg, 0i32)?; }
                Ok(0)
            }
            IOCTL_TLV_READ => {
                let numid: u32 = read_user(arg)?;
                let len: u32 = read_user(arg + 4)?;
                if numid != 1 { return Err(ENXIO); }
                let (_, min, step) = card.mixer.volume_range().ok_or(ENXIO)?;
                if len < 16 { return Err(ENOMEM); }
                write_user(arg + 8, [TLV_DB_SCALE, 8, min as u32, step as u32 | TLV_DB_SCALE_MUTE])?;
                Ok(0)
            }
            IOCTL_PCM_NEXT_DEVICE => {
                let cur: i32 = read_user(arg)?;
                write_user(arg, if cur < card.pcm.device as i32 { card.pcm.device as i32 } else { -1 })?;
                Ok(0)
            }
            IOCTL_PCM_INFO => {
                let mut info: super::pcm::PcmInfo = read_user(arg)?;
                if info.device != card.pcm.device || info.stream != 0 || info.subdevice > 0 { return Err(ENOENT); }
                info = card.pcm.info();
                write_user(arg, info)?;
                Ok(0)
            }
            IOCTL_PCM_PREFER_SUBDEVICE => Ok(0),
            IOCTL_HWDEP_NEXT_DEVICE | IOCTL_RAWMIDI_NEXT_DEVICE | IOCTL_UMP_NEXT_DEVICE => { write_user(arg, -1i32)?; Ok(0) }
            IOCTL_POWER_STATE => { write_user(arg, 0i32)?; Ok(0) }
            _ => Err(ENOTTY),
        }
    }

    fn poll(&self, _f: &File) -> PollState { (false, false, false) }
    fn seekable(&self) -> bool { false }
}
