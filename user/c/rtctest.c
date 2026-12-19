/* /dev/rtc0: RTC_RD_TIME gives a sane time, RTC_SET_TIME sets one that reads back,
 * bad dates are EINVAL, other ioctls ENOTTY, and only root may set the clock.
 * Puts the time it found back before it finishes (so the clock ends up the length
 * of the test behind). */
#include "sys.h"

#define SYS_setuid 105
#define EPERM 1
#define ENOTTY 25
#define EINVAL 22

#define RTC_RD_TIME 0x80247009
#define RTC_SET_TIME 0x4024700a

struct rtc_time { int sec, min, hour, mday, mon, year, wday, yday, isdst; };

static int fails;
static void check(const char *what, long r, long want) {
    if (r == want) return;
    print("rtctest: FAIL "); print(what); print(": "); print_num(r); print(", want "); print_num(want); print("\n"); fails++;
}
static long ioctl(int fd, unsigned long cmd, void *arg) { return syscall3(SYS_ioctl, fd, cmd, arg); }

static long set(int fd, int year, int mon, int mday, int hour, int min, int sec) {
    struct rtc_time t = { sec, min, hour, mday, mon - 1, year - 1900, 0, 0, 0 };
    return ioctl(fd, RTC_SET_TIME, &t);
}

int main(void) {
    struct rtc_time t, orig;
    int fd = open("/dev/rtc0", O_RDONLY, 0);
    check("open /dev/rtc0", fd >= 0, 1);

    check("RTC_RD_TIME", ioctl(fd, RTC_RD_TIME, &orig), 0);
    check("year >= 2000", orig.year >= 100, 1);
    check("month 0-11", orig.mon >= 0 && orig.mon <= 11, 1);
    check("day 1-31", orig.mday >= 1 && orig.mday <= 31, 1);
    check("hour 0-23", orig.hour >= 0 && orig.hour <= 23, 1);

    /* 2030-06-15 (a Saturday, day 165 of the year) 13:34:10: 1 PM, so a 12-hour
     * chip has to get the PM bit right. Seconds start at 10 so a tick can't roll
     * the minute over before the read. */
    check("RTC_SET_TIME", set(fd, 2030, 6, 15, 13, 34, 10), 0);
    check("RTC_RD_TIME after set", ioctl(fd, RTC_RD_TIME, &t), 0);
    check("year", t.year, 130);
    check("month", t.mon, 5);
    check("day", t.mday, 15);
    check("hour", t.hour, 13);
    check("minute", t.min, 34);
    check("second", t.sec >= 10 && t.sec <= 15, 1);
    check("weekday", t.wday, 6);
    check("day of year", t.yday, 165);

    check("Feb 29 in a leap year", set(fd, 2032, 2, 29, 0, 0, 0), 0);
    check("Feb 29 otherwise", set(fd, 2031, 2, 29, 0, 0, 0), -EINVAL);
    check("April 31", set(fd, 2030, 4, 31, 0, 0, 0), -EINVAL);
    check("month 13", set(fd, 2030, 13, 1, 0, 0, 0), -EINVAL);
    check("hour 24", set(fd, 2030, 1, 1, 24, 0, 0), -EINVAL);
    check("year 1999", set(fd, 1999, 1, 1, 0, 0, 0), -EINVAL);
    check("year 2100", set(fd, 2100, 1, 1, 0, 0, 0), -EINVAL);
    /* Syzkaller: converting these to a calendar year and month overflowed and panicked. */
    struct rtc_time big_year = { 0, 0, 0, 1, 0, 0x7fffffff, 0, 0, 0 }, big_month = { 0, 0, 0, 1, 0x7fffffff, 130, 0, 0, 0 };
    check("huge year", ioctl(fd, RTC_SET_TIME, &big_year), -EINVAL);
    check("huge month", ioctl(fd, RTC_SET_TIME, &big_month), -EINVAL);
    check("bad pointer", ioctl(fd, RTC_RD_TIME, (void *)8), -14);  /* EFAULT */
    check("unknown ioctl", ioctl(fd, 0x7001, &t), -ENOTTY);

    check("restore", ioctl(fd, RTC_SET_TIME, &orig), 0);

    /* Last, since there's no way back to root: anyone may read, only root may set. */
    check("setuid(1000)", syscall3(SYS_setuid, 1000, 0, 0), 0);
    check("RTC_RD_TIME as a user", ioctl(fd, RTC_RD_TIME, &t), 0);
    check("RTC_SET_TIME as a user", ioctl(fd, RTC_SET_TIME, &t), -EPERM);

    close(fd);
    if (fails) return 1;
    print("rtctest: ok\n");
    return 0;
}
