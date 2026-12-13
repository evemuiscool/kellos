/* Drives /dev/nvidia-uvm (NVIDIA's nvidia-uvm, KELLOS_NVIDIA_UVM=1) from user space the
 * way CUDA starts with it: UVM_INITIALIZE, then managed memory: a mapping of the UVM
 * file at offset == its address, whose pages UVM's fault handler supplies (on the CPU:
 * no GPU is needed). Covers faults, a split by munmap, the checks UVM's mmap makes, and
 * teardown. Built against NVIDIA's ioctl headers; without them it only says so.
 * Exit 0 = all good. */
#include "sys.h"

#if __has_include("uvm_linux_ioctl.h")
#include "uvm_linux_ioctl.h"
#include "nvstatus.h"

#define MAP_SHARED 1
#define MAP_FIXED 0x10
#define PROT_NONE 0
#define SYS_mprotect 10
#define EINVAL 22

static long ioctl(int fd, unsigned long req, void *arg) { return syscall3(SYS_ioctl, fd, req, arg); }
static long mprotect(void *a, size_t n, int prot) { return syscall3(SYS_mprotect, a, n, prot); }

static int failures;
static void fail(const char *what, long v) {
    print("uvmtest: FAIL ");
    print(what);
    print(" (");
    print_num(v);
    print(")\n");
    failures++;
}
#define CHECK(c, v) do { if (!(c)) fail(#c, (long)(v)); } while (0)

#define PAGE 4096UL
#define BIG (2UL << 20)

/* 2 MiB of address space aligned to 2 MiB (UVM's block size), reserved PROT_NONE. */
static unsigned long reserve(void) {
    unsigned long r = (unsigned long)mmap(0, 2 * BIG, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (r > -4096UL) return 0;
    return (r + BIG - 1) & ~(BIG - 1);
}

static long map_managed(int fd, unsigned long addr, unsigned long len, int prot, long off) {
    return (long)mmap((void *)addr, len, prot, MAP_SHARED | MAP_FIXED, fd, off);
}

int main(void) {
    int fd = open("/dev/nvidia-uvm", O_RDWR, 0);
    if (fd < 0) { fail("open /dev/nvidia-uvm", fd); return 1; }

    /* Nothing but UVM_INITIALIZE works first. */
    UVM_PAGEABLE_MEM_ACCESS_PARAMS pm = { 0 };
    long r = ioctl(fd, UVM_PAGEABLE_MEM_ACCESS, &pm);
    CHECK(r < 0 || pm.rmStatus != NV_OK, r);

    UVM_INITIALIZE_PARAMS ip = { .flags = 0 };
    r = ioctl(fd, UVM_INITIALIZE, &ip);
    CHECK(r == 0 && ip.rmStatus == NV_OK, ip.rmStatus);

    /* No ATS, no HMM: CPU memory is not GPU-accessible as is. */
    pm.rmStatus = ~0u;
    r = ioctl(fd, UVM_PAGEABLE_MEM_ACCESS, &pm);
    CHECK(r == 0 && pm.rmStatus == NV_OK && !pm.pageableMemAccess, pm.rmStatus);

    unsigned long a = reserve();
    CHECK(a != 0, a);

    /* UVM's mmap checks: offset == address, shared and read-write. */
    CHECK(map_managed(fd, a, BIG, PROT_READ | PROT_WRITE, (long)a + (long)PAGE) == -EINVAL, 0);
    CHECK(map_managed(fd, a, BIG, PROT_READ, (long)a) == -EINVAL, 0);

    /* Managed memory: zero-filled, faulted in a page at a time by UVM. */
    CHECK(map_managed(fd, a, BIG, PROT_READ | PROT_WRITE, (long)a) == (long)a, a);
    volatile unsigned long *p = (volatile unsigned long *)a;
    unsigned long n = BIG / PAGE, bad = 0;
    for (unsigned long i = 0; i < n; i++) if (p[i * PAGE / 8] != 0) bad++;
    CHECK(bad == 0, bad);
    for (unsigned long i = 0; i < n; i++) p[i * PAGE / 8 + 1] = 0x5eed0000 + i;
    for (unsigned long i = 0; i < n; i++) if (p[i * PAGE / 8 + 1] != 0x5eed0000 + i) bad++;
    CHECK(bad == 0, bad);

    /* Read-only, then writable again: UVM revokes and re-grants write access. */
    CHECK(mprotect((void *)a, BIG, PROT_READ) == 0, 0);
    for (unsigned long i = 0; i < n; i++) if (p[i * PAGE / 8 + 1] != 0x5eed0000 + i) bad++;
    CHECK(mprotect((void *)a, BIG, PROT_READ | PROT_WRITE) == 0, 0);
    for (unsigned long i = 0; i < n; i++) p[i * PAGE / 8 + 1] += 1;
    for (unsigned long i = 0; i < n; i++) if (p[i * PAGE / 8 + 1] != 0x5eed0001 + i) bad++;
    CHECK(bad == 0, bad);

    /* A hole in the middle: the VMA splits in three, the outer pieces keep their pages. */
    CHECK(munmap((void *)(a + 64 * PAGE), 16 * PAGE) == 0, 0);
    for (unsigned long i = 0; i < n; i++) {
        if (i >= 64 && i < 80) continue;
        if (p[i * PAGE / 8 + 1] != 0x5eed0001 + i) bad++;
    }
    CHECK(bad == 0, bad);
    CHECK(munmap((void *)a, BIG) == 0, 0);

    /* The range is free again: mapping it anew gives zeroed memory. */
    CHECK(map_managed(fd, a, BIG, PROT_READ | PROT_WRITE, (long)a) == (long)a, a);
    CHECK(p[1] == 0 && p[PAGE / 8 * 100 + 1] == 0, p[1]);
    p[7] = 7;
    CHECK(p[7] == 7, p[7]);

    /* Closing with the mapping still there: the VMA keeps the file until munmap. */
    CHECK(close(fd) == 0, 0);
    CHECK(p[7] == 7, p[7]);
    CHECK(munmap((void *)a, BIG) == 0, 0);

    if (failures) return 1;
    print("uvmtest: ok\n");
    return 0;
}

#else
int main(void) {
    print("uvmtest: built without NVIDIA's headers (run tools/build-nvidia.sh)\n");
    return 1;
}
#endif
