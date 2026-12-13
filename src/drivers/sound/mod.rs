//! Sound: Intel HD Audio controllers (hda.rs) as ALSA cards, with Linux's device
//! interfaces so unmodified programs play sound:
//!
//! - /dev/snd/controlC<n> (ctl.rs): card and PCM info, the "Master" mixer controls
//! - /dev/snd/pcmC<n>D0p (pcm.rs): playback, as alsa-lib's "hw" plugin expects
//! - /dev/dsp, /dev/mixer (oss.rs): OSS, for `cat file.raw > /dev/dsp` and old programs
//! - /proc/asound/{cards,pcm,version}
//!
//! The card's driver name ("RustOS-HDA") has no alsa-lib card file, so alsa-lib's
//! "default" device is plughw (format/rate conversion in alsa-lib, no dmix).
//! One playback stream per card; ALSA and OSS take turns (EBUSY while it is open).
pub mod ctl;
pub mod hda;
pub mod oss;
pub mod params;
pub mod pcm;

use crate::sync::SpinLockNoIrq;
use pcm::PcmOps;
use crate::vfs::file::FileOps;
use crate::vfs::Result;
use crate::syscall::errno::*;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// ALSA's character major; minors: control card*32, playback PCM card*32 + 16 + device.
pub const ALSA_MAJOR: u32 = 116;
/// OSS's: mixer card*16, dsp card*16 + 3.
pub const OSS_MAJOR: u32 = 14;

pub struct Card {
    pub index: usize,
    pub id: String,
    pub driver: &'static str,
    pub name: String,
    pub longname: String,
    pub mixername: String,
    pub components: String,
    pub pcm: Arc<pcm::Substream>,
    pub hda: Arc<hda::Hda>,
}

static CARDS: SpinLockNoIrq<Vec<Arc<Card>>> = SpinLockNoIrq::new(Vec::new());

pub fn cards() -> Vec<Arc<Card>> { CARDS.lock().clone() }
pub fn card(i: usize) -> Option<Arc<Card>> { CARDS.lock().get(i).cloned() }

/// Find and set up the sound cards; register the devices. Returns a summary.
pub fn init() -> String {
    static DONE: spin::Once<String> = spin::Once::new();
    DONE.call_once(|| {
        let _ = crate::vfs::chrdev::register(ALSA_MAJOR, "alsa", open_alsa);
        let _ = crate::vfs::chrdev::register(OSS_MAJOR, "sound", oss::open);
        let mut found = Vec::new();
        for d in crate::pci::scan().into_iter().filter(hda::is_hda) {
            let h = match hda::Hda::probe(d) {
                Ok(Some(h)) => h,
                Ok(None) => { crate::serial_println!("[sound] {:04x}:{:04x}: no analog outputs (HDMI only?), skipped", d.vendor, d.device); continue; }
                Err(e) => { crate::serial_println!("[sound] {:04x}:{:04x}: {}", d.vendor, d.device, e); continue; }
            };
            let Some((buf, size)) = hda::alloc_buffer(&h) else { crate::serial_println!("[sound] no DMA memory"); continue };
            let index = CARDS.lock().len();
            let base = match d.vendor { 0x8086 => "Intel", 0x1022 | 0x1002 => "Generic", 0x10DE => "NVidia", _ => "HDA" };
            let id = if CARDS.lock().iter().any(|c| c.id == base) { format!("{}_{}", base, index) } else { String::from(base) };
            let ops: Arc<dyn pcm::PcmOps> = h.clone();
            let s = Arc::new(pcm::Substream::new(index, 0, format!("{} Analog", h.codec_name), ops, buf, size));
            h.substream.call_once(|| s.clone());
            let name = format!("HD-Audio {}", base);
            let irq = h.irq_desc.lock().clone();
            let card = Arc::new(Card {
                index,
                id,
                driver: "RustOS-HDA",
                longname: format!("{} at {:#x} {}", name, d.bar_address(0).unwrap_or(0), irq),
                name,
                mixername: h.codec_name.clone(),
                components: format!("HDA:{:08x}", h.codec_vendor),
                pcm: s,
                hda: h.clone(),
            });
            crate::serial_println!("[sound] card {}: {} ({}), {}; outputs {}; rates {:?}", index, card.longname, card.mixername,
                irq, h.describe_paths(), h.caps().rates);
            let _ = crate::vfs::devfs::add_char_node(&format!("snd/controlC{}", index), 0o666, ALSA_MAJOR, (index * 32) as u32);
            let _ = crate::vfs::devfs::add_char_node(&format!("snd/pcmC{}D0p", index), 0o666, ALSA_MAJOR, (index * 32 + 16) as u32);
            let (mixer, dsp) = if index == 0 { (String::from("mixer"), String::from("dsp")) } else { (format!("mixer{}", index), format!("dsp{}", index)) };
            let _ = crate::vfs::devfs::add_char_node(&mixer, 0o666, OSS_MAJOR, (index * 16) as u32);
            let _ = crate::vfs::devfs::add_char_node(&dsp, 0o666, OSS_MAJOR, (index * 16 + 3) as u32);
            found.push(format!("card {} {}", index, card.mixername));
            CARDS.lock().push(card);
        }
        if found.is_empty() { String::from("no sound cards") } else { found.join(", ") }
    }).clone()
}

fn open_alsa(minor: u32) -> Result<Arc<dyn FileOps>> {
    let card = card((minor / 32) as usize).ok_or(ENODEV)?;
    match minor % 32 {
        0 => Ok(Arc::new(ctl::CtlFile { card })),
        16 => pcm::open(card.pcm.clone()),
        _ => Err(ENODEV),
    }
}

/// /proc/asound/cards
pub fn proc_cards() -> Vec<u8> {
    let mut s = String::new();
    for c in cards() {
        s += &format!("{:>2} [{:<15}]: {} - {}\n                      {}\n", c.index, c.id, c.driver, c.name, c.longname);
    }
    if s.is_empty() { s = String::from("--- no soundcards ---\n"); }
    s.into_bytes()
}

/// /proc/asound/pcm
pub fn proc_pcm() -> Vec<u8> {
    let mut s = String::new();
    for c in cards() {
        s += &format!("{:02}-{:02}: {} : {} : playback 1\n", c.index, c.pcm.device, c.pcm.id, c.pcm.id);
    }
    s.into_bytes()
}

/// /proc/asound/version
pub fn proc_version() -> Vec<u8> { b"Advanced Linux Sound Architecture Driver Version k6.12.0 (rust-os).\n".to_vec() }
