//! The files Intel's firmware comes in: a header and records of type, length and data
//! (padded to 4 bytes). Nothing in them is trusted to have the length it claims.
use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

const API: u32 = 29;
const CAPA: u32 = 30;
const SECTION: u32 = 19;
const VERSIONS: u32 = 48;
/// The loader of the AX210's firmware, which the boot ROM starts.
const LOADER: u32 = 52;
const HW_TYPE: u32 = 58;
const SKU: u32 = 64;

/// Section "offsets" that only separate: the two processors' sections, and those from
/// what stays in host memory.
const NEXT_CPU: u32 = 0xFFFF_CCCC;
const NEXT_PAGING: u32 = 0xAAAA_BBBB;
const NEXT_PNVM: u32 = 0xDDDD_EEEE;

/// The most sections of one kind the hardware takes.
pub const MAX_SECTIONS: usize = 64;

pub struct Firmware<'a> {
    pub name: String,
    /// For the lower MAC processor, the upper one, and paged in from host memory.
    pub lmac: Vec<&'a [u8]>,
    pub umac: Vec<&'a [u8]>,
    pub paging: Vec<&'a [u8]>,
    pub loader: &'a [u8],
    capa: [u32; 8],
    /// group, command, version of the command, version of its answer
    versions: Vec<[u8; 4]>,
}

fn le32(b: &[u8], at: usize) -> Option<u32> { Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().unwrap())) }
fn le16(b: &[u8], at: usize) -> Option<u16> { Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().unwrap())) }

/// The records of a file; ends at one that doesn't fit.
fn records(mut b: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    core::iter::from_fn(move || {
        let (kind, len) = (le32(b, 0)?, le32(b, 4)? as usize);
        let data = b.get(8..8usize.checked_add(len)?)?;
        b = b.get(8 + len.next_multiple_of(4)..).unwrap_or(&[]);
        Some((kind, data))
    })
}

impl<'a> Firmware<'a> {
    pub fn parse(file: &'a [u8]) -> Result<Firmware<'a>, String> {
        if le32(file, 0) != Some(0) || file.get(4..8) != Some(b"IWL\n") || file.len() < 88 { return Err(String::from("not an Intel WiFi firmware file")); }
        let name = file[8..72].split(|b| *b == 0).next().unwrap();
        let mut f = Firmware { name: String::from_utf8_lossy(name).into_owned(), lmac: vec![], umac: vec![], paging: vec![], loader: &[], capa: [0; 8], versions: vec![] };
        let mut part = 0;
        for (kind, data) in records(&file[88..]) {
            match kind {
                SECTION => {
                    let Some(at) = le32(data, 0) else { return Err(String::from("damaged firmware file")) };
                    match at {
                        NEXT_CPU | NEXT_PAGING => part += 1,
                        _ => match part { 0 => &mut f.lmac, 1 => &mut f.umac, _ => &mut f.paging }.push(&data[4..]),
                    }
                }
                LOADER => f.loader = data,
                CAPA => if let (Some(i), Some(bits)) = (le32(data, 0), le32(data, 4)) {
                    if let Some(c) = f.capa.get_mut(i as usize) { *c = bits; }
                },
                VERSIONS => f.versions.extend(data.chunks_exact(4).map(|v| [v[1], v[0], v[2], v[3]])),
                API => {}
                _ => {}
            }
        }
        for s in [&f.lmac, &f.umac, &f.paging] {
            if s.is_empty() || s.len() > MAX_SECTIONS || s.iter().any(|s| s.is_empty()) { return Err(format!("damaged firmware file ({}, {} and {} sections)", f.lmac.len(), f.umac.len(), f.paging.len())); }
        }
        Ok(f)
    }

    pub fn has(&self, capability: usize) -> bool { self.capa.get(capability / 32).is_some_and(|c| c >> (capability % 32) & 1 != 0) }

    /// Versions of a command and of its answer (or notification); 0xFF or 0: not said.
    pub fn version(&self, group: u8, cmd: u8) -> Option<(u8, u8)> {
        self.versions.iter().find(|v| v[0] == group && v[1] == cmd).map(|v| (v[2], v[3]))
    }
}

/// Find the calibration ("PNVM") for a card in its file: for the three SKU words the
/// firmware reported, the MAC's and the radio's type. Its two parts are handed over as one.
pub fn calibration(file: &[u8], sku: [u32; 3], mac: u16, radio: u16) -> Option<Vec<u8>> {
    let mut ours = false;
    let mut matches = false;
    let mut parts: Vec<&[u8]> = vec![];
    for (kind, data) in records(file) {
        match kind {
            SKU => {
                if matches && parts.len() == 2 { break; }
                ours = (0..3).all(|i| le32(data, 4 * i) == Some(sku[i]));
                matches = false;
                parts.clear();
            }
            HW_TYPE if ours => matches |= le16(data, 0) == Some(mac) && le16(data, 2) == Some(radio),
            SECTION if ours && data.len() > 4 && le32(data, 0) != Some(NEXT_PNVM) => parts.push(&data[4..]),
            _ => {}
        }
    }
    (matches && parts.len() == 2).then(|| parts.concat())
}
