/* Syzkaller regression: lseek(fd, 2^63 - 1, SEEK_END) on a /proc file overflowed adding the
 * offset to the size and panicked the kernel; SEEK_CUR did too, and so did both on a block
 * device. Linux: EINVAL, and the position stays where it was.
 * The files to try besides /proc/meminfo and itself (a block device) are the arguments.
 * Passes if every call returns Linux's answer and the kernel is still up. */
#include "sys.h"

#define SYS_lseek 8
#define EINVAL 22
#define MAX 0x7fffffffffffffffL

static int fails;
static void check(const char *file, const char *what, long r, long want) {
    if (r == want) return;
    print("repro_lseek: FAIL "); print(file); print(" "); print(what); print(": "); print_num(r);
    print(", want "); print_num(want); print("\n"); fails++;
}
static long seek(long fd, long off, long whence) { return syscall6(SYS_lseek, fd, off, whence, 0, 0, 0); }

static void try_file(const char *file) {
    char c;
    long fd = open(file, O_RDONLY, 0);
    check(file, "opens", fd >= 0, 1);
    if (fd < 0) return;
    long end = seek(fd, 0, 2);
    check(file, "has a size", end > 0, 1);
    check(file, "SEEK_SET", seek(fd, 1, 0), 1);
    check(file, "SEEK_END overflow", seek(fd, MAX, 2), -EINVAL);
    check(file, "SEEK_CUR overflow", seek(fd, MAX, 1), -EINVAL);
    check(file, "SEEK_END before 0", seek(fd, -MAX - 1, 2), -EINVAL);
    check(file, "SEEK_CUR before 0", seek(fd, -MAX - 1, 1), -EINVAL);
    check(file, "position kept", seek(fd, 0, 1), 1);
    check(file, "SEEK_END", seek(fd, -1, 2), end - 1);
    check(file, "past the end", seek(fd, end + 5, 0), end + 5);
    check(file, "read past the end", read(fd, &c, 1), 0);
    close(fd);
}

int main(int argc, char **argv) {
    try_file("/proc/meminfo");
    try_file("/usr/bin/repro_lseek");
    for (int i = 1; i < argc; i++) try_file(argv[i]);
    if (fails) return 1;
    print("repro_lseek: ok\n");
    return 0;
}
