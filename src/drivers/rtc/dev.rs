//! /dev/rtc0: the RTC as a character device, for hwclock and friends. Two ioctls:
//! RTC_RD_TIME reads the clock into a user's struct rtc_time, RTC_SET_TIME sets it
//! from one (root only, like Linux's CAP_SYS_TIME).
use crate::drivers::rtc::cmos::Cmos;
use crate::drivers::rtc::{RtcDevice, RtcTime};
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user};
use crate::vfs::{chrdev, devfs, File, FileOps, Result};
use alloc::sync::Arc;

/// The clock behind /dev/rtc0. Another chip would only change this line.
static DEVICE: &dyn RtcDevice = &Cmos;

/// _IOR('p', 0x09, struct rtc_time) and _IOW('p', 0x0a, struct rtc_time).
const RTC_RD_TIME: u64 = 0x80247009;
const RTC_SET_TIME: u64 = 0x4024700a;

/// One open /dev/rtc0. Nothing to remember per open, so no fields.
struct RtcFile;

impl FileOps for RtcFile {
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        match cmd {
            RTC_RD_TIME => {
                // None means the chip isn't there (or never stopped updating): EIO.
                let t = DEVICE.read_time().ok_or(EIO)?;
                // arg is the address of the caller's struct; write_user checks it's
                // theirs and writable (EFAULT if not) before copying.
                write_user(arg, t)?;
                Ok(0)
            }
            RTC_SET_TIME => {
                if crate::cred::current().euid != 0 { return Err(EPERM); }
                // Copy the caller's struct in, then let the chip validate it (EINVAL).
                let t: RtcTime = read_user(arg)?;
                DEVICE.set_time(&t)?;
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }

    fn seekable(&self) -> bool { false }
}

/// The only minor is 0 (rtc0).
fn open(minor: u32) -> Result<Arc<dyn FileOps>> {
    if minor != 0 { return Err(ENODEV); }
    Ok(Arc::new(RtcFile))
}

/// Register the driver on a free major (Linux's is dynamic too) and make /dev/rtc0.
pub fn init() {
    let Some(major) = chrdev::free_major(254, 234) else { return };
    if chrdev::register(major, "rtc", open).is_err() { return; }
    let _ = devfs::add_char_node("rtc0", 0o644, major, 0);
}
