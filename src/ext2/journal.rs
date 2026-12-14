//! jbd2 journals (ext3/ext4): recovery, and (further down) writing one on a read-write
//! ext3 mount.
//!
//! A filesystem whose journal still holds committed transactions (`needs_recovery`)
//! is replayed the way Linux's recovery does it: scan the log from `s_start`, keep
//! every transaction that has its commit block, drop blocks revoked by a revoke record
//! of the same or a later transaction, and the last copy of each block wins. Instead
//! of writing the blocks home, a read-only mount makes them the filesystem's overlay:
//! every read of those blocks gets the journal's copy. A read-write mount writes them
//! home (`mount_dev`).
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
/// replayed blocks and the sequence number the next transaction gets.
pub fn replay(fs: &Arc<Ext2Fs>, jino: u32, source: &str) -> Result<(Overlay, u32)> {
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
    if start == 0 { return Ok((Overlay::new(), seq)); } // nothing to replay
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
            // Block 0 is fine: with blocks over 1 KiB it holds the superblock.
            if nr >= fs.g.blocks_count {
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
    Ok((overlay, seq))
}

// ---------------- writing: the journal of a read-write ext3 mount ----------------
//
// Ordered-data journalling of metadata, in jbd2's on-disk format (what Linux and
// e2fsprogs read):
// - Every filesystem operation that changes metadata runs inside a handle (`Ext2Fs::
//   handle`); its changes join the running transaction. Changed metadata blocks are
//   not marked dirty in the buffer cache, so writeback can't take them home early;
//   the transaction holds them (which keeps their pages cached).
// - A commit (sync, fsync, the flusher every 5 s, umount, or a transaction grown past
//   a quarter of the journal) stops new handles, waits for the running ones, writes
//   back the file data of inodes that got new blocks (ordered mode: metadata never
//   points at unwritten data), then writes a descriptor block, copies of the changed
//   blocks and revoke records, flushes, writes the commit block and flushes again. Only
//   then are the blocks marked dirty, for writeback to take home.
// - A checkpoint (once the journal is half full, and at umount) writes every dirty
//   metadata block home, flushes, and marks the journal empty (s_start 0).
// - A freed block that is in the journal gets a revoke record, so a later replay doesn't
//   write its old contents over whatever the block holds next.
//
// The filesystem superblock has `needs_recovery` set while mounted read-write; a crash
// leaves it set, and the next mount (ours, Linux's, or e2fsck) replays the journal.

use crate::vfs::pagecache::AddressSpace;
use crate::sync::WaitQueue;
use alloc::collections::BTreeSet;

/// The journal of a read-write mount.
pub struct Journal {
    /// Journal block -> filesystem block.
    map: Vec<u64>,
    /// The log area: journal blocks `first..last`.
    first: u64,
    last: u64,
    is64: bool,
    uuid: [u8; 16],
    run: SpinLockNoIrq<Running>,
    wq: WaitQueue,
    log: Mutex<Log>,
}

struct Running {
    /// Handles open, and by whom (a task may nest them: only its outermost one counts).
    active: u32,
    holders: BTreeMap<u64, u32>,
    /// A commit waits for the open handles: no new ones start.
    locked: bool,
    /// Changed metadata blocks, held (not dirty) until committed.
    blocks: BTreeMap<u64, bdev::Buf>,
    /// Freed blocks that the journal still holds copies of.
    revoke: BTreeSet<u64>,
    /// Files that got new blocks: their data goes out before the commit.
    data: BTreeMap<u32, Weak<AddressSpace>>,
    /// Blocks in committed transactions that aren't checkpointed yet.
    logged: BTreeSet<u64>,
    warned: bool,
}

struct Log {
    /// The journal superblock as on disk.
    jsb: Vec<u8>,
    /// Sequence number of the next transaction.
    seq: u32,
    /// Where the next transaction goes, where the oldest live one starts (0: the
    /// journal is empty), and how many blocks are live.
    head: u64,
    tail: u64,
    used: u64,
}

/// An open handle (see `Ext2Fs::handle`): closed when dropped.
pub struct Handle<'a>(Option<&'a Journal>);

impl Handle<'_> {
    pub fn none() -> Handle<'static> { Handle(None) }
}

impl Drop for Handle<'_> {
    fn drop(&mut self) { if let Some(j) = self.0 { j.stop(); } }
}

/// How often the running transaction is committed (as Linux's default).
pub const COMMIT_INTERVAL_MS: u64 = 5000;

/// Transactions committed (all journals): for tests.
pub static COMMITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn tid() -> u64 { crate::process::current_pid() }

impl Journal {
    /// Open the journal in inode `jino` for writing. `next_seq`: the sequence number
    /// after the last replayed transaction (or the superblock's). The journal must be
    /// empty (replayed already). Err(why): can't journal here (mount read-only).
    pub fn open(fs: &Arc<Ext2Fs>, jino: u32, next_seq: Option<u32>) -> core::result::Result<Journal, &'static str> {
        let node = E2Node::new(fs.clone(), jino, fs.load_inode(jino).map_err(|_| "can't read the journal inode")?);
        let bs = fs.bs();
        let jsb = {
            let m = fs.map(&node, 0).map_err(|_| "can't map the journal")?;
            if m.phys == 0 { return Err("journal has a hole"); }
            fs.read_block(m.phys).map_err(|_| "can't read the journal superblock")?.data().to_vec()
        };
        let btype = be32(&jsb, 4);
        if be32(&jsb, 0) != MAGIC || !matches!(btype, SB_V1 | SB_V2) || be32(&jsb, 12) as usize != bs {
            return Err("bad journal superblock");
        }
        let incompat = if btype == SB_V2 { be32(&jsb, 0x28) } else { 0 };
        if incompat & !(INCOMPAT_REVOKE | INCOMPAT_64BIT | INCOMPAT_ASYNC_COMMIT) != 0 {
            return Err("journal checksums or fast commits (not written here)");
        }
        if btype == SB_V2 && be32(&jsb, 0x40) > 1 { return Err("shared external journal"); }
        let (maxlen, first) = (be32(&jsb, 16) as u64, be32(&jsb, 20) as u64);
        if first == 0 || first + 8 > maxlen { return Err("bad journal geometry"); }
        if next_seq.is_none() && be32(&jsb, 28) != 0 { return Err("journal needs recovery"); }
        let next_seq = next_seq.unwrap_or(be32(&jsb, 24));
        if (node.raw().size() / bs as u64) < maxlen { return Err("journal inode smaller than the journal"); }
        let mut map = Vec::with_capacity(maxlen as usize);
        while (map.len() as u64) < maxlen {
            let m = fs.map(&node, map.len() as u64).map_err(|_| "can't map the journal")?;
            if m.phys == 0 { return Err("journal has a hole"); }
            for k in 0..m.len.min(maxlen - map.len() as u64) { map.push(m.phys + k); }
        }
        if map.iter().any(|&b| b >= fs.g.blocks_count) { return Err("journal block outside the filesystem"); }
        let mut uuid = [0u8; 16];
        if btype == SB_V2 { uuid.copy_from_slice(&jsb[0x30..0x40]); }
        let j = Journal {
            map, first, last: maxlen, is64: incompat & INCOMPAT_64BIT != 0, uuid,
            run: SpinLockNoIrq::new(Running {
                active: 0, holders: BTreeMap::new(), locked: false, blocks: BTreeMap::new(),
                revoke: BTreeSet::new(), data: BTreeMap::new(), logged: BTreeSet::new(), warned: false,
            }),
            wq: WaitQueue::new(),
            log: Mutex::new(Log { jsb, seq: next_seq, head: first, tail: 0, used: 0 }),
        };
        // Empty, with revoke records allowed (Linux sets the feature the same way).
        let mut log = j.log.lock();
        if btype == SB_V2 { let f = be32(&log.jsb, 0x28) | INCOMPAT_REVOKE; log.jsb[0x28..0x2C].copy_from_slice(&f.to_be_bytes()); }
        j.write_jsb(fs, &mut log, 0).map_err(|_| "can't write the journal superblock")?;
        drop(log);
        Ok(j)
    }

    fn capacity(&self) -> u64 { self.last - self.first }
    fn next(&self, b: u64) -> u64 { if b + 1 >= self.last { self.first } else { b + 1 } }

    // ---- handles ----

    /// Open a handle: wait while a commit is closing the running transaction, and
    /// commit first when it has grown past a quarter of the journal.
    pub fn start(&self, fs: &Ext2Fs) {
        let me = tid();
        loop {
            let commit = {
                let mut r = self.run.lock();
                if let Some(d) = r.holders.get_mut(&me) { *d += 1; return; }
                if !r.locked {
                    if (r.blocks.len() as u64) * 4 < self.capacity() {
                        r.active += 1;
                        r.holders.insert(me, 1);
                        return;
                    }
                    true
                } else { false }
            };
            if commit { let _ = self.commit(fs, false); } else { self.wq.wait_event(|| !self.run.lock().locked); }
        }
    }

    pub fn begin(&self, fs: &Ext2Fs) -> Handle<'_> { self.start(fs); Handle(Some(self)) }

    /// Close a handle whose guard was forgotten (`E2Aops::prepare_write`, closed in
    /// `write_end`).
    pub fn end(&self) { self.stop(); }

    fn stop(&self) {
        let me = tid();
        let wake = {
            let mut r = self.run.lock();
            let Some(d) = r.holders.get_mut(&me) else { return };
            *d -= 1;
            if *d > 0 { return; }
            r.holders.remove(&me);
            r.active -= 1;
            r.active == 0 && r.locked
        };
        if wake { self.wq.wake_all(); }
    }

    fn holding(&self) -> bool { self.run.lock().holders.contains_key(&tid()) }

    // ---- recording changes (from the running handle) ----

    /// Block `b` was changed (in the buffer cache, not dirty): it joins the running
    /// transaction, which keeps `buf` until the commit.
    pub fn dirty(&self, b: u64, buf: bdev::Buf) {
        let spare = {
            let mut r = self.run.lock();
            r.revoke.remove(&b);
            if !r.warned && !r.holders.contains_key(&tid()) {
                r.warned = true;
                crate::serial_println!("[ext3] metadata block {} changed outside a handle", b);
            }
            if r.blocks.contains_key(&b) { Some(buf) } else { r.blocks.insert(b, buf); None }
        };
        drop(spare);
    }

    /// Block `b` was freed: drop it from the running transaction, and revoke the
    /// journal's copies of it.
    pub fn forget(&self, b: u64) {
        let held = {
            let mut r = self.run.lock();
            if r.logged.contains(&b) { r.revoke.insert(b); }
            r.blocks.remove(&b)
        };
        drop(held);
    }

    /// A file got new blocks: its data is written before the transaction commits.
    pub fn add_data(&self, ino: u32, m: Weak<AddressSpace>) {
        self.run.lock().data.entry(ino).or_insert(m);
    }

    // ---- commit and checkpoint ----

    /// Commit the running transaction (and checkpoint, if `checkpoint` or the journal
    /// is half full). A task inside a handle can't (it would wait for itself): it
    /// returns at once; its changes are committed later.
    pub fn commit(&self, fs: &Ext2Fs, checkpoint: bool) -> Result<()> {
        if self.holding() { return Ok(()); }
        let mut log = self.log.lock();
        self.run.lock().locked = true;
        self.wq.wait_event(|| self.run.lock().active == 0);
        let (blocks, revoke, data) = {
            let mut r = self.run.lock();
            (core::mem::take(&mut r.blocks), core::mem::take(&mut r.revoke), core::mem::take(&mut r.data))
        };
        let res = self.do_commit(fs, &mut log, blocks, revoke, data, checkpoint);
        self.run.lock().locked = false;
        self.wq.wake_all();
        res
    }

    fn do_commit(&self, fs: &Ext2Fs, log: &mut Log, blocks: BTreeMap<u64, bdev::Buf>, revoke: BTreeSet<u64>,
                 data: BTreeMap<u32, Weak<AddressSpace>>, checkpoint: bool) -> Result<()> {
        // Ordered data: the new blocks' contents first. (A page a writer holds locked
        // is skipped: that writer is waiting for this commit, before copying in.)
        for m in data.values().filter_map(|w| w.upgrade()) { m.writeback_nowait()?; }
        drop(data);
        if !blocks.is_empty() || !revoke.is_empty() {
            let bs = fs.bs();
            let seq = log.seq;
            let out = self.build(bs, seq, &blocks, &revoke);
            let need = out.len() as u64 + 1; // + the commit block
            if need + 1 >= self.capacity() {
                // Bigger than the whole journal: written home directly (not atomic).
                crate::serial_println!("[ext3] transaction of {} blocks doesn't fit the journal ({}): written unjournalled",
                    need, self.capacity());
                self.checkpoint(fs, log)?;
                for &b in blocks.keys() { fs.bdev.mark_dirty(fs.block_pos(b), bs)?; }
                drop(blocks);
                fs.bdev.sync()?;
                fs.bdev.flush()?;
                return Ok(());
            }
            if log.used + need + 1 > self.capacity() {
                // No room: empty the journal first. (Changes of this transaction to
                // blocks also in older ones go home early; the commit follows at once.)
                self.checkpoint(fs, log)?;
            }
            if log.tail == 0 {
                log.tail = log.head;
                let t = log.tail;
                be_put(&mut log.jsb, 24, seq);
                self.write_jsb(fs, log, t)?;
            }
            let mut at = log.head;
            at = self.write_log(fs, at, &out)?;
            // Barrier: ordered data, descriptors and copies durable before the commit
            // block is written (no FUA: flush, commit, flush).
            fs.bdev.flush()?;
            let mut commit = vec![0u8; bs];
            header(&mut commit, COMMIT, seq);
            let now = crate::time::unix_seconds();
            commit[0x30..0x38].copy_from_slice(&now.to_be_bytes());
            at = self.write_log(fs, at, &[commit])?;
            fs.bdev.flush()?; // the commit block durable before the blocks go home
            log.head = at;
            log.used += need;
            log.seq = seq.wrapping_add(1);
            COMMITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            // Committed: now writeback may take the blocks home.
            for &b in blocks.keys() { fs.bdev.mark_dirty(fs.block_pos(b), bs)?; }
            {
                let mut r = self.run.lock();
                for &b in blocks.keys() { r.logged.insert(b); }
            }
            drop(blocks);
        }
        if checkpoint || log.used * 2 > self.capacity() { self.checkpoint(fs, log)?; }
        Ok(())
    }

    /// The transaction's log blocks (without the commit block): revoke records, then
    /// descriptor blocks each followed by the copies they describe.
    fn build(&self, bs: usize, seq: u32, blocks: &BTreeMap<u64, bdev::Buf>, revoke: &BTreeSet<u64>) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        let w = if self.is64 { 8 } else { 4 };
        let revoke: Vec<u64> = revoke.iter().copied().collect();
        for chunk in revoke.chunks((bs - 16) / w) {
            let mut b = vec![0u8; bs];
            header(&mut b, REVOKE, seq);
            let mut o = 16;
            for &r in chunk {
                if self.is64 { b[o..o + 8].copy_from_slice(&r.to_be_bytes()); } else { be_put(&mut b, o, r as u32); }
                o += w;
            }
            be_put(&mut b, 12, o as u32);
            out.push(b);
        }
        let tag_size = if self.is64 { 12 } else { 8 };
        let items: Vec<(&u64, &bdev::Buf)> = blocks.iter().collect();
        let mut i = 0;
        while i < items.len() {
            let mut desc = vec![0u8; bs];
            header(&mut desc, DESCRIPTOR, seq);
            let mut off = 12;
            let mut copies: Vec<Vec<u8>> = Vec::new();
            let mut last_tag = 0;
            while i < items.len() {
                let first = copies.is_empty();
                let size = tag_size + if first { 16 } else { 0 };
                if off + size > bs { break; }
                let (&nr, buf) = items[i];
                let mut d = buf.data().to_vec();
                let mut flags = if first { 0 } else { FLAG_SAME_UUID };
                if be32(&d, 0) == MAGIC { d[..4].fill(0); flags |= FLAG_ESCAPE; }
                be_put(&mut desc, off, nr as u32);
                desc[off + 6..off + 8].copy_from_slice(&(flags as u16).to_be_bytes());
                if self.is64 { be_put(&mut desc, off + 8, (nr >> 32) as u32); }
                last_tag = off;
                off += tag_size;
                if first { desc[off..off + 16].copy_from_slice(&self.uuid); off += 16; }
                copies.push(d);
                i += 1;
            }
            let f = u16::from_be_bytes([desc[last_tag + 6], desc[last_tag + 7]]) | FLAG_LAST_TAG as u16;
            desc[last_tag + 6..last_tag + 8].copy_from_slice(&f.to_be_bytes());
            out.push(desc);
            out.extend(copies);
        }
        out
    }

    /// Write `blocks` to the log from journal block `at` (wrapping), contiguous runs in
    /// one command each. Returns the journal block after them.
    fn write_log(&self, fs: &Ext2Fs, mut at: u64, blocks: &[Vec<u8>]) -> Result<u64> {
        let bs = fs.bs();
        let spb = (bs / 512) as u64;
        let mut run: Option<(u64, Vec<u8>)> = None; // (fs block, bytes)
        let flush = |run: &mut Option<(u64, Vec<u8>)>| -> Result<()> {
            if let Some((b, d)) = run.take() {
                fs.bdev.dev.write(b * spb, &d).map_err(|_| EIO)?;
                for (k, c) in d.chunks(bs).enumerate() { fs.bdev.update_cached(fs.block_pos(b + k as u64), c); }
            }
            Ok(())
        };
        for d in blocks {
            let phys = self.map[at as usize];
            match &mut run {
                Some((b, v)) if *b + (v.len() / bs) as u64 == phys && v.len() < 256 * 1024 => v.extend_from_slice(d),
                _ => { flush(&mut run)?; run = Some((phys, d.clone())); }
            }
            at = self.next(at);
        }
        flush(&mut run)?;
        Ok(at)
    }

    /// Write the journal superblock with `s_start` = `start` (0: empty), and flush.
    fn write_jsb(&self, fs: &Ext2Fs, log: &mut Log, start: u64) -> Result<()> {
        be_put(&mut log.jsb, 28, start as u32);
        if start == 0 { let s = log.seq; be_put(&mut log.jsb, 24, s); }
        let jsb = log.jsb.clone();
        self.write_log(fs, 0, &[jsb])?;
        fs.bdev.flush()?;
        Ok(())
    }

    /// Take every committed block home, then mark the journal empty.
    fn checkpoint(&self, fs: &Ext2Fs, log: &mut Log) -> Result<()> {
        if log.tail == 0 { return Ok(()); }
        // Barrier: every block home and durable before the tail moves (write_jsb).
        fs.bdev.sync()?;
        fs.bdev.flush()?;
        log.tail = 0;
        log.head = self.first;
        log.used = 0;
        self.write_jsb(fs, log, 0)?;
        self.run.lock().logged.clear();
        Ok(())
    }
}

fn be_put(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_be_bytes()); }

fn header(b: &mut [u8], btype: u32, seq: u32) {
    be_put(b, 0, MAGIC);
    be_put(b, 4, btype);
    be_put(b, 8, seq);
}
