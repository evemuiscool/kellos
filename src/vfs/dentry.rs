//! The dentry cache: names -> inodes.
//!
//! A `Dentry` is one name in one directory: its parent (a strong reference, so a
//! dentry keeps the whole chain up to its filesystem root alive: getcwd and /proc fd
//! links walk it), its name, and its inode (`None` for a negative entry: "this name
//! does not exist", which saves asking the filesystem again).
//!
//! Directories find cached children through a map of *weak* references; what keeps an
//! unused dentry cached is the global LRU, which holds a strong reference to the most
//! recently used `DCACHE_MAX` dentries. Anything else holding a dentry (an open file, a
//! cwd, a mount point, a child) keeps it alive too. Evicting a dentry from the LRU drops
//! that reference; if nothing else uses it, it is freed and so (possibly) is its inode.
//! Memory pressure trims the LRU through a shrinker.
//!
//! A deleted or replaced name is *unhashed*: removed from its parent's map and the LRU,
//! but anything still holding the dentry (an open file) keeps its inode.
//!
//! Locks: `LRU` (one global SpinLockNoIrq) and each dentry's `inner`; never nested in
//! either direction (see sync/mod.rs). Dentries and inodes may be freed when an `Arc`
//! drops, which can mean disk I/O, so nothing drops one while holding either lock.
use super::{InodeRef, SuperBlock};
use crate::sync::SpinLockNoIrq;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub type DentryRef = Arc<Dentry>;

pub struct Dentry {
    pub sb: Arc<SuperBlock>,
    inner: SpinLockNoIrq<Inner>,
    /// Mounts sitting on this dentry.
    pub mounted: AtomicU32,
    /// Key in the LRU (0: not in it).
    lru_key: AtomicU64,
}

struct Inner {
    name: String,
    parent: Option<DentryRef>,
    inode: Option<InodeRef>,
    children: BTreeMap<String, Weak<Dentry>>,
    /// Reachable by name from its parent.
    hashed: bool,
}

impl Dentry {
    /// The root dentry of a filesystem.
    pub fn new_root(sb: &Arc<SuperBlock>, inode: InodeRef) -> DentryRef {
        Arc::new(Dentry {
            sb: sb.clone(),
            inner: SpinLockNoIrq::new(Inner { name: String::from("/"), parent: None, inode: Some(inode), children: BTreeMap::new(), hashed: true }),
            mounted: AtomicU32::new(0),
            lru_key: AtomicU64::new(0),
        })
    }

    /// A dentry not reachable by name (pipes, sockets, procfs entries).
    pub fn new_anon(sb: &Arc<SuperBlock>, parent: Option<DentryRef>, name: &str, inode: InodeRef) -> DentryRef {
        Arc::new(Dentry {
            sb: sb.clone(),
            inner: SpinLockNoIrq::new(Inner { name: String::from(name), parent, inode: Some(inode), children: BTreeMap::new(), hashed: false }),
            mounted: AtomicU32::new(0),
            lru_key: AtomicU64::new(0),
        })
    }

    pub fn name(&self) -> String { self.inner.lock().name.clone() }
    pub fn parent(&self) -> Option<DentryRef> { self.inner.lock().parent.clone() }
    pub fn inode(&self) -> Option<InodeRef> { self.inner.lock().inode.clone() }
    pub fn is_negative(&self) -> bool { self.inner.lock().inode.is_none() }
    pub fn is_root(&self) -> bool { self.inner.lock().parent.is_none() }
    pub fn is_hashed(&self) -> bool { self.inner.lock().hashed }
    pub fn is_mountpoint(&self) -> bool { self.mounted.load(Ordering::Relaxed) != 0 }

    /// Give a negative dentry its new inode (after create/mkdir/...).
    pub fn instantiate(&self, inode: InodeRef) {
        let old = core::mem::replace(&mut self.inner.lock().inode, Some(inode));
        debug_assert!(old.is_none());
    }

    /// Number of cached children (diagnostics).
    pub fn cached_children(&self) -> usize { self.inner.lock().children.values().filter(|w| w.strong_count() > 0).count() }
}

/// The cached child `name` of `parent`, if any (positive or negative).
pub fn d_lookup(parent: &DentryRef, name: &str) -> Option<DentryRef> {
    let d = parent.inner.lock().children.get(name).and_then(|w| w.upgrade())?;
    if !d.is_hashed() { return None; }
    touch(&d);
    Some(d)
}

/// A new dentry `name` under `parent`. With `cache`, it is reachable by name (and goes on
/// the LRU); otherwise it lives only as long as its users.
pub fn d_alloc(parent: &DentryRef, name: &str, inode: Option<InodeRef>, cache: bool) -> DentryRef {
    let d = Arc::new(Dentry {
        sb: parent.sb.clone(),
        inner: SpinLockNoIrq::new(Inner { name: String::from(name), parent: Some(parent.clone()), inode, children: BTreeMap::new(), hashed: cache }),
        mounted: AtomicU32::new(0),
        lru_key: AtomicU64::new(0),
    });
    if cache {
        let old = parent.inner.lock().children.insert(String::from(name), Arc::downgrade(&d));
        drop(old); // a Weak: dropping it frees nothing
        touch(&d);
    }
    d
}

/// The name was deleted (unlink, rmdir, replaced by rename): the dentry is unhashed.
/// Anything still holding it (an open file, a cwd) keeps its inode; later lookups of the
/// name make a fresh (negative) dentry.
pub fn d_delete(d: &DentryRef) { unhash(d) }

/// Remove from the parent's name map and the LRU.
pub fn unhash(d: &DentryRef) {
    let (parent, name) = {
        let mut i = d.inner.lock();
        if !i.hashed { return; }
        i.hashed = false;
        (i.parent.clone(), i.name.clone())
    };
    if let Some(p) = parent {
        let mut pi = p.inner.lock();
        if pi.children.get(&name).is_some_and(|w| core::ptr::eq(w.as_ptr(), Arc::as_ptr(d))) {
            pi.children.remove(&name);
        }
    }
    let victim = unlru(d);
    drop(victim); // not the last reference: the caller holds one
}

/// Move `d` to `new_parent`/`new_name` (rename). Whatever was cached under the new name
/// must have been dealt with (`d_delete`) first.
pub fn d_move(d: &DentryRef, new_parent: &DentryRef, new_name: &str) {
    let (old_parent, old_name) = {
        let i = d.inner.lock();
        (i.parent.clone(), i.name.clone())
    };
    if let Some(op) = &old_parent {
        let mut pi = op.inner.lock();
        if pi.children.get(&old_name).is_some_and(|w| core::ptr::eq(w.as_ptr(), Arc::as_ptr(d))) {
            pi.children.remove(&old_name);
        }
    }
    let replaced_parent = {
        let mut i = d.inner.lock();
        i.name = String::from(new_name);
        i.hashed = true;
        core::mem::replace(&mut i.parent, Some(new_parent.clone()))
    };
    let old = new_parent.inner.lock().children.insert(String::from(new_name), Arc::downgrade(d));
    drop(old);
    touch(d);
    drop(replaced_parent); // the old parent stays alive through our caller's path
}

/// Swap two dentries' places (RENAME_EXCHANGE).
pub fn d_exchange(a: &DentryRef, b: &DentryRef) {
    let (ap, an) = { let i = a.inner.lock(); (i.parent.clone().unwrap(), i.name.clone()) };
    let (bp, bn) = { let i = b.inner.lock(); (i.parent.clone().unwrap(), i.name.clone()) };
    {
        let mut i = a.inner.lock();
        i.name = bn.clone();
        i.parent = Some(bp.clone());
    }
    {
        let mut i = b.inner.lock();
        i.name = an.clone();
        i.parent = Some(ap.clone());
    }
    let o1 = bp.inner.lock().children.insert(bn, Arc::downgrade(a));
    let o2 = ap.inner.lock().children.insert(an, Arc::downgrade(b));
    drop((o1, o2));
}

impl Drop for Dentry {
    fn drop(&mut self) {
        let i = self.inner.get_mut();
        if let Some(p) = &i.parent {
            let mut pi = p.inner.lock();
            if pi.children.get(&i.name).is_some_and(|w| w.strong_count() == 0) {
                pi.children.remove(&i.name);
            }
        }
    }
}

// ---------------- the LRU ----------------

/// Unused dentries kept cached.
pub const DCACHE_MAX: usize = 8192;

struct Lru { map: BTreeMap<u64, DentryRef>, next: u64 }

static LRU: SpinLockNoIrq<Lru> = SpinLockNoIrq::new(Lru { map: BTreeMap::new(), next: 1 });

/// Mark `d` as just used. Hashed dentries only.
pub fn touch(d: &DentryRef) {
    let mut victims = Vec::new();
    {
        let mut l = LRU.lock();
        let key = l.next;
        l.next += 1;
        let old = d.lru_key.swap(key, Ordering::Relaxed);
        if old != 0 { if let Some(x) = l.map.remove(&old) { victims.push(x); } }
        l.map.insert(key, d.clone());
        while l.map.len() > DCACHE_MAX {
            let (_, v) = l.map.pop_first().unwrap();
            v.lru_key.store(0, Ordering::Relaxed);
            victims.push(v);
        }
    }
    drop(victims); // outside the lock: may free inodes
}

fn unlru(d: &DentryRef) -> Option<DentryRef> {
    let key = d.lru_key.swap(0, Ordering::Relaxed);
    if key == 0 { return None; }
    LRU.lock().map.remove(&key)
}

/// Drop up to `n` of the least recently used dentries from the cache; returns how many
/// left it. (The memory comes back only for those nothing else uses.)
pub fn shrink(n: usize) -> usize {
    let victims: Vec<DentryRef> = {
        let mut l = LRU.lock();
        let mut v = Vec::new();
        while v.len() < n {
            let Some((_, d)) = l.map.pop_first() else { break };
            d.lru_key.store(0, Ordering::Relaxed);
            v.push(d);
        }
        v
    };
    let n = victims.len();
    drop(victims);
    n
}

/// Forget every cached dentry of `sb` (before unmounting it).
pub fn purge_sb(sb: &Arc<SuperBlock>) {
    let victims: Vec<DentryRef> = {
        let mut l = LRU.lock();
        let keys: Vec<u64> = l.map.iter().filter(|(_, d)| Arc::ptr_eq(&d.sb, sb)).map(|(k, _)| *k).collect();
        keys.into_iter().filter_map(|k| l.map.remove(&k)).inspect(|d| d.lru_key.store(0, Ordering::Relaxed)).collect()
    };
    drop(victims);
}

/// Dentries on the LRU.
pub fn cached() -> usize { LRU.lock().map.len() }
