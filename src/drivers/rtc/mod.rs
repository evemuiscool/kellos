pub mod cmos;
pub mod rtctime;
pub mod dev;

#[repr(C)]
#[derive(Clone,Copy)]
pub struct RtcTime
{
    pub tm_sec: i32,
    pub tm_min: i32,
    pub tm_hour: i32,
    pub tm_mday: i32,
    pub tm_month: i32,
    pub tm_year: i32,
    pub tm_wday: i32,
    pub tm_yday: i32,
    pub tm_isdst: i32,

}


pub trait RtcDevice : Sync
{
    fn read_time(&self) -> Option<RtcTime>;
    fn set_time(&self, t: &RtcTime) -> Result<(),i64>;
}
