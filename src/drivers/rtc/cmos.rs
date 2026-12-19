
use x86_64::instructions::port::Port;
use crate::drivers::rtc::RtcDevice;
use crate::time::days_from_civil;
use super::RtcTime;
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::EINVAL;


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
    let tmYear = y as i32 + 100; // as i32 first: a bad chip can return more than 155
    let month = mo as i32 -1;
    let jan1 = days_from_civil(2000 + y as i64,1,1);
    let rtcTime =  RtcTime{tm_sec : s as i32,tm_min: mi as i32,tm_hour:h as i32,tm_mday: d as i32,tm_month: month as i32, tm_year: tmYear as i32,tm_wday: (days+4).rem_euclid(7) as i32,tm_yday:(days - jan1) as i32,tm_isdst: 0}; //rem_euclid ensures there is never a negative value if someone fucks with the clock and sets it before 1970. 
    Some(rtcTime)

}


/// Set the clock to `t`. EINVAL, with the clock untouched, if a field is out of range
/// or the year isn't 2000-2099 (the chip keeps two digits).
pub(crate) fn write_time(t: &RtcTime) -> Result<(), i64> {
    // Check everything before touching the chip: never half-write the clock.
    // Saturating: these come straight from the user, and a huge one is just out of range.
    let year = t.tm_year.saturating_add(1900);
    let month = t.tm_month.saturating_add(1);
    let month_days = match month {
        2 => if year % 4 == 0 { 29 } else { 28 }, // every 4th year is a leap year in 2000-2099
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(0..=59).contains(&t.tm_sec) || !(0..=59).contains(&t.tm_min) || !(0..=23).contains(&t.tm_hour)
        || !(1..=12).contains(&month) || !(1..=month_days).contains(&t.tm_mday) || !(2000..=2099).contains(&year)
    {
        return Err(EINVAL);
    }

    // In range, so these fit in a u8.
    let mut secs = t.tm_sec as u8;
    let mut mins = t.tm_min as u8;
    let mut hours = t.tm_hour as u8;
    let mut days = t.tm_mday as u8;
    let mut months = month as u8;
    let mut years = (year - 2000) as u8;

    let _guard = CMOS_LOCK.lock();
    let b = cmos(0x0B);
    // Encode for the chip's format: 24h -> 12h first, then BCD, then the PM bit.
    let mut pm = false;
    if b & 0x02 == 0 { let (n, p) = hour_to_12h(hours); hours = n; pm = p; } // 12-hour mode
    if b & 0x04 == 0 { // BCD
        secs = bcd_encode(secs); mins = bcd_encode(mins); hours = bcd_encode(hours);
        days = bcd_encode(days); months = bcd_encode(months); years = bcd_encode(years);
    }
    if pm { hours |= 0x80; }

    cmos_write(0x0B, b | 0x80); // SET: stop updates while the six registers change
    cmos_write(0, secs);
    cmos_write(2, mins);
    cmos_write(4, hours);
    cmos_write(7, days);
    cmos_write(8, months);
    cmos_write(9, years);
    cmos_write(0x0B, b & !0x80); // resume updates
    Ok(())
}

pub struct Cmos;
impl RtcDevice for Cmos{
    
    fn read_time(&self) -> Option<RtcTime>
    {
       let value = read_time();
       return  value;
    }
    fn set_time(&self, t:&RtcTime) -> Result<(), i64> 
    {
       let value =  write_time(t);
       return  value;
    }
}
/// A number (0-99) in BCD, the chip's format when register B's DM bit is 0:
/// the tens digit in the top four bits, the units in the bottom four (45 -> 0x45).
fn bcd_encode(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

/// A 24-hour hour (0-23) as the chip holds it in 12-hour mode: the hour number
/// (1-12) and whether it is PM. Midnight is 12 AM, noon is 12 PM.
fn hour_to_12h(h: u8) -> (u8, bool) {
    let pm = h >= 12;
    let n = match h % 12 { 0 => 12, n => n };
    (n, pm)
}

#[test_case]
fn bcd_encode_puts_tens_in_the_top_nibble() {
    assert_eq!(bcd_encode(0), 0x00);
    assert_eq!(bcd_encode(9), 0x09);
    assert_eq!(bcd_encode(10), 0x10);
    assert_eq!(bcd_encode(45), 0x45);
    assert_eq!(bcd_encode(59), 0x59);
    assert_eq!(bcd_encode(99), 0x99);
}

#[test_case]
fn hour_to_12h_handles_midnight_and_noon() {
    assert_eq!(hour_to_12h(0), (12, false));  // midnight: 12 AM
    assert_eq!(hour_to_12h(1), (1, false));
    assert_eq!(hour_to_12h(11), (11, false));
    assert_eq!(hour_to_12h(12), (12, true));  // noon: 12 PM
    assert_eq!(hour_to_12h(13), (1, true));
    assert_eq!(hour_to_12h(23), (11, true));
}
