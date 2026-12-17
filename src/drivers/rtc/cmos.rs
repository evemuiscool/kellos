
use x86_64::instructions::port::Port;
use crate::time::days_from_civil;
use super::RtcTime;
use crate::sync::{SpinLockNoIrq};


static CMOS_LOCK: SpinLockNoIrq<()> = SpinLockNoIrq::new(());

//read and write memory values for cmos.
fn cmos(reg: u8) -> u8 {
    unsafe {
        Port::<u8>::new(0x70).write(reg | 0x80); // bit 7: keep NMIs disabled
        Port::<u8>::new(0x71).read()
    }
}

fn cmos_write(reg:u8,value:u8)
{
    unsafe{
        Port::<u8>::new(0x70).write(reg | 0x80); //bit 7 keep NMIs disabled
        Port::<u8>::new(0x71).write(value);
    }
}

/// RTC time from CMOS 
pub(crate) fn read_time() -> Option<RtcTime> {

    let guard = CMOS_LOCK.lock();
    if cmos(0x0A) == 0xFF && cmos(0x0B) == 0xFF && cmos(0x00) == 0xFF { return None; }
    // Wait out an update in progress (it lasts < 2 ms; bounded in case the chip is odd).
    let raw_end = unsafe { core::arch::x86_64::_rdtsc() } + 50_000_000;
    while cmos(0x0A) & 0x80 != 0 {
        if unsafe { core::arch::x86_64::_rdtsc() } > raw_end { return None; }
    }
    let (mut s, mut mi, mut h, mut d, mut mo, mut y) = (cmos(0), cmos(2), cmos(4), cmos(7), cmos(8), cmos(9));
    let b = cmos(0x0B);
    let bcd = |v: u8| (v & 0x0F) + (v >> 4) * 10;
    let pm = h & 0x80 != 0;
    h &= 0x7F;
    if b & 0x04 == 0 { s = bcd(s); mi = bcd(mi); h = bcd(h); d = bcd(d); mo = bcd(mo); y = bcd(y); }
    if b & 0x02 == 0 { h = (h % 12);
       if(pm){
            h= ( h + 12);
       } 
       } // 12-hour mode
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 { return None; }
    let days = days_from_civil(2000 + y as i64, mo as u32, d as u32);
    let tmYear = y + 100;
    let month = mo as i32 -1;
    let jan1 = days_from_civil(2000 + y as i64,1,1);
    let rtcTime =  RtcTime{tm_sec : s as i32,tm_min: mi as i32,tm_hour:h as i32,tm_mday: d as i32,tm_month: month as i32, tm_year: tmYear as i32,tm_wday: (days+4).rem_euclid(7) as i32,tm_yday:(days - jan1) as i32,tm_isdst: 0}; //rem_euclid ensures there is never a negative value if someone fucks with the clock and sets it before 1970. 
    Some(rtcTime)

}


fn write_rtc(t: &RtcTime)
{
    let guard = CMOS_LOCK.lock();
    let b = cmos(0x0B);
    cmos_write(0x0B, b | 0x80);//stop updates
    cmos_write(0x0B, b & !0x80); //stop clock
    let mut h = cmos(4);
    let bcd = |v: u8| (v & 0x0F) + (v >> 4) * 10;
    let pm = h & 0x80 != 0;

    h &= 0x7F;


    let mut secs= t.tm_sec as u8;
    let mut mins = t.tm_min as u8;
    let mut hours=t.tm_hour as u8;
    let mut days =t.tm_mday as u8;
    let mut months=(t.tm_month + 1) as u8;
    let mut years= (t.tm_year - 100) as u8;

    if b & 0x04 == 0 { secs = bcd(secs); mins = bcd(mins); hours = bcd(hours); days = bcd(days); months = bcd(months); years = bcd(years); }
    if b & 0x02 == 0 { hours = (hours % 12);
       if(pm){
            hours = ( hours + 12);
       } 
       } // 12-hour mode



    cmos_write(0, secs);
    cmos_write(2, mins);
    cmos_write(4, hours);
    cmos_write(7, days);
    cmos_write(8, months);
    cmos_write(9, years);
}