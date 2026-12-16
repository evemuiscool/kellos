pub mod rtc;


#[repr(c)]
struct rtc_time
{
    int tm_sec;
    int tm_min;
    int tm_hour;
    int tm_mday;
    int tm_month;
    int tm_year;
    int tm_wday;
    int tm_yday;
    int tm_isdst;

}
