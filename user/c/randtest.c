/* Random numbers for programs: getrandom's flags and errors, /dev/random and
 * /dev/urandom, /proc/sys/kernel/random, AT_RANDOM. Prints AT_RANDOM in hex (so that two
 * runs can be compared), then "randtest: ok" and exits 0, or prints the failures.
 * Everything but the write to /dev/random as a saved seed is the same on Linux. */
#include "sys.h"

#define EAGAIN_ 11
#define EFAULT_ 14
#define EINVAL_ 22
#define BIG (1 << 20)

static int fails;
static void check(const char *what, long got, long want) {
    if (got == want) return;
    fails++;
    print("FAIL "); print(what); print(": got "); print_num(got); print(", want "); print_num(want); print("\n");
}
static long getrandom(void *b, unsigned long n, unsigned flags) { return syscall3(SYS_getrandom, b, n, flags); }

/* Do two buffers share an 8-byte word at the same place, or is any word zero? */
static int alike(const unsigned long *a, const unsigned long *b, int words) {
    for (int i = 0; i < words; i++) if (a[i] == b[i] || !a[i]) return 1;
    return 0;
}
static long readfile(const char *path, char *b, long n) {
    int fd = open(path, 0, 0);
    if (fd < 0) return fd;
    long r = read(fd, b, n);
    close(fd);
    return r;
}

int main(int argc, char **argv) {
    unsigned long a[32], b[32];
    check("256 bytes", getrandom(a, 256, 0), 256);
    check("256 more", getrandom(b, 256, 1), 256);
    check("they differ", alike(a, b, 32), 0);
    check("GRND_RANDOM", getrandom(b, 16, 2), 16);
    check("GRND_INSECURE", getrandom(b, 16, 4), 16);
    check("nothing", getrandom(b, 0, 0), 0);
    check("both kinds", getrandom(b, 16, 6), -EINVAL_);
    check("an unknown flag", getrandom(b, 16, 8), -EINVAL_);
    check("a bad pointer", getrandom((void *)8, 16, 0), -EFAULT_);

    /* An odd length writes that many bytes and no more. */
    unsigned char odd[80];
    for (int i = 0; i < 80; i++) odd[i] = 0xAA;
    check("odd length", getrandom(odd, 67, 0), 67);
    int over = 0;
    for (int i = 67; i < 80; i++) over += odd[i] != 0xAA;
    check("nothing after it", over, 0);

    /* A long one arrives whole; one that runs off the mapping stops there. */
    unsigned char *m = mmap(0, BIG + 4096, 3, 0x22, -1, 0);
    check("a megabyte", getrandom(m, BIG, 0), BIG);
    long bits = 0;
    for (long i = 0; i < BIG; i++) for (int k = 0; k < 8; k++) bits += m[i] >> k & 1;
    check("half of its bits set", bits > BIG * 4 - 8000 && bits < BIG * 4 + 8000, 1);
    munmap(m + 4096, BIG);
    long r = getrandom(m, 8192, 0);
    check("part of it", r > 0 && r <= 4096, 1);

    const char *dev[] = { "/dev/random", "/dev/urandom" };
    for (int i = 0; i < 2; i++) {
        check(dev[i], readfile(dev[i], (char *)a, 256), 256);
        check(dev[i], readfile(dev[i], (char *)b, 256), 256);
        check("reads differ", alike(a, b, 32), 0);
        int fd = open(dev[i], 1, 0), n = 0;
        check("a seed", write(fd, a, 256), 256);
        check("RNDGETENTCNT", syscall3(SYS_ioctl, fd, 0x80045200, &n), 0);
        check("entropy", n, 256);
        close(fd);
    }

    char u[40], v[40];
    check("uuid", readfile("/proc/sys/kernel/random/uuid", u, 40), 37);
    check("uuid again", readfile("/proc/sys/kernel/random/uuid", v, 40), 37);
    u[36] = v[36] = 0;
    check("uuids differ", streq(u, v), 0);
    check("version 4", u[14], '4');
    check("boot_id", readfile("/proc/sys/kernel/random/boot_id", u, 40), 37);
    check("boot_id again", readfile("/proc/sys/kernel/random/boot_id", v, 40), 37);
    u[36] = v[36] = 0;
    check("one boot_id", streq(u, v), 1);

    unsigned long *p = (unsigned long *)argv + argc + 1;
    while (*p) p++; /* the environment */
    for (p++; *p && *p != 25; p += 2);
    check("AT_RANDOM", *p, 25);
    unsigned long *at = (unsigned long *)p[1];
    print_hex(at[0]); print(" "); print_hex(at[1]); print("\n");
    if (!fails) print("randtest: ok\n");
    return fails ? 1 : 0;
}
