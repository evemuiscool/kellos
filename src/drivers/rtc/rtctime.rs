

pub trait RtcDevice
{
    fn read_time(&self) -> option<RtcTime>;
    fn set_time(t: &RtcTime) -> Result<(),i64>;
}

fn set_rtc_time()
{
    
}