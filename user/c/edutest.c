/* Drives /dev/edu, the C driver in csrc/drivers/edu.c, from user space: ioctl
 * (factorial and DMA, both completed by interrupts), read, mmap of the device's
 * registers and of its DMA buffer, poll, and the error paths. Exit 0 = all good. */
#include "sys.h"
#include "../../csrc/include/uapi/edu.h"

#define SYS_poll 7
#define POLLIN 1
#define MAP_SHARED 1
struct pollfd { int fd; short events, revents; };
static int poll(struct pollfd *p, long n, int ms) { return syscall3(SYS_poll, p, n, ms); }
static long ioctl(int fd, unsigned long req, void *arg) { return syscall3(SYS_ioctl, fd, req, arg); }

static int failures;
static void fail(const char *what, long v) {
    print("edutest: FAIL ");
    print(what);
    print(" (");
    print_num(v);
    print(")\n");
    failures++;
}
#define CHECK(c, v) do { if (!(c)) fail(#c, (long)(v)); } while (0)

static int contains(const char *s, const char *w) {
    for (; *s; s++) {
        const char *a = s, *b = w;
        while (*a && *b && *a == *b) a++, b++;
        if (!*b) return 1;
    }
    return 0;
}

static void vmstats(int fd, struct edu_vmstats *s) { CHECK(ioctl(fd, EDU_IOC_VMSTATS, s) == 0, 0); }

/* A mapping whose pages come from the driver's fault hook: lazily, again after the
 * driver revokes them, in pieces after munmap splits it, shared with a fork. */
static void fault_hook_mappings(int fd) {
    struct edu_vmstats s0, s;
    vmstats(fd, &s0);
    volatile unsigned int *m = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, EDU_MMAP_FAULT);
    CHECK((long)m > 0, (long)m);
    if ((long)m <= 0) return;
    vmstats(fd, &s);
    CHECK(s.maps == s0.maps + 1 && s.faults == s0.faults, s.faults); /* nothing mapped yet */

    m[0] = 0xcafe0001;                      /* page 0: the driver's uncached RAM page */
    CHECK(m[1024] == 0x010000ed, m[1024]);  /* page 1: BAR0 (the ID register) */
    vmstats(fd, &s);
    CHECK(s.faults == s0.faults + 2, s.faults);
    CHECK(m[0] == 0xcafe0001, m[0]);        /* no third fault */
    vmstats(fd, &s);
    CHECK(s.faults == s0.faults + 2, s.faults);

    /* follow_pfn: the BAR page through this mapping (and through remap_pfn_range). */
    struct edu_follow fo = { .addr = (unsigned long)&m[1024] };
    CHECK(ioctl(fd, EDU_IOC_FOLLOW, &fo) == 0 && fo.ret == 0 && fo.pfn == fo.bar0_pfn, fo.ret);
    volatile unsigned int *mmio = mmap(0, 4096, PROT_READ, MAP_SHARED, fd, EDU_MMAP_MMIO);
    struct edu_follow fo2 = { .addr = (unsigned long)mmio };
    CHECK(ioctl(fd, EDU_IOC_FOLLOW, &fo2) == 0 && fo2.ret == 0 && fo2.pfn == fo.bar0_pfn, fo2.ret);
    munmap((void *)mmio, 4096);

    /* Revoked: both pages fault in again, and the RAM page kept its contents. */
    CHECK(ioctl(fd, EDU_IOC_REVOKE, 0) == 0, 0);
    CHECK(m[0] == 0xcafe0001, m[0]);
    CHECK(m[1024] == 0x010000ed, m[1024]);
    vmstats(fd, &s);
    CHECK(s.faults == s0.faults + 4, s.faults);

    /* A fork shares the pages (copy: open), and its exit drops its copy (close). */
    long pid = fork();
    if (pid == 0) {
        m[1] = 0xcafe0002;
        exit(m[1024] == 0x010000ed ? 0 : 1);
    }
    int st = -1;
    CHECK(wait4(pid, &st, 0, 0) == pid && st == 0, st);
    CHECK(m[1] == 0xcafe0002, m[1]);
    vmstats(fd, &s);
    CHECK(s.opens == s0.opens + 1 && s.closes == s0.closes + 1, s.closes);

    /* munmap of one page splits the VMA (open for the new piece, close for the gone
     * one); the other page still works; unmapping it closes the last piece. */
    CHECK(munmap((void *)&m[1024], 4096) == 0, 0);
    CHECK(m[0] == 0xcafe0001, m[0]);
    CHECK(munmap((void *)m, 4096) == 0, 0);
    vmstats(fd, &s);
    CHECK(s.opens == s0.opens + 2, s.opens);
    CHECK(s.closes == s0.closes + 3, s.closes);
    CHECK(s.maps + s.opens == s.closes, s.closes); /* every VMA gone */

    /* Too big for the hook's two pages. */
    CHECK((long)mmap(0, 3 * 4096, PROT_READ, MAP_SHARED, fd, EDU_MMAP_FAULT) == -22, 0);
}

/* Pinned user pages: the driver writes them through the kernel's view of the frames,
 * and a pinned frame outlives the process's mapping of it. */
static void pinning(int fd) {
    unsigned char *b = mmap(0, 3 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK((long)b > 0, (long)b);
    if ((long)b <= 0) return;
    b[4096] = 1; /* page 0 and 2 untouched: pinning faults them in */
    struct edu_pin p = { (unsigned long)b, 3, 0 };
    CHECK(ioctl(fd, EDU_IOC_PIN, &p) == 0, 0);
    for (int i = 0; i < 3; i++) CHECK(*(unsigned int *)(b + i * 4096) == (0xED000000u | i), *(unsigned int *)(b + i * 4096));
    munmap(b, 3 * 4096);

    /* Held across munmap, with memory churned meanwhile. */
    unsigned char *h = mmap(0, 2 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    struct edu_pin ph = { (unsigned long)h, 2, 1 };
    CHECK(ioctl(fd, EDU_IOC_PIN, &ph) == 0, 0);
    munmap(h, 2 * 4096);
    unsigned char *churn = mmap(0, 1 << 22, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    for (long i = 0; i < (1 << 22); i += 4096) churn[i] = 0x55;
    munmap(churn, 1 << 22);
    CHECK(ioctl(fd, EDU_IOC_UNPIN, 0) == 0, 0); /* both words intact */

    /* Device memory can't be pinned; unaligned or unmapped buffers fail. */
    void *mmio = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, EDU_MMAP_MMIO);
    struct edu_pin pm = { (unsigned long)mmio, 1, 0 };
    CHECK(ioctl(fd, EDU_IOC_PIN, &pm) == -14, 0);  /* EFAULT */
    munmap(mmio, 4096);
    struct edu_pin pu = { 0x7000, 1, 0 };
    CHECK(ioctl(fd, EDU_IOC_PIN, &pu) == -14, 0);
    struct edu_pin pa = { (unsigned long)b + 1, 1, 0 };
    CHECK(ioctl(fd, EDU_IOC_PIN, &pa) == -22, 0);  /* EINVAL */
    /* follow_pfn refuses ordinary memory. */
    static unsigned int plain;
    struct edu_follow fo = { .addr = (unsigned long)&plain };
    CHECK(ioctl(fd, EDU_IOC_FOLLOW, &fo) == 0 && fo.ret == -22, fo.ret);
}

int main(void) {
    int fd = open("/dev/edu", O_RDWR, 0);
    if (fd < 0) { fail("open /dev/edu", fd); return 1; }

    unsigned int n = 5;
    long r = ioctl(fd, EDU_IOC_FACTORIAL, &n);
    CHECK(r == 0 && n == 120, n);
    n = 12;
    r = ioctl(fd, EDU_IOC_FACTORIAL, &n);
    CHECK(r == 0 && n == 479001600, n);

    /* DMA round trip at two offsets of the device buffer. */
    static unsigned char out[256], in[256], out2[100];
    for (int i = 0; i < 256; i++) out[i] = (unsigned char)(i * 7 + 3);
    for (int i = 0; i < 100; i++) out2[i] = (unsigned char)(255 - i);
    struct edu_dma d = { (unsigned long)out, sizeof out, 0 };
    r = ioctl(fd, EDU_IOC_DMA_TO_DEVICE, &d);
    CHECK(r == 0, r);
    struct edu_dma d2 = { (unsigned long)out2, sizeof out2, 1024 };
    r = ioctl(fd, EDU_IOC_DMA_TO_DEVICE, &d2);
    CHECK(r == 0, r);
    struct edu_dma back = { (unsigned long)in, sizeof in, 0 };
    r = ioctl(fd, EDU_IOC_DMA_FROM_DEVICE, &back);
    CHECK(r == 0, r);
    int bad = 0;
    for (int i = 0; i < 256; i++) bad += in[i] != out[i];
    CHECK(bad == 0, bad);

    /* The DMA bounce buffer, mapped: holds what the last DMA from the device brought. */
    unsigned char *buf = mmap(0, 4096, PROT_READ, MAP_SHARED, fd, EDU_MMAP_DMABUF);
    CHECK((long)buf > 0, (long)buf);
    if ((long)buf > 0) {
        bad = 0;
        for (int i = 0; i < 256; i++) bad += buf[i] != out[i];
        CHECK(bad == 0, bad);
        back = (struct edu_dma){ (unsigned long)in, 100, 1024 };
        r = ioctl(fd, EDU_IOC_DMA_FROM_DEVICE, &back);
        CHECK(r == 0, r);
        bad = 0;
        for (int i = 0; i < 100; i++) bad += buf[i] != out2[i] || in[i] != out2[i];
        CHECK(bad == 0, bad);
        munmap(buf, 4096);
    }

    /* The registers, mapped uncached into user space. */
    volatile unsigned int *mmio = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, EDU_MMAP_MMIO);
    CHECK((long)mmio > 0, (long)mmio);
    if ((long)mmio > 0) {
        CHECK(mmio[0] == 0x010000ed, mmio[0]);
        mmio[1] = 0x12345678;
        CHECK(mmio[1] == ~0x12345678u, mmio[1]);
        munmap((void *)mmio, 4096);
    }

    /* poll: nothing until an interrupt is raised. */
    struct pollfd p = { fd, POLLIN, 0 };
    r = poll(&p, 1, 0);
    CHECK(r == 0, r);
    r = ioctl(fd, EDU_IOC_RAISE, 0);
    CHECK(r == 0, r);
    p.revents = 0;
    r = poll(&p, 1, 2000);
    CHECK(r == 1 && (p.revents & POLLIN), r);

    char line[200];
    r = read(fd, line, sizeof line - 1);
    CHECK(r > 0, r);
    if (r > 0) {
        line[r] = 0;
        print(line);
        CHECK(contains(line, "id 0x010000ed"), r);
    }
    CHECK(read(fd, line, sizeof line) == 0, 0); /* EOF at the end of the line */
    p.revents = 0;
    CHECK(poll(&p, 1, 0) == 0, p.revents);      /* reading marked it seen */

    struct edu_stats st;
    r = ioctl(fd, EDU_IOC_STATS, &st);
    CHECK(r == 0, r);
    CHECK(st.id == 0x010000ed, st.id);
    CHECK(st.fact_irqs >= 2 && st.dma_irqs >= 4 && st.raised >= 1, st.irqs);
    CHECK(st.irqs >= st.fact_irqs + st.dma_irqs, st.irqs);
    CHECK(st.msi == 1, st.msi);

    fault_hook_mappings(fd);
    pinning(fd);

    /* Errors. */
    CHECK(ioctl(fd, 0x1234, 0) == -25, 0);                       /* ENOTTY */
    struct edu_dma huge = { (unsigned long)in, 5000, 0 };
    CHECK(ioctl(fd, EDU_IOC_DMA_TO_DEVICE, &huge) == -22, 0);    /* EINVAL */
    struct edu_dma wild = { 0x10, 16, 0 };
    CHECK(ioctl(fd, EDU_IOC_DMA_TO_DEVICE, &wild) == -14, 0);    /* EFAULT */
    CHECK(ioctl(fd, EDU_IOC_FACTORIAL, (void *)0x20) == -14, 0);
    CHECK((long)mmap(0, 4096, PROT_READ, MAP_SHARED, fd, 0x5000) == -22, 0);
    CHECK(close(fd) == 0, 0);

    if (failures) return 1;
    print("edutest: ok\n");
    return 0;
}
