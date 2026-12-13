//! ACPI IVRS (I/O Virtualization Reporting Structure): where AMD IOMMUs are and which
//! PCI requesters each one translates.
//!
//! The table is a 48-byte header followed by blocks:
//! * IVHD (types 0x10, 0x11, 0x40): one IOMMU (its PCI function, MMIO base, segment)
//!   and a list of device entries naming the requester IDs ("devids", bus<<8 | devfn)
//!   behind it, with aliases (a device behind a PCIe-to-PCI bridge reaches the IOMMU
//!   with the bridge's ID) and special devices (I/O APICs, HPETs).
//! * IVMD (types 0x20-0x22): memory a device must keep reaching untranslated
//!   (unity-mapped), e.g. firmware buffers of a USB or management controller.
//!
//! Firmware usually lists every IOMMU once per IVHD type it supports (a 0x10 block for
//! old OSes, then 0x11/0x40 for new ones); only the newest type present is used, as
//! Linux does, so each IOMMU is described once.
use alloc::vec::Vec;

/// One IOMMU (an IVHD block).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ivhd {
    pub kind: u8,
    pub flags: u8,
    /// The IOMMU's own PCI function (its MSI capability lives there).
    pub devid: u16,
    /// Offset of the IOMMU capability block in its config space.
    pub cap_offset: u16,
    pub base: u64,
    pub segment: u16,
    pub info: u16,
    /// Types 0x11/0x40 carry an image of the Extended Feature Register.
    pub efr: Option<u64>,
    /// Requester IDs the IOMMU translates: inclusive ranges.
    pub ranges: Vec<(u16, u16)>,
    /// (device, alias): DMA from `device` arrives tagged with `alias`.
    pub aliases: Vec<(u16, u16)>,
    /// Special devices: (variety 1 = I/O APIC, 2 = HPET; handle = APIC/HPET id; devid).
    pub specials: Vec<(u8, u8, u16)>,
}

/// A unity-mapped (or excluded) memory range (an IVMD block).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ivmd {
    pub kind: u8,
    pub flags: u8,
    /// Requester IDs it applies to (inclusive); every device for type 0x20.
    pub first: u16,
    pub last: u16,
    pub start: u64,
    pub len: u64,
}

impl Ivmd {
    pub const UNITY: u8 = 1 << 0;
    pub const READ: u8 = 1 << 1;
    pub const WRITE: u8 = 1 << 2;
    pub const EXCLUSION: u8 = 1 << 3;
    pub fn applies_to(&self, devid: u16) -> bool { (self.first..=self.last).contains(&devid) }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ivrs {
    /// IVinfo: bits 14:8 physical address size, 21:15 virtual address size, ...
    pub info: u32,
    pub iommus: Vec<Ivhd>,
    pub unity: Vec<Ivmd>,
}

impl Ivrs {
    /// The IOMMU translating `devid` (in segment 0).
    pub fn iommu_for(&self, devid: u16) -> Option<usize> {
        self.iommus.iter().position(|h| h.segment == 0 && h.ranges.iter().any(|&(a, b)| (a..=b).contains(&devid)))
    }
    /// The requester ID the IOMMU sees for `devid`.
    pub fn alias_of(&self, devid: u16) -> u16 {
        self.iommus.iter().flat_map(|h| h.aliases.iter()).find(|a| a.0 == devid).map_or(devid, |a| a.1)
    }
}

fn u16_at(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn u32_at(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn u64_at(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

/// Parse an IVRS table (the whole table, header included). Malformed blocks end the
/// parse (what came before them is kept); it never panics on bad input.
pub fn parse(t: &[u8]) -> Result<Ivrs, &'static str> {
    if t.len() < 48 || &t[0..4] != b"IVRS" { return Err("not an IVRS table"); }
    let len = (u32_at(t, 4) as usize).min(t.len());
    let t = &t[..len];
    let mut ivrs = Ivrs { info: u32_at(t, 36), ..Default::default() };
    // Pass 1: the newest IVHD type present.
    let mut best = 0u8;
    let mut o = 48;
    while o + 4 <= t.len() {
        let (kind, blen) = (t[o], u16_at(t, o + 2) as usize);
        if blen < 4 || o + blen > t.len() { break; }
        if matches!(kind, 0x10 | 0x11 | 0x40) { best = best.max(kind); }
        o += blen;
    }
    // Pass 2: that type's IVHDs, and every IVMD.
    let mut o = 48;
    while o + 4 <= t.len() {
        let (kind, blen) = (t[o], u16_at(t, o + 2) as usize);
        if blen < 4 || o + blen > t.len() { break; }
        let b = &t[o..o + blen];
        match kind {
            k if k == best && blen >= 24 => {
                let entries_at = if k == 0x10 { 24 } else { 40 };
                if blen < entries_at { break; }
                let mut h = Ivhd {
                    kind: k, flags: b[1], devid: u16_at(b, 4), cap_offset: u16_at(b, 6), base: u64_at(b, 8),
                    segment: u16_at(b, 16), info: u16_at(b, 18), efr: (k != 0x10).then(|| u64_at(b, 24)),
                    ranges: Vec::new(), aliases: Vec::new(), specials: Vec::new(),
                };
                parse_device_entries(&b[entries_at..], &mut h);
                ivrs.iommus.push(h);
            }
            0x20..=0x22 if blen >= 32 => {
                let devid = u16_at(b, 4);
                let (first, last) = match kind { 0x20 => (0, 0xFFFF), 0x21 => (devid, devid), _ => (devid, u16_at(b, 6).max(devid)) };
                ivrs.unity.push(Ivmd { kind, flags: b[1], first, last, start: u64_at(b, 16), len: u64_at(b, 24) });
            }
            _ => {}
        }
        o += blen;
    }
    Ok(ivrs)
}

fn parse_device_entries(e: &[u8], h: &mut Ivhd) {
    let mut range_start: Option<u16> = None;
    let mut range_alias: Option<u16> = None;
    let mut o = 0;
    while o < e.len() {
        let kind = e[o];
        let n = match kind {
            0x00..=0x3F => 4,
            0x40..=0x7F => 8,
            0xF0 if o + 22 <= e.len() => 22 + e[o + 21] as usize,
            _ => return, // a variable-length type we can't size
        };
        if o + n > e.len() { return; }
        let d = &e[o..o + n];
        let devid = u16_at(d, 1);
        match kind {
            0x01 => h.ranges.push((0, 0xFFFF)),
            0x02 | 0x42 | 0x46 => {
                h.ranges.push((devid, devid));
                if kind == 0x42 {
                    let alias = u16_at(d, 5);
                    h.aliases.push((devid, alias));
                    h.ranges.push((alias, alias));
                }
            }
            0x03 | 0x43 | 0x47 => {
                range_start = Some(devid);
                range_alias = (kind == 0x43).then(|| u16_at(d, 5));
            }
            0x04 => {
                if let Some(s) = range_start.take() {
                    if devid >= s {
                        h.ranges.push((s, devid));
                        if let Some(a) = range_alias.take() {
                            h.aliases.extend((s..=devid).map(|x| (x, a)));
                            h.ranges.push((a, a));
                        }
                    }
                }
            }
            0x48 => {
                let id = u16_at(d, 5);
                h.specials.push((d[7], d[4], id));
                h.ranges.push((id, id));
            }
            _ => {}
        }
        o += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn header(body: &[u8]) -> Vec<u8> {
        let mut t = vec![0u8; 48];
        t[0..4].copy_from_slice(b"IVRS");
        t[36..40].copy_from_slice(&0x0020_3040u32.to_le_bytes());
        t.extend_from_slice(body);
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        t
    }
    fn ivhd(kind: u8, devid: u16, base: u64, entries: &[u8]) -> Vec<u8> {
        let hl = if kind == 0x10 { 24 } else { 40 };
        let mut b = vec![0u8; hl];
        b[0] = kind;
        b[4..6].copy_from_slice(&devid.to_le_bytes());
        b[6..8].copy_from_slice(&0x40u16.to_le_bytes());
        b[8..16].copy_from_slice(&base.to_le_bytes());
        if kind != 0x10 { b[24..32].copy_from_slice(&0x1234u64.to_le_bytes()); }
        b.extend_from_slice(entries);
        let l = b.len() as u16;
        b[2..4].copy_from_slice(&l.to_le_bytes());
        b
    }

    #[test_case]
    fn ivrs_newest_ivhd_type_wins() {
        let mut body = ivhd(0x10, 0x0002, 0xfeb8_0000, &[0x01, 0, 0, 0]);
        body.extend(ivhd(0x11, 0x0002, 0xfeb8_0000, &[
            0x03, 0x00, 0x00, 0, 0x04, 0xFF, 0x00, 0, // 00:00.0 - 00:1f.7
            0x43, 0x00, 0x05, 0, 0, 0x08, 0x04, 0, // 05:00.0 - 05:1f.7 alias 04:01.0
            0x04, 0xFF, 0x05, 0,
            0x48, 0, 0, 0, 0x21, 0xA0, 0x00, 1, // IOAPIC id 0x21 at 00:14.0
            0xF0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, b'a', b'b', // ACPI HID
            0x02, 0x10, 0x00, 0,
        ]));
        let r = parse(&header(&body)).unwrap();
        assert_eq!(r.iommus.len(), 1);
        let h = &r.iommus[0];
        assert_eq!((h.kind, h.devid, h.base, h.cap_offset, h.efr), (0x11, 2, 0xfeb8_0000, 0x40, Some(0x1234)));
        assert_eq!(r.iommu_for(0x00F8), Some(0));
        assert_eq!(r.iommu_for(0x0510), Some(0));
        assert_eq!(r.iommu_for(0x0010), Some(0));
        assert_eq!(r.iommu_for(0x0300), None);
        assert_eq!(r.alias_of(0x0510), 0x0408);
        assert_eq!(r.alias_of(0x00F8), 0x00F8);
        assert_eq!(h.specials, vec![(1, 0x21, 0x00A0)]);
    }

    #[test_case]
    fn ivrs_ivmd_and_garbage() {
        let mut ivmd = vec![0u8; 32];
        ivmd[0] = 0x21;
        ivmd[1] = Ivmd::UNITY | Ivmd::READ | Ivmd::WRITE;
        ivmd[2] = 32;
        ivmd[4..6].copy_from_slice(&0x0098u16.to_le_bytes());
        ivmd[16..24].copy_from_slice(&0x9d00_0000u64.to_le_bytes());
        ivmd[24..32].copy_from_slice(&0x10_0000u64.to_le_bytes());
        let mut body = ivhd(0x40, 0x0002, 0xfd00_0000, &[0x01, 0, 0, 0]);
        body.extend(ivmd);
        let t = header(&body);
        let r = parse(&t).unwrap();
        assert_eq!(r.unity, vec![Ivmd { kind: 0x21, flags: 7, first: 0x98, last: 0x98, start: 0x9d00_0000, len: 0x10_0000 }]);
        assert_eq!(r.iommu_for(0x1234), Some(0));
        // Truncations and nonsense never panic.
        for n in 0..t.len() { let _ = parse(&t[..n]); }
        let mut bad = t.clone();
        bad[50] = 0xFF; // IVHD length
        bad[51] = 0xFF;
        let _ = parse(&bad);
        assert!(parse(b"nope").is_err());
    }
}
