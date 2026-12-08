//! Block-device files and the block-device page cache.
use super::{FileOps, Result};
use crate::syscall::errno::*;
use alloc::sync::Arc;

/// File operations for opening the block device `rdev`.
pub fn open_fops(_rdev: u64) -> Result<Arc<dyn FileOps>> { Err(ENXIO) }
