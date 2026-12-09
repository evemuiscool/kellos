//! jbd2 journal recovery (ext3/ext4), into memory.
//!
//! A filesystem whose journal still holds committed transactions (`needs_recovery`)
//! is replayed the way Linux's recovery does it: scan the log from `s_start`, keep
//! every transaction that has its commit block, drop blocks revoked by a revoke record
//! of the same or a later transaction, and the last copy of each block wins. Instead
//! of writing the blocks home (the disk is read-only to us), they become the
//! filesystem's overlay: every read of those blocks gets the journal's copy.
//!
//! Everything in the journal is big-endian. Checksums (v2/v3) are not verified; a
//! transaction without its commit block (the crash came mid-write) is ignored.
use super::*;

const MAGIC: u32 = 0xC03B_3998;
const DESCRIPTOR: u32 = 1;
const COMMIT: u32 = 2;
const SB_V1: u32 = 3;
const SB_V2: u32 = 4;
const REVOKE: u32 = 5;

const INCOMPAT_REVOKE: u32 = 0x1;
const INCOMPAT_64BIT: u32 = 0x2;
const INCOMPAT_ASYNC_COMMIT: u32 = 0x4;
const INCOMPAT_CSUM_V2: u32 = 0x8;
const INCOMPAT_CSUM_V3: u32 = 0x10;
const INCOMPAT_FAST_COMMIT: u32 = 0x20;
const INCOMPAT_KNOWN: u32 = INCOMPAT_REVOKE | INCOMPAT_64BIT | INCOMPAT_ASYNC_COMMIT | INCOMPAT_CSUM_V2
    | INCOMPAT_CSUM_V3 | INCOMPAT_FAST_COMMIT;

const FLAG_ESCAPE: u32 = 1;
const FLAG_SAME_UUID: u32 = 2;
const FLAG_LAST_TAG: u32 = 8;

fn be32(b: &[u8], o: usize) -> u32 { u32::from_be_bytes(b[o..o + 4].try_into().unwrap()) }
fn be16(b: &[u8], o: usize) -> u16 { u16::from_be_bytes([b[o], b[o + 1]]) }
/// Transaction IDs wrap: `a` is at or after `b`.
fn tid_geq(a: u32, b: u32) -> bool { a.wrapping_sub(b) as i32 >= 0 }

struct Tx { seq: u32, blocks: Vec<(u64, u64, bool)> } // (filesystem block, journal block, escaped)

/// Replay the journal in inode `jino` of `fs` (opened without an overlay). Returns the
/// replayed blocks.
pub fn replay(fs: &Arc<Ext2Fs>, jino: u32, source: &str) -> Result<Overlay> {
    let node = E2Node::new(fs.clone(), jino, fs.load_inode(jino)?);
    let bs = fs.bs();
    let read = |jb: u64| -> Result<Vec<u8>> {
        let m = fs.map(&node, jb)?;
        if m.phys == 0 { return Err(EIO); }
        Ok(fs.read_block(m.phys)?.data().to_vec())
    };
    let jsb = read(0)?;
    let btype = be32(&jsb, 4);
    if be32(&jsb, 0) != MAGIC || !matches!(btype, SB_V1 | SB_V2) || be32(&jsb, 12) as usize != bs {
        crate::serial_println!("[ext2] {}: bad journal superblock", source);
        return Err(EINVAL);
    }
    let (maxlen, first, start) = (be32(&jsb, 16) as u64, be32(&jsb, 20) as u64, be32(&jsb, 28) as u64);
    let mut seq = be32(&jsb, 24);
    let incompat = if btype == SB_V2 { be32(&jsb, 0x28) } else { 0 };
    if incompat & !INCOMPAT_KNOWN != 0 {
        crate::serial_println!("[ext2] {}: unknown journal features {:#x}", source, incompat & !INCOMPAT_KNOWN);
        return Err(EINVAL);
    }
    if start == 0 { return Ok(Overlay::new()); } // nothing to replay
    // With fast commits, their area is at the end; the log wraps before it.
    let mut last = maxlen;
    if incompat & INCOMPAT_FAST_COMMIT != 0 {
        let fc = match be32(&jsb, 0x54) { 0 => 256, n => n as u64 };
        last = maxlen.saturating_sub(fc);
        crate::serial_println!("[ext2] {}: fast-commit blocks are not replayed", source);
    }
    if first == 0 || first >= last || start < first || start >= last {
        crate::serial_println!("[ext2] {}: bad journal geometry", source);
        return Err(EINVAL);
    }
    let (is64, csum2, csum3) = (incompat & INCOMPAT_64BIT != 0, incompat & INCOMPAT_CSUM_V2 != 0, incompat & INCOMPAT_CSUM_V3 != 0);
    let tag_size = if csum3 { 16 } else { 8 + if csum2 { 2 } else { 0 } + if is64 { 4 } else { 0 } };
    let tail = if csum2 || csum3 { 4 } else { 0 };
    let next = |b: u64| if b + 1 >= last { first } else { b + 1 };

    // Pass 1: the committed transactions and their revoke records.
    let mut txs: Vec<Tx> = Vec::new();
    let mut revoked: BTreeMap<u64, u32> = BTreeMap::new();
    let (mut cur, mut cur_revokes): (Vec<(u64, u64, bool)>, Vec<u64>) = (Vec::new(), Vec::new());
    let mut blk = start;
    let mut seen = 0u64;
    while seen < last {
        let Ok(b) = read(blk) else { break };
        if be32(&b, 0) != MAGIC || be32(&b, 8) != seq { break; }
        seen += 1;
        match be32(&b, 4) {
            DESCRIPTOR => {
                let mut off = 12;
                let mut jb = blk;
                while off + tag_size <= bs - tail {
                    let t = &b[off..];
                    let hi = if is64 { (be32(t, 8) as u64) << 32 } else { 0 };
                    let flags = if csum3 { be32(t, 4) } else { be16(t, 6) as u32 };
                    jb = next(jb);
                    seen += 1;
                    cur.push((be32(t, 0) as u64 | hi, jb, flags & FLAG_ESCAPE != 0));
                    off += tag_size + if flags & FLAG_SAME_UUID == 0 { 16 } else { 0 };
                    if flags & FLAG_LAST_TAG != 0 { break; }
                }
                blk = next(jb);
            }
            COMMIT => {
                txs.push(Tx { seq, blocks: core::mem::take(&mut cur) });
                for r in cur_revokes.drain(..) {
                    let e = revoked.entry(r).or_insert(seq);
                    if tid_geq(seq, *e) { *e = seq; }
                }
                seq = seq.wrapping_add(1);
                blk = next(blk);
            }
            REVOKE => {
                let count = (be32(&b, 12) as usize).min(bs);
                let w = if is64 { 8 } else { 4 };
                let mut o = 16;
                while o + w <= count {
                    cur_revokes.push(if is64 { (be32(&b, o) as u64) << 32 | be32(&b, o + 4) as u64 } else { be32(&b, o) as u64 });
                    o += w;
                }
                blk = next(blk);
            }
            _ => break,
        }
    }

    // Pass 2: the blocks, in log order.
    let mut overlay = Overlay::new();
    let mut skipped = 0;
    for tx in &txs {
        for &(nr, jb, escaped) in &tx.blocks {
            if revoked.get(&nr).is_some_and(|&r| tid_geq(r, tx.seq)) { skipped += 1; continue; }
            if nr == 0 || nr >= fs.g.blocks_count {
                crate::serial_println!("[ext2] {}: journal block for {} is outside the filesystem", source, nr);
                continue;
            }
            let mut d = read(jb)?;
            if escaped { d[..4].copy_from_slice(&MAGIC.to_be_bytes()); }
            overlay.insert(nr, d.into_boxed_slice());
        }
    }
    crate::serial_println!("[ext2] {}: replayed {} journal transactions into memory ({} blocks, {} revoked)",
        source, txs.len(), overlay.len(), skipped);
    Ok(overlay)
}
