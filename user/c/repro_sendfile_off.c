/* Syzkaller regression: sendfile with a user offset near 2^64 (a negative loff_t) added
 * the bytes copied to it unchecked and panicked ("attempt to add with overflow",
 * vfs::syscalls::sys_sendfile). Linux: EINVAL for a negative offset, and the count is cut
 * so the end stays at or below 2^63 - 1. Passes if both behave like that. */
#include "sys.h"

#define SYS_sendfile 40
#define EINVAL 22

int main(void) {
    int zero = open("/dev/zero", O_RDONLY, 0), null = open("/dev/null", O_WRONLY, 0);
    int fails = 0;
    long off = -4096;
    long r = syscall6(SYS_sendfile, null, zero, (long)&off, 65536, 0, 0);
    if (r != -EINVAL || off != -4096) { print("repro_sendfile_off: FAIL negative offset: "); print_num(r); print("\n"); fails++; }
    off = 0x7fffffffffffffffL - 10;
    r = syscall6(SYS_sendfile, null, zero, (long)&off, 65536, 0, 0);
    if (r > 10 || (r >= 0 && off != 0x7fffffffffffffffL - 10 + r)) {
        print("repro_sendfile_off: FAIL offset near the top: "); print_num(r); print(", offset "); print_hex(off); print("\n"); fails++;
    }
    if (fails) return 1;
    print("repro_sendfile_off: ok\n");
    return 0;
}
