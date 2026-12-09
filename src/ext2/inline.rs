//! ext4 inline data (read-only): small files and directories kept in the inode itself,
//! in i_block (60 bytes) and then the value of the in-inode extended attribute
//! "system.data".
//!
//! An inline directory starts with its parent's inode number (4 bytes, standing in for
//! "." and ".."), followed by ordinary directory entries filling the rest of i_block and
//! then the attribute's value.
use super::*;

const XATTR_MAGIC: u32 = 0xEA02_0000;
/// Name index of the "system." namespace.
const SYSTEM: u8 = 7;

/// The value of the in-inode extended attribute `index`.`name` (none stored in a
/// separate inode).
fn xattr<'a>(raw: &'a RawInode, index: u8, name: &[u8]) -> Option<&'a [u8]> {
    let b = &raw.0;
    if b.len() <= 128 + 2 { return None; }
    let start = 128 + rd16(b, 128) as usize;
    if start + 4 > b.len() || rd32(b, start) != XATTR_MAGIC { return None; }
    let base = start + 4; // value offsets count from the first entry
    let mut p = base;
    while p + 16 <= b.len() && rd32(b, p) != 0 {
        let nlen = b[p] as usize;
        let (voff, vino, vsize) = (rd16(b, p + 2) as usize, rd32(b, p + 4), rd32(b, p + 8) as usize);
        if p + 16 + nlen > b.len() { return None; }
        if b[p + 1] == index && &b[p + 16..p + 16 + nlen] == name && vino == 0 {
            return b.get(base + voff..base + voff + vsize);
        }
        p += (16 + nlen + 3) & !3;
    }
    None
}

/// An inline file's (or symlink's) contents: `i_size` bytes.
pub fn data(_fs: &Ext2Fs, raw: &RawInode) -> Result<Vec<u8>> {
    let size = raw.size() as usize;
    let mut v = raw.0[40..100].to_vec();
    if size > v.len() { v.extend_from_slice(xattr(raw, SYSTEM, b"data").ok_or(EIO)?); }
    if v.len() < size { return Err(EIO); }
    v.truncate(size);
    Ok(v)
}

/// Every entry of an inline directory, as `Ext2Fs::for_entries` gives them. Positions:
/// "." is 0, ".." 1, entries in i_block are at their byte offset in it (4..60), the
/// attribute's at 60 + their offset in it.
pub fn for_entries(fs: &Ext2Fs, ino: u32, raw: &RawInode, from: u64, mut f: impl FnMut(&str, u32, u8, u64, usize) -> bool) -> Result<()> {
    let parent = rd32(&raw.0, 40);
    if from == 0 && !f(".", ino, 2, 0, 1) { return Ok(()); }
    if from <= 1 && !f("..", parent, 2, 1, 3) { return Ok(()); }
    if !fs.walk_entries(&raw.0[44..100], 4, from, &mut f) { return Ok(()); }
    if let Some(x) = xattr(raw, SYSTEM, b"data") {
        fs.walk_entries(x, 60, from, &mut f);
    }
    Ok(())
}
