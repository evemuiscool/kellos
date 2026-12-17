

use crate::drivers::rtc::RtcDevice;
use crate::drivers::rtc::cmos::Cmos;
use crate::vfs::FileOps;
use crate::vfs::File;

static DEVICE: &dyn RtcDevice = &Cmos;

const RTC_RD_TIME: u64 = 0x80247009;
const RTC_SET_TIME: u64 = 0x4024700a;

struct RtcFile;
impl FileOps for RtcFile
{
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64>
    {
        match cmd {
            RTC_RD_TIME => 
            { 
                let time = DEVICE.read_time(); 
            }
            RTC_SET_TIME => { DEVICE.set_time();}
            _=>ERR(ENOTTY),
        }
    }

    fn seekable(&self) -> bool {false}
}