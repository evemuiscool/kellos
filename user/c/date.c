/* date: current UTC time from clock_gettime(CLOCK_REALTIME) */
#include "sys.h"

static void two(long v) { char b[3] = {'0' + v / 10, '0' + v % 10, 0}; print(b); }

int main(void) {
    struct timespec ts;
    clock_gettime(0, &ts);
    long t = ts.tv_sec, days = t / 86400, rem = t % 86400;
    /* civil_from_days (Howard Hinnant) */
    long z = days + 719468, era = (z >= 0 ? z : z - 146096) / 146097;
    long doe = z - era * 146097, yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    long y = yoe + era * 400, doy = doe - (365 * yoe + yoe / 4 - yoe / 100), mp = (5 * doy + 2) / 153;
    long d = doy - (153 * mp + 2) / 5 + 1, m = mp < 10 ? mp + 3 : mp - 9;
    if (m <= 2) y++;
    static const char *wd[] = {"Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"};
    static const char *mn[] = {"Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"};
    print(wd[days % 7]); print(" "); print(mn[m - 1]); print(" "); two(d); print(" ");
    two(rem / 3600); print(":"); two(rem / 60 % 60); print(":"); two(rem % 60);
    print(" UTC "); print_num(y); print("\n");
    return 0;
}
