//! Disk controllers. They register disks with crate::block.
pub mod ahci;
pub mod ata;
pub mod nvme;
