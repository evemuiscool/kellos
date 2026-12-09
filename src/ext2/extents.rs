//! ext4 extent trees (read-only).
//!
//! The tree's root is in the inode's i_block (60 bytes: a 12-byte header and four
//! 12-byte entries); deeper levels are whole blocks. Index entries point at the
//! subtree for file blocks from their first block up to the next entry's; leaf entries
//! map up to 32768 file blocks to consecutive disk blocks (more than 32768 in the
//! length field: an unwritten extent, which reads as zeros).
use super::*;

const MAGIC: u16 = 0xF30A;
/// ext4's limit on the depth of the tree.
const MAX_DEPTH: u16 = 5;

/// A run of file blocks found by a lookup: `[first, first + len)` at `phys` (0: a hole
/// or unwritten).
#[derive(Clone, Copy)]
pub struct Cached { first: u64, len: u64, phys: u64 }

impl Cached {
    fn at(&self, idx: u64) -> Option<Map> {
        if idx < self.first || idx - self.first >= self.len { return None; }
        let d = idx - self.first;
        Some(Map { phys: if self.phys == 0 { 0 } else { self.phys + d }, len: self.len - d })
    }
}

/// Where file block `idx` of an extent-mapped file is, and how many blocks after it
/// are mapped the same way.
pub fn lookup(fs: &Ext2Fs, node: &E2Node, idx: u64) -> Result<Map> {
    if let Some(m) = node.ext_cache.lock().and_then(|c| c.at(idx)) { return Ok(m); }
    // Logical block numbers are 32 bits: nothing is mapped past them.
    if idx >= 1 << 32 { return Ok(Map { phys: 0, len: 1 }); }
    let root = node.raw.lock().0[40..100].to_vec(); // (no spinlock held while reading)
    let found = walk(fs, &root, idx)?;
    *node.ext_cache.lock() = Some(found);
    Ok(found.at(idx).unwrap())
}

fn walk(fs: &Ext2Fs, root: &[u8], idx: u64) -> Result<Cached> {
    let mut data = root.to_vec();
    // The first file block past the subtree we're in.
    let mut limit: u64 = 1 << 32;
    let mut want_depth = None;
    loop {
        let d = &data;
        let (entries, max, depth) = (rd16(d, 2) as usize, rd16(d, 4) as usize, rd16(d, 6));
        if rd16(d, 0) != MAGIC || entries > max || 12 + 12 * entries > d.len() || depth > MAX_DEPTH
            || want_depth.is_some_and(|w| w != depth) {
            crate::serial_println!("[ext4] corrupt extent tree node (depth {}, {} entries)", depth, entries);
            return Err(EIO);
        }
        if depth == 0 {
            for i in 0..entries {
                let e = 12 + 12 * i;
                let first = rd32(d, e) as u64;
                let raw_len = rd16(d, e + 4) as u64;
                let (len, unwritten) = if raw_len > 32768 { (raw_len - 32768, true) } else { (raw_len, false) };
                let start = (rd16(d, e + 6) as u64) << 32 | rd32(d, e + 8) as u64;
                if idx < first { return Ok(Cached { first: idx, len: first - idx, phys: 0 }); }
                if idx < first + len {
                    if !unwritten && (start == 0 || start + len > fs.g.blocks_count) { return Err(EIO); }
                    return Ok(Cached { first, len, phys: if unwritten { 0 } else { start } });
                }
            }
            return Ok(Cached { first: idx, len: limit.saturating_sub(idx).max(1), phys: 0 });
        }
        // An index node: the last entry starting at or before idx.
        let mut pick = None;
        for i in 0..entries {
            let first = rd32(d, 12 + 12 * i) as u64;
            if first <= idx { pick = Some(i); } else { limit = limit.min(first); break; }
        }
        let Some(i) = pick else {
            return Ok(Cached { first: idx, len: limit.saturating_sub(idx).max(1), phys: 0 });
        };
        let e = 12 + 12 * i;
        let child = rd32(d, e + 4) as u64 | (rd16(d, e + 8) as u64) << 32;
        data = fs.read_block(child)?.data().to_vec();
        want_depth = Some(depth - 1);
    }
}
