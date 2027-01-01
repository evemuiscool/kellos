//! Hardware drivers written in Rust, by device class. (Drivers in C live in
//! csrc/drivers/; NVIDIA's glue in csrc/nvidia/.) Subsystems that drivers plug into
//! stay outside: the block layer (block.rs), the network stack (net/), the VFS.
//!
//! - block: disk controllers (ATA PIO/bus-master, AHCI, NVMe)
//! - net: network cards (e1000, igb); the stack and DHCP are in crate::net
//! - input: keyboards and mice (PS/2)
//! - sound: Intel HD Audio, with ALSA and OSS device interfaces
//! - virtio: a hypervisor's devices: disks, network, console, input, screen, ...
//! - usb: the xHCI host controller and USB class drivers (HID, mass storage)
pub mod block;
pub mod input;
pub mod net;
pub mod sound;
pub mod usb;
pub mod rtc;
pub mod clocksource;
pub mod virtio;