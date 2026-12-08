//! Pipes and FIFOs.
use super::FileOps;
use alloc::sync::Arc;

struct NoFifo;
impl FileOps for NoFifo {}

/// File operations of a named FIFO.
pub fn fifo_fops() -> Arc<dyn FileOps> { Arc::new(NoFifo) }
