//! I/O virtual address allocator: one per translated domain.
//!
//! Free space is a set of page ranges (start page -> page count). Allocation is
//! top-down below the caller's limit (the device's DMA mask), like Linux: 32-bit
//! devices then don't compete with 64-bit ones for the low 4 GiB. Freed ranges
//! coalesce with their neighbours.
use alloc::collections::BTreeMap;

pub struct IovaSpace {
    /// start page -> pages
    free: BTreeMap<u64, u64>,
    /// Pages handed out and not yet freed.
    used: u64,
}

impl IovaSpace {
    /// The pages `[first, end)` (in pages).
    pub fn new(first: u64, end: u64) -> Self {
        let mut free = BTreeMap::new();
        if end > first { free.insert(first, end - first); }
        IovaSpace { free, used: 0 }
    }

    pub fn used_pages(&self) -> u64 { self.used }

    /// Take `[start, start+n)` out of the free space for good (a reserved region: the
    /// MSI window, a BAR, a unity map). Parts that are already taken are skipped.
    pub fn reserve(&mut self, start: u64, n: u64) {
        let end = start.saturating_add(n);
        let hits: alloc::vec::Vec<(u64, u64)> =
            self.free.range(..end).filter(|&(&s, &l)| s + l > start).map(|(&s, &l)| (s, l)).collect();
        for (s, l) in hits {
            self.free.remove(&s);
            if s < start { self.free.insert(s, start - s); }
            if s + l > end { self.free.insert(end, s + l - end); }
        }
    }

    /// `n` pages ending at or below page `limit` (exclusive), as high as possible.
    pub fn alloc(&mut self, n: u64, limit: u64) -> Option<u64> {
        if n == 0 { return None; }
        let (s, l) = self.free.range(..limit).rev().map(|(&s, &l)| (s, l))
            .find(|&(s, l)| (s + l).min(limit).saturating_sub(s) >= n)?;
        let top = (s + l).min(limit);
        let start = top - n;
        self.free.remove(&s);
        if start > s { self.free.insert(s, start - s); }
        if s + l > top { self.free.insert(top, s + l - top); }
        self.used += n;
        Some(start)
    }

    /// Give back `[start, start+n)` from `alloc`.
    pub fn free(&mut self, start: u64, n: u64) {
        let (mut s, mut l) = (start, n);
        if let Some((&ps, &pl)) = self.free.range(..s).next_back() {
            debug_assert!(ps + pl <= s, "iova double free at page {:#x}", start);
            if ps + pl == s { self.free.remove(&ps); s = ps; l += pl; }
        }
        if let Some(&nl) = self.free.get(&(start + n)) { self.free.remove(&(start + n)); l += nl; }
        self.free.insert(s, l);
        self.used -= n;
    }

    /// Number of free ranges (fragmentation, for tests).
    pub fn holes(&self) -> usize { self.free.len() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test_case]
    fn iova_top_down_below_limit() {
        let mut a = IovaSpace::new(1, 1 << 27);
        assert_eq!(a.alloc(4, 0x10_0000), Some(0x10_0000 - 4)); // 32-bit device: just under 4 GiB
        assert_eq!(a.alloc(1, 1 << 27), Some((1 << 27) - 1));
        assert_eq!(a.alloc(2, 0x10_0000), Some(0x10_0000 - 6));
        assert_eq!(a.used_pages(), 7);
        assert_eq!(a.alloc(1 << 30, 1 << 27), None);
    }

    #[test_case]
    fn iova_reserve_and_coalesce() {
        let mut a = IovaSpace::new(1, 0x10_0000);
        a.reserve(0xFEE00, 0x100); // MSI window
        let x = a.alloc(0x200, 0x10_0000).unwrap();
        assert!(x + 0x200 <= 0xFEE00 || x >= 0xFEF00, "{:#x}", x);
        let mut v = Vec::new();
        for i in 1..50 { v.push((a.alloc(i, 0x10_0000).unwrap(), i)); }
        for (i, &(s, n)) in v.iter().enumerate() { if i % 2 == 0 { a.free(s, n) } }
        for (i, &(s, n)) in v.iter().enumerate() { if i % 2 == 1 { a.free(s, n) } }
        a.free(x, 0x200);
        assert_eq!(a.used_pages(), 0);
        assert_eq!(a.holes(), 2, "everything coalesced except around the reserved window");
        a.reserve(0, 0x10_0000);
        assert_eq!(a.alloc(1, 0x10_0000), None);
    }
}
