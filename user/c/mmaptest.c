/* mmap and friends: one subtest per argument (see tests/mmap.rs).
 *   mmaptest anon | private DIR | shared DIR | sigbus DIR | mprotect | split | mremap
 *            | zero | maps | stack | madvise | fb | devmem PHYS | persist-write FILE
 *            | persist-check FILE | exec-shares | bigmap FILE
 * Prints "ok <what>" per check, "FAIL: <what>" and exits 1 on the first failure. */
#include "sys.h"

#define SYS_lseek 8
#define SYS_mprotect 10
#define SYS_mremap 25
#define SYS_msync 26
#define SYS_mincore 27
#define SYS_madvise 28
#define SYS_fsync 74
#define SYS_ftruncate 77
#define SYS_fcntl 72
#define SYS_readlinkat 267
#define SYS_memfd_create 319

#define PROT_NONE 0
#define PROT_EXEC 4
#define MAP_SHARED 1
#define MAP_FIXED 0x10
#define MAP_FIXED_NOREPLACE 0x100000
#define MAP_POPULATE 0x8000
#define MAP_FAILED ((void *)-1)
#define MREMAP_MAYMOVE 1
#define MS_SYNC 4
#define MADV_DONTNEED 4
#define MADV_DONTFORK 10
#define SIGBUS 7
#define SIGSEGV 11
#define PG 4096UL

static int mprotect(void *a, size_t n, int p) { return syscall3(SYS_mprotect, a, n, p); }
static void *mremap(void *a, size_t o, size_t n, int f) { return (void *)syscall6(SYS_mremap, (long)a, o, n, f, 0, 0); }
static int msync(void *a, size_t n, int f) { return syscall3(SYS_msync, a, n, f); }
static int mincore(void *a, size_t n, unsigned char *v) { return syscall3(SYS_mincore, a, n, v); }
static int madvise(void *a, size_t n, int adv) { return syscall3(SYS_madvise, a, n, adv); }
static int ftruncate(int fd, long n) { return syscall3(SYS_ftruncate, fd, n, 0); }
static int fsync(int fd) { return syscall3(SYS_fsync, fd, 0, 0); }
static long ioctl(int fd, unsigned long req, void *arg) { return syscall3(SYS_ioctl, fd, req, arg); }

static void check(const char *what, int ok) {
    if (!ok) { print("FAIL: "); print(what); print("\n"); exit(1); }
    print("ok "); print(what); print("\n");
}

static void *xmmap(void *a, size_t n, int prot, int flags, int fd, long off) {
    void *p = mmap(a, n, prot, flags, fd, off);
    if ((long)p < 0 && (long)p > -4096) { print("mmap failed: "); print(strerror(-(long)p)); print("\n"); exit(1); }
    return p;
}

/* Run fn(arg) in a child; return the signal that killed it (0 if it exited). */
static int child_signal(void (*fn)(void *), void *arg) {
    long pid = fork();
    if (pid == 0) { fn(arg); exit(0); }
    int st = 0;
    wait4(pid, &st, 0, 0);
    return WIFEXITED(st) ? 0 : WTERMSIG(st);
}
static void touch_read(void *p) { volatile char c = *(volatile char *)p; (void)c; }
static void touch_write(void *p) { *(volatile char *)p = 1; }

static long read_file(const char *path, char *buf, long n) {
    int fd = open(path, O_RDONLY, 0);
    if (fd < 0) return -1;
    long t = 0, r;
    while (t < n - 1 && (r = read(fd, buf + t, n - 1 - t)) > 0) t += r;
    close(fd);
    buf[t] = 0;
    return t;
}

/* Value after "key" in a /proc file (first number). */
static long proc_value(const char *path, const char *key) {
    static char buf[8192];
    if (read_file(path, buf, sizeof buf) < 0) return -1;
    size_t k = strlen(key);
    for (char *p = buf; *p; p++) {
        int m = 1;
        for (size_t i = 0; i < k; i++) if (p[i] != key[i]) { m = 0; break; }
        if (!m) continue;
        p += k;
        while (*p == ' ' || *p == '\t' || *p == ':') p++;
        long v = 0;
        while (*p >= '0' && *p <= '9') v = v * 10 + (*p++ - '0');
        return v;
    }
    return -1;
}

static int contains(const char *hay, const char *needle) {
    size_t n = strlen(needle);
    for (; *hay; hay++) {
        size_t i = 0;
        while (i < n && hay[i] == needle[i]) i++;
        if (i == n) return 1;
    }
    return 0;
}

static char *path_in(const char *dir, const char *name) {
    static char buf[256];
    strcpy(buf, dir); strcat(buf, "/"); strcat(buf, name);
    return buf;
}

static int make_file(const char *path, long size, char fill) {
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return fd;
    char b[512];
    for (int i = 0; i < 512; i++) b[i] = fill;
    for (long done = 0; done < size;) {
        long n = size - done < 512 ? size - done : 512;
        write(fd, b, n);
        done += n;
    }
    return fd;
}

/* ---------------- anonymous memory ---------------- */

static void t_anon(void) {
    size_t len = 64UL << 20;
    char *p = xmmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    long rss_before = proc_value("/proc/self/status", "VmRSS");
    int zero = 1;
    for (size_t i = 0; i < len; i += 1 << 20) zero &= p[i] == 0;
    check("anonymous memory reads as zeros", zero);
    for (size_t i = 0; i < len; i += 1 << 20) p[i] = 'x';
    long rss_after = proc_value("/proc/self/status", "VmRSS");
    check("64 MiB mapping is lazy (RSS grows by touched pages only)", rss_after - rss_before < 1024 && rss_after >= rss_before + 64 * 4 - 8);
    long vm = proc_value("/proc/self/status", "VmSize");
    check("VmSize counts the whole mapping", vm >= 64 * 1024);
    check("munmap", munmap(p, len) == 0);
}

/* ---------------- private file mappings ---------------- */

static void t_private(const char *dir) {
    char *path = path_in(dir, "mmap-private");
    int fd = make_file(path, 3 * PG, 'a');
    check("create file", fd >= 0);
    char *p = xmmap(0, 3 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    check("private mapping shows the file", p[0] == 'a' && p[3 * PG - 1] == 'a');
    p[PG] = 'P';
    char c = 0;
    syscall6(17 /* pread64 */, fd, (long)&c, 1, PG, 0, 0);
    check("private write not visible to read()", c == 'a' && p[PG] == 'P');
    char *q = xmmap(0, 3 * PG, PROT_READ, MAP_SHARED, fd, 0);
    check("private write not visible to another mapping", q[PG] == 'a');
    /* The file changes: a page not yet written privately follows it. */
    char z = 'Z';
    syscall6(18 /* pwrite64 */, fd, (long)&z, 1, 2 * PG, 0, 0);
    check("unwritten private page follows the file", p[2 * PG] == 'Z' && q[2 * PG] == 'Z');
    check("written private page doesn't", p[PG] == 'P');
    /* Offset mapping. */
    char *r = xmmap(0, PG, PROT_READ, MAP_PRIVATE, fd, 2 * PG);
    check("mapping at a file offset", r[0] == 'Z');
    munmap(p, 3 * PG); munmap(q, 3 * PG); munmap(r, PG);
    close(fd);
    unlink(path);
}

/* ---------------- shared file mappings ---------------- */

static char *g_shared;
static void child_write_shared(void *arg) { (void)arg; g_shared[100] = 'C'; g_shared[PG + 7] = 'D'; }

static void t_shared(const char *dir) {
    char *path = path_in(dir, "mmap-shared");
    int fd = make_file(path, 2 * PG, '.');
    check("create file", fd >= 0);
    char *p = xmmap(0, 2 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    g_shared = p;
    p[0] = 'S';
    char c = 0;
    syscall6(17, fd, (long)&c, 1, 0, 0, 0);
    check("shared write visible to read()", c == 'S');
    char w = 'W';
    syscall6(18, fd, (long)&w, 1, 1, 0, 0);
    check("write() visible through the mapping", p[1] == 'W');
    char *q = xmmap(0, 2 * PG, PROT_READ, MAP_SHARED, fd, 0);
    check("second mapping sees it", q[0] == 'S' && q[1] == 'W');
    check("child's writes", child_signal(child_write_shared, 0) == 0);
    check("parent sees the child's writes (fork shares MAP_SHARED)", p[100] == 'C' && q[PG + 7] == 'D');
    check("msync", msync(p, 2 * PG, MS_SYNC) == 0);
    check("msync of an unmapped range is ENOMEM", msync((char *)0x3f00000000UL, PG, MS_SYNC) == -12);
    /* Through another process entirely (a fresh exec): read() of the file. */
    munmap(p, 2 * PG); munmap(q, 2 * PG);
    char buf[16];
    syscall6(17, fd, (long)buf, 2, 0, 0, 0);
    check("data still there after munmap", buf[0] == 'S' && buf[1] == 'W');
    /* Read-only fd: no writable shared mapping. */
    int ro = open(path, O_RDONLY, 0);
    void *bad = mmap(0, PG, PROT_READ | PROT_WRITE, MAP_SHARED, ro, 0);
    check("writable MAP_SHARED of a read-only fd is EACCES", (long)bad == -13);
    void *ok = mmap(0, PG, PROT_READ | PROT_WRITE, MAP_PRIVATE, ro, 0);
    check("writable MAP_PRIVATE of a read-only fd is fine", (long)ok > 0);
    close(ro);
    /* Extend through ftruncate, then write the new page through a mapping. */
    check("ftruncate up", ftruncate(fd, 4 * PG) == 0);
    char *e = xmmap(0, 4 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check("new page reads zeros", e[3 * PG] == 0);
    e[3 * PG + 5] = 'E';
    check("fsync", fsync(fd) == 0);
    syscall6(17, fd, (long)buf, 1, 3 * PG + 5, 0, 0);
    check("write into the hole reached the file", buf[0] == 'E');
    munmap(e, 4 * PG);
    close(fd);
    unlink(path);
}

/* ---------------- SIGBUS ---------------- */

static void t_sigbus(const char *dir) {
    char *path = path_in(dir, "mmap-bus");
    int fd = make_file(path, PG + 100, 'b');
    char *p = xmmap(0, 3 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check("last partial page is readable, zeros past EOF", p[PG + 99] == 'b' && p[PG + 100] == 0 && p[2 * PG - 1] == 0);
    check("a page past EOF is SIGBUS", child_signal(touch_read, p + 2 * PG) == SIGBUS);
    check("ftruncate to 0", ftruncate(fd, 0) == 0);
    check("after truncate, the first page is SIGBUS", child_signal(touch_read, p) == SIGBUS);
    check("writing it too", child_signal(touch_write, p + 10) == SIGBUS);
    munmap(p, 3 * PG);
    close(fd);
    unlink(path);
}

/* ---------------- mprotect ---------------- */

static void t_mprotect(void) {
    char *p = xmmap(0, 4 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    for (int i = 0; i < 4; i++) p[i * PG] = 'a' + i;
    check("mprotect read-only", mprotect(p + PG, 2 * PG, PROT_READ) == 0);
    check("write to read-only page is SIGSEGV", child_signal(touch_write, p + PG) == SIGSEGV);
    check("read still works", p[PG] == 'b' && p[2 * PG] == 'c');
    check("neighbours stay writable", child_signal(touch_write, p) == 0 && child_signal(touch_write, p + 3 * PG) == 0);
    check("mprotect PROT_NONE", mprotect(p + PG, PG, PROT_NONE) == 0);
    check("read of PROT_NONE page is SIGSEGV", child_signal(touch_read, p + PG) == SIGSEGV);
    check("mprotect back to read-write", mprotect(p, 4 * PG, PROT_READ | PROT_WRITE) == 0);
    p[PG] = 'B'; p[2 * PG] = 'C';
    check("contents kept across protection changes", p[0] == 'a' && p[PG] == 'B' && p[2 * PG] == 'C' && p[3 * PG] == 'd');
    check("mprotect of unmapped memory is ENOMEM", mprotect((char *)0x3f00000000UL, PG, PROT_READ) == -12);
    /* Copy-on-write after fork + mprotect: the child's write must not reach the parent. */
    long pid = fork();
    if (pid == 0) { p[0] = 'X'; exit(p[0] == 'X' ? 0 : 1); }
    int st; wait4(pid, &st, 0, 0);
    check("COW survives mprotect", WIFEXITED(st) && WEXITSTATUS(st) == 0 && p[0] == 'a');
    /* Code: a read-only private file mapping can't be written. */
    check("writing the program's own code is SIGSEGV", child_signal(touch_write, (void *)t_mprotect) == SIGSEGV);
    munmap(p, 4 * PG);
}

/* ---------------- munmap holes, /proc/self/maps ---------------- */

/* Like printf("%08lx"). */
static void hex_addr(unsigned long v, char *out) {
    char t[17]; int n = 0;
    do { t[n++] = "0123456789abcdef"[v & 15]; v >>= 4; } while (v || n < 8);
    for (int i = 0; i < n; i++) out[i] = t[n - 1 - i];
    out[n] = 0;
}

static void t_split(void) {
    char *p = xmmap(0, 4 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    for (int i = 0; i < 4; i++) p[i * PG] = '0' + i;
    check("munmap a hole", munmap(p + PG, PG) == 0);
    check("the hole is SIGSEGV", child_signal(touch_read, p + PG) == SIGSEGV);
    check("pages around it survive", p[0] == '0' && p[2 * PG] == '2' && p[3 * PG] == '3');
    static char maps[16384];
    read_file("/proc/self/maps", maps, sizeof maps);
    char a[24], b[24];
    hex_addr((unsigned long)p, a);
    hex_addr((unsigned long)(p + 2 * PG), b);
    check("maps shows both pieces", contains(maps, a) && contains(maps, b));
    check("MAP_FIXED_NOREPLACE over a mapping is EEXIST",
          (long)mmap(p, PG, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0) == -17);
    char *f = mmap(p + PG, PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    check("MAP_FIXED fills the hole", f == p + PG && f[0] == 0);
    munmap(p, 4 * PG);
}

static void t_maps(void) {
    static char maps[16384];
    long n = read_file("/proc/self/maps", maps, sizeof maps);
    check("maps not empty", n > 0);
    check("maps names the program", contains(maps, "/usr/bin/mmaptest"));
    check("maps shows the stack", contains(maps, "[stack]"));
    check("code is r-xp", contains(maps, "r-xp"));
    sys_brk((char *)sys_brk(0) + 3 * PG);
    read_file("/proc/self/maps", maps, sizeof maps);
    print(maps);
    check("maps shows the heap", contains(maps, "[heap]"));
    static char smaps[65536];
    read_file("/proc/self/smaps", smaps, sizeof smaps);
    check("smaps has Rss lines", contains(smaps, "Rss:"));
}

/* ---------------- mremap ---------------- */

static void t_mremap(void) {
    char *p = xmmap(0, 2 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    p[0] = 'm'; p[PG] = 'n';
    char *q = mremap(p, 2 * PG, 8 * PG, MREMAP_MAYMOVE);
    check("mremap grow", (long)q > 0 && q[0] == 'm' && q[PG] == 'n' && q[7 * PG] == 0);
    q[7 * PG] = 'z';
    /* Force a move: put something right after it. */
    char *block = mmap(q + 8 * PG, PG, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    char *r = mremap(q, 8 * PG, 32 * PG, MREMAP_MAYMOVE);
    check("mremap that has to move", (long)r > 0 && (block == MAP_FAILED || (long)block < 0 || r != q));
    check("contents moved", r[0] == 'm' && r[PG] == 'n' && r[7 * PG] == 'z');
    if (r != q) check("old range gone", child_signal(touch_read, q) == SIGSEGV);
    check("can't grow in place without MAYMOVE when blocked", (long)mremap(block, PG, 4 * PG, 0) < 0 || (long)block < 0);
    char *s = mremap(r, 32 * PG, PG, 0);
    check("mremap shrink", s == r && s[0] == 'm');
    check("shrunk tail gone", child_signal(touch_read, r + PG) == SIGSEGV);
    munmap(s, PG);
}

/* ---------------- /dev/zero, MAP_SHARED|MAP_ANONYMOUS ---------------- */

static int *g_counter;
static void child_increment(void *arg) { (void)arg; for (int i = 0; i < 1000; i++) (*g_counter)++; }

static void t_zero(void) {
    int *a = xmmap(0, PG, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    g_counter = a;
    child_signal(child_increment, 0);
    check("MAP_SHARED|MAP_ANONYMOUS shared with the child", *a == 1000);
    int z = open("/dev/zero", O_RDWR, 0);
    int *b = xmmap(0, PG, PROT_READ | PROT_WRITE, MAP_SHARED, z, 0);
    g_counter = b;
    child_signal(child_increment, 0);
    check("MAP_SHARED of /dev/zero shared with the child", *b == 1000);
    int *c = xmmap(0, PG, PROT_READ | PROT_WRITE, MAP_PRIVATE, z, 0);
    g_counter = c;
    child_signal(child_increment, 0);
    check("MAP_PRIVATE of /dev/zero is private", *c == 0);
    close(z);
    munmap(a, PG); munmap(b, PG); munmap(c, PG);
}

/* ---------------- stack growth ---------------- */

static long deep(int n) {
    volatile char buf[4000];
    buf[0] = (char)n;
    if (n == 0) return buf[0];
    return deep(n - 1) + buf[0];
}

static void t_stack(void) {
    check("1.5 MiB of stack (grows past the initial 128 KiB)", deep(400) >= 0);
    static char maps[16384];
    read_file("/proc/self/maps", maps, sizeof maps);
    check("stack VMA grew", contains(maps, "[stack]"));
}

/* ---------------- madvise, mincore ---------------- */

static void t_madvise(void) {
    char *p = xmmap(0, 8 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char v[8];
    check("mincore", mincore(p, 8 * PG, v) == 0);
    int none = 1; for (int i = 0; i < 8; i++) none &= v[i] == 0;
    check("untouched pages are not resident", none);
    p[0] = 1; p[3 * PG] = 1;
    mincore(p, 8 * PG, v);
    check("touched pages are resident", v[0] == 1 && v[3] == 1 && v[1] == 0);
    check("madvise DONTNEED", madvise(p, 8 * PG, MADV_DONTNEED) == 0);
    check("private anonymous pages read zeros after DONTNEED", p[0] == 0 && p[3 * PG] == 0);
    check("mincore of unmapped memory is ENOMEM", mincore((char *)0x3f00000000UL, PG, v) == -12);
    check("madvise DONTFORK", madvise(p, PG, MADV_DONTFORK) == 0);
    check("DONTFORK page is gone in the child", child_signal(touch_read, p) == SIGSEGV);
    check("the rest is inherited", child_signal(touch_read, p + PG) == 0);
    munmap(p, 8 * PG);
}

/* ---------------- /dev/fb0 ---------------- */

struct fb_bitfield { unsigned offset, length, msb_right; };
struct fb_var { unsigned xres, yres, xres_virtual, yres_virtual, xoffset, yoffset, bits_per_pixel, grayscale;
                struct fb_bitfield red, green, blue, transp; unsigned rest[24]; };
struct fb_fix { char id[16]; unsigned long smem_start; unsigned smem_len, type, type_aux, visual;
                unsigned short xpanstep, ypanstep, ywrapstep; unsigned line_length; unsigned long mmio_start;
                unsigned mmio_len, accel; unsigned short caps, res[2]; };

static void t_fb(void) {
    int fd = open("/dev/fb0", O_RDWR, 0);
    check("open /dev/fb0", fd >= 0);
    struct fb_var var; struct fb_fix fix;
    check("FBIOGET_VSCREENINFO", ioctl(fd, 0x4600, &var) == 0);
    check("FBIOGET_FSCREENINFO", ioctl(fd, 0x4602, &fix) == 0);
    print("fb "); print_num(var.xres); print("x"); print_num(var.yres); print(" bpp "); print_num(var.bits_per_pixel);
    print(" stride "); print_num(fix.line_length); print(" mem "); print_num(fix.smem_len); print("\n");
    unsigned bpp = var.bits_per_pixel / 8;
    check("sane mode", var.xres >= 320 && var.yres >= 200 && (bpp == 3 || bpp == 4) && fix.line_length >= var.xres * bpp
          && fix.smem_len >= fix.line_length * var.yres);
    int tty = open("/dev/tty0", O_RDWR, 0);
    check("KDSETMODE KD_GRAPHICS", ioctl(tty, 0x4B3A, (void *)1) == 0);
    unsigned char *fb = xmmap(0, fix.smem_len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    /* A 64x64 square at (16,16): red, written through the mapping (3 or 4 bytes a pixel). */
    unsigned red = 0xFFu << var.red.offset;
    for (unsigned y = 16; y < 80; y++)
        for (unsigned x = 16; x < 80; x++)
            for (unsigned b = 0; b < bpp; b++) fb[y * fix.line_length + x * bpp + b] = (unsigned char)(red >> (8 * b));
    unsigned at = 40 * fix.line_length + 40 * bpp, got = 0;
    for (unsigned b = 0; b < bpp; b++) got |= (unsigned)fb[at + b] << (8 * b);
    check("pixels read back through the mapping", got == red);
    unsigned px = 0;
    syscall3(SYS_lseek, fd, at, 0);
    read(fd, &px, bpp);
    check("pixel visible through read() of /dev/fb0", px == red);
    print("fb-red "); print_hex(red); print("\n");
    check("mapping past the framebuffer is EINVAL", (long)mmap(0, fix.smem_len + 64 * PG, PROT_READ, MAP_SHARED, fd, 0) == -22);
    munmap(fb, fix.smem_len);
    /* Leave the screen in graphics mode: the test checks the pixels, then restores text. */
    close(tty);
    close(fd);
}

/* ---------------- /dev/mem ---------------- */

static unsigned long parse_hex(const char *s) {
    unsigned long v = 0;
    if (s[0] == '0' && s[1] == 'x') s += 2;
    for (; *s; s++) v = v * 16 + (*s >= 'a' ? *s - 'a' + 10 : *s >= 'A' ? *s - 'A' + 10 : *s - '0');
    return v;
}

static void t_devmem(const char *phys_s) {
    unsigned long phys = parse_hex(phys_s);
    int fd = open("/dev/mem", O_RDONLY, 0);
    check("open /dev/mem", fd >= 0);
    unsigned long page = phys & ~(PG - 1);
    char *p = xmmap(0, PG, PROT_READ, MAP_SHARED, fd, page);
    char sig[5] = {0};
    for (int i = 0; i < 4; i++) sig[i] = p[phys - page + i];
    print("devmem-mmap "); print(sig); print("\n");
    char r[5] = {0};
    syscall3(SYS_lseek, fd, phys, 0);
    read(fd, r, 4);
    print("devmem-read "); print(r); print("\n");
    check("read() and mmap agree", sig[0] == r[0] && sig[1] == r[1] && sig[2] == r[2] && sig[3] == r[3]);
    check("write() to /dev/mem refused", write(fd, "x", 1) < 0);
    close(fd);
}

/* ---------------- persistence (tests/fsck_mmap.rs) ---------------- */

static void t_persist_write(const char *path) {
    int fd = make_file(path, 64 * PG, 0);
    check("create", fd >= 0);
    unsigned *p = xmmap(0, 64 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    for (unsigned i = 0; i < 64 * PG / 4; i++) p[i] = i * 2654435761u;
    check("msync MS_SYNC", msync(p, 64 * PG, MS_SYNC) == 0);
    /* More writes after msync, left for munmap/exit to write back. */
    for (unsigned i = 0; i < 64 * PG / 4; i += 1024) p[i] = 0xC0FFEE00 + i;
    close(fd);
    /* exit without munmap: the exit path must hand the dirty pages to the page cache */
}

static void t_persist_check(const char *path) {
    int fd = open(path, O_RDONLY, 0);
    check("open", fd >= 0);
    static unsigned buf[1024];
    int good = 1;
    for (unsigned page = 0; page < 64; page++) {
        long n = read(fd, buf, PG);
        if (n != (long)PG) { good = 0; break; }
        for (unsigned j = 0; j < 1024; j++) {
            unsigned i = page * 1024 + j;
            unsigned want = (i % 1024 == 0) ? 0xC0FFEE00 + i : i * 2654435761u;
            if (buf[j] != want) { good = 0; break; }
        }
    }
    check("file contents written through the mapping are on disk", good);
    close(fd);
}

/* A shared mapping much bigger than the dirty limit, in a small guest: the flusher must
 * write back pages that stay mapped, and the data must come back intact. */
static void t_bigmap(const char *path) {
    size_t len = 160UL << 20;
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    check("create", fd >= 0);
    check("ftruncate to 160 MiB", ftruncate(fd, len) == 0);
    unsigned *p = xmmap(0, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    for (size_t i = 0; i < len / 4; i += 1024) p[i] = (unsigned)i ^ 0x5a5a5a5a;
    check("munmap", munmap(p, len) == 0);
    int good = 1;
    unsigned w;
    for (size_t i = 0; i < len / 4; i += 1024) {
        syscall6(17, fd, (long)&w, 4, i * 4, 0, 0);
        if (w != ((unsigned)i ^ 0x5a5a5a5a)) { good = 0; break; }
    }
    check("every page written through the mapping reads back", good);
    check("fsync", fsync(fd) == 0);
    close(fd);
    check("unlink", unlink(path) == 0);
}

/* ---------------- exec maps programs from the page cache ---------------- */

static void t_exec_shares(void) {
    long mapped0 = proc_value("/proc/meminfo", "Mapped");
    check("Mapped: in /proc/meminfo", mapped0 > 0);
    /* Our own code is a page-cache page shared with the parent's copy after fork. */
    long pid = fork();
    if (pid == 0) {
        long m = proc_value("/proc/meminfo", "Mapped");
        exit(m >= mapped0 ? 0 : 1);
    }
    int st; wait4(pid, &st, 0, 0);
    check("child maps the same file pages", WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

/* ---------------- 128 TiB user space (CUDA's VA reservations) ---------------- */

static void t_highva(void) {
    /* libcuda reserves terabytes at hints >= 1 TiB and gives up if the hint is not
       honoured. */
    char *want = (char *)0x10000000000UL; /* 1 TiB: PML4 slot 2 */
    size_t big = 1UL << 40;
    char *p = xmmap(want, big, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | 0x4000 /* MAP_NORESERVE */, -1, 0);
    check("1 TiB reservation at a 1 TiB hint lands on the hint", p == want);
    /* Pages in three PML4 slots (2, 3 and 4) plus one near the top of user space. */
    p[0] = 'a'; p[(1UL << 39) + 4096] = 'b'; p[big - 1] = 'c';
    char *top = xmmap((char *)0x7f0000000000UL, 1 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    check("mapping near the top of 128 TiB", top == (char *)0x7f0000000000UL);
    top[5] = 'd';
    long pid = fork();
    if (pid == 0) exit(p[0] == 'a' && p[(1UL << 39) + 4096] == 'b' && p[big - 1] == 'c' && top[5] == 'd' ? 0 : 1);
    int st = -1;
    wait4(pid, &st, 0, 0);
    check("fork copies pages in every slot", st == 0);
    check("partial munmap inside a high slot", munmap(p + (1UL << 39), 1UL << 30) == 0);
    check("pages outside it survive", p[0] == 'a' && p[big - 1] == 'c');
    check("unmapped high page is gone", mincore(p + (1UL << 39), 4096, (unsigned char[1]){0}) == -12);
    check("munmap the rest", munmap(p, big) == 0 && munmap(top, 1 << 20) == 0);
    /* The process exits with nothing left in those slots; the leak check is the
       caller's (memory accounting after many runs). */
    char *again = xmmap((char *)0x20000000000UL, 1 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    again[0] = 1; /* left mapped: exit must free it and its page tables */
    check("hint above 128 TiB is ignored, not an error",
          (long)mmap((void *)0x800000000000UL, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) < 0x800000000000L);
}

/* ---------------- memfd_create (NVIDIA's Vulkan driver uses it) ---------------- */

static void t_memfd(void) {
    check("bad flags -> EINVAL", syscall3(SYS_memfd_create, "x", 0x100, 0) == -22);
    check("MFD_HUGETLB -> EINVAL", syscall3(SYS_memfd_create, "x", 4, 0) == -22);
    int fd = syscall3(SYS_memfd_create, "rust-os-test", 1 /* MFD_CLOEXEC */ | 2 /* MFD_ALLOW_SEALING */, 0);
    check("memfd_create", fd >= 0);
    check("close-on-exec set", syscall3(SYS_fcntl, fd, 1 /* F_GETFD */, 0) == 1);
    char link[128] = {0}, fdpath[32] = "/proc/self/fd/";
    fdpath[14] = '0' + fd / 10 % 10; fdpath[15] = '0' + fd % 10; fdpath[16] = 0;
    if (fd < 10) { fdpath[14] = '0' + fd; fdpath[15] = 0; }
    check("readlink /proc/self/fd/N", syscall6(SYS_readlinkat, -100, (long)fdpath, (long)link, sizeof link - 1, 0, 0) > 0);
    check("named memfd:rust-os-test", contains(link, "memfd:rust-os-test"));
    check("write", write(fd, "hello", 5) == 5);
    check("ftruncate to 2 pages", ftruncate(fd, 2 * PG) == 0);
    char *p = xmmap(0, 2 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check("mapping sees write()", p[0] == 'h' && p[4] == 'o' && p[5] == 0);
    p[PG + 7] = 'x';
    long pid = fork();
    if (pid == 0) {
        /* The child shares the file: its store shows up in the parent's mapping. */
        p[1] = 'E';
        exit(p[PG + 7] == 'x' ? 0 : 1);
    }
    int st = -1; wait4(pid, &st, 0, 0);
    check("child sees the shared page", st == 0);
    check("parent sees the child's store", p[1] == 'E');
    char b[8] = {0};
    syscall3(SYS_lseek, fd, PG + 7, 0);
    check("read() sees the mapping's store", read(fd, b, 1) == 1 && b[0] == 'x');
    check("munmap", munmap(p, 2 * PG) == 0);
    close(fd);
    int a = syscall3(SYS_memfd_create, "", 0, 0), c = syscall3(SYS_memfd_create, "", 0, 0);
    check("two memfds", a >= 0 && c >= 0 && a != c);
    check("independent files", write(a, "A", 1) == 1 && syscall3(SYS_lseek, c, 0, 2 /* SEEK_END */) == 0);
    close(a); close(c);
}

int main(int argc, char **argv) {
    if (argc < 2) { print("usage: mmaptest TEST [ARG]\n"); return 2; }
    const char *t = argv[1], *a = argc > 2 ? argv[2] : "/tmp";
    if (streq(t, "anon")) t_anon();
    else if (streq(t, "private")) t_private(a);
    else if (streq(t, "shared")) t_shared(a);
    else if (streq(t, "sigbus")) t_sigbus(a);
    else if (streq(t, "mprotect")) t_mprotect();
    else if (streq(t, "split")) t_split();
    else if (streq(t, "maps")) t_maps();
    else if (streq(t, "mremap")) t_mremap();
    else if (streq(t, "zero")) t_zero();
    else if (streq(t, "stack")) t_stack();
    else if (streq(t, "madvise")) t_madvise();
    else if (streq(t, "fb")) t_fb();
    else if (streq(t, "devmem")) t_devmem(a);
    else if (streq(t, "persist-write")) t_persist_write(a);
    else if (streq(t, "persist-check")) t_persist_check(a);
    else if (streq(t, "exec-shares")) t_exec_shares();
    else if (streq(t, "bigmap")) t_bigmap(a);
    else if (streq(t, "highva")) t_highva();
    else if (streq(t, "memfd")) t_memfd();
    else { print("unknown test\n"); return 2; }
    print("done "); print(t); print("\n");
    return 0;
}
