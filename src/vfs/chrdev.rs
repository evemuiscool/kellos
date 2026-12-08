//! The character-device registry (filled in by the device drivers).
use super::{FileOps, Result};
use crate::syscall::errno::*;
use alloc::sync::Arc;

/// File operations for opening the character device `rdev`.
pub fn open_fops(_rdev: u64) -> Result<Arc<dyn FileOps>> { Err(ENXIO) }
