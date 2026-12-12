//! IP fragment reassembly, for both families. Fragments are kept per (source,
//! destination, protocol, identification); a datagram is complete once the pieces
//! cover it from offset 0 to the end given by the last fragment. Overlapping pieces
//! drop the whole datagram (RFC 5722, and the safe choice for IPv4 too). Incomplete
//! datagrams are dropped after 30 s, and at most 64 (and 1 MiB) are kept at once.
use super::addr::*;
use crate::task::timer;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

const MAX_DATAGRAMS: usize = 64;
const MAX_BYTES: usize = 1 << 20;
const TIMEOUT_MS: u64 = 30_000;
const MAX_SIZE: usize = 65535;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key { pub src: Addr, pub dst: Addr, pub proto: u8, pub id: u32 }

struct Datagram {
    pieces: BTreeMap<usize, Vec<u8>>,
    total: Option<usize>,
    /// The header (and, for IPv6, the unfragmentable part) of the first fragment.
    header: Option<Vec<u8>>,
    started: u64,
    bytes: usize,
    bad: bool,
}

#[derive(Default)]
pub struct Reassembly {
    list: BTreeMap<Key, Datagram>,
    bytes: usize,
    pub reassembled: u64,
    pub failed: u64,
}

impl Reassembly {
    /// Add a fragment: `offset` in bytes, `more` = more fragments follow, `header` the
    /// header to put in front (pass it with the offset-0 fragment). Returns the header
    /// and whole payload once complete.
    pub fn add(&mut self, key: Key, offset: usize, more: bool, data: &[u8], header: Option<&[u8]>) -> Option<(Vec<u8>, Vec<u8>)> {
        if offset + data.len() > MAX_SIZE || (more && data.len() % 8 != 0) || (data.is_empty() && more) {
            self.failed += 1;
            return None;
        }
        if !self.list.contains_key(&key) {
            if self.list.len() >= MAX_DATAGRAMS || self.bytes + data.len() > MAX_BYTES { self.evict_oldest(); }
            self.list.insert(key, Datagram { pieces: BTreeMap::new(), total: None, header: None, started: timer::ticks(), bytes: 0, bad: false });
        }
        let d = self.list.get_mut(&key).unwrap();
        let end = offset + data.len();
        // Overlap with an existing piece (an exact duplicate is fine).
        let overlaps = d.pieces.iter().any(|(&o, p)| {
            let e = o + p.len();
            offset < e && o < end && !(o == offset && p.as_slice() == data)
        });
        if overlaps { d.bad = true; }
        if !more {
            if d.total.is_some_and(|t| t != end) { d.bad = true; }
            d.total = Some(end);
        }
        if d.total.is_some_and(|t| end > t) { d.bad = true; }
        if d.bad {
            let d = self.list.remove(&key).unwrap();
            self.bytes -= d.bytes;
            self.failed += 1;
            return None;
        }
        if let Some(h) = header { if offset == 0 { d.header = Some(h.to_vec()); } }
        if d.pieces.insert(offset, data.to_vec()).is_none() {
            d.bytes += data.len();
            self.bytes += data.len();
        }
        // Complete?
        let total = d.total?;
        d.header.as_ref()?;
        let mut at = 0;
        for (&o, p) in d.pieces.iter() {
            if o > at { return None; }
            at = at.max(o + p.len());
        }
        if at < total { return None; }
        let d = self.list.remove(&key).unwrap();
        self.bytes -= d.bytes;
        let mut payload = alloc::vec![0u8; total];
        for (o, p) in d.pieces { payload[o..o + p.len()].copy_from_slice(&p); }
        self.reassembled += 1;
        Some((d.header.unwrap(), payload))
    }

    fn evict_oldest(&mut self) {
        if let Some(k) = self.list.iter().min_by_key(|(_, d)| d.started).map(|(k, _)| *k) {
            let d = self.list.remove(&k).unwrap();
            self.bytes -= d.bytes;
            self.failed += 1;
        }
    }

    /// Drop datagrams that have waited too long. Returns whether anything was dropped.
    pub fn expire(&mut self) -> bool {
        let now = timer::ticks();
        let limit = timer::ms_to_ticks(TIMEOUT_MS);
        let old: Vec<Key> = self.list.iter().filter(|(_, d)| now >= d.started + limit).map(|(k, _)| *k).collect();
        for k in &old {
            let d = self.list.remove(k).unwrap();
            self.bytes -= d.bytes;
            self.failed += 1;
        }
        !old.is_empty()
    }

    pub fn pending(&self) -> usize { self.list.len() }
}

#[test_case]
fn fragments_reassemble_in_any_order() {
    let mut r = Reassembly::default();
    let k = Key { src: mapped([10, 0, 0, 1]), dst: mapped([10, 0, 0, 2]), proto: 17, id: 7 };
    let data: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
    assert!(r.add(k, 2400, false, &data[2400..], None).is_none());
    assert!(r.add(k, 1200, true, &data[1200..2400], None).is_none());
    let (h, p) = r.add(k, 0, true, &data[..1200], Some(b"hdr")).unwrap();
    assert_eq!(h, b"hdr");
    assert_eq!(p, data);
    assert_eq!(r.pending(), 0);
    // Overlapping fragments drop the datagram.
    assert!(r.add(k, 0, true, &data[..1200], Some(b"hdr")).is_none());
    assert!(r.add(k, 1192, false, &data[1192..2000], None).is_none());
    assert_eq!(r.pending(), 0);
    assert_eq!(r.failed, 1);
}
