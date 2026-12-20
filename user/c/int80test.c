/* A 64-bit program using the 32-bit system call entry (int 0x80), and 32-bit corners a
 * 64-bit program can reach: what src/compat has to survive, whoever calls. */
#include "sys.h"

static long int80(long n, long a, long b, long c, long d, long e) {
    long r;
    __asm__ volatile("int $0x80" : "=a"(r) : "a"(n), "b"(a), "c"(b), "d"(c), "S"(d), "D"(e) : "r8", "r9", "r10", "r11", "memory");
    return r;
}
static int bad;
static void say(const char *s) { size_t n = 0; while (s[n]) n++; write(1, s, n); }
static void check(int ok, const char *what) { if (!ok) { bad++; say("int80test FAIL "); say(what); say("\n"); } }
static int in_child(void (*f)(void)) {
    long pid = fork();
    int st = 0;
    if (pid == 0) { f(); exit(0); }
    wait4(pid, &st, 0, 0);
    return st;
}

static void filter_x86_64_only(void) {
    /* A filter that allows x86_64's getppid (110) by number must not let i386 calls by. */
    struct { unsigned short op; unsigned char t, f; unsigned k; } prog[] = {
        {0x20, 0, 0, 4}, {0x15, 1, 0, 0xc000003e}, {0x06, 0, 0, 0x00050000 | 55}, {0x06, 0, 0, 0x7fff0000}};
    struct { unsigned short n; void *p; } fp = {4, prog};
    syscall6(157, 38, 1, 0, 0, 0, 0);
    if (syscall6(157, 22, 2, (long)&fp, 0, 0, 0) != 0) exit(1);
    if (syscall3(110, 0, 0, 0) <= 0) exit(2);
    if (int80(20, 0, 0, 0, 0, 0) != -55) exit(3);
}

/* Set NT (and leave by sysret, then by iretq): iretq in the kernel with it set would fault. */
static void nested_task(void) {
    __asm__ volatile("pushfq; orq $0x4000, (%%rsp); popfq" ::: "cc", "memory");
    getpid();
    char *av[] = {"lin32test", "child", "arg two", 0}, *ev[] = {0};
    execve("/usr/bin/lin32test", av, ev);
    exit(9);
}

/* 32-bit code's `syscall`: ENOSYS on AMD, SIGILL on Intel, never a kernel crash. */
static void compat_syscall(void) {
    static const unsigned char code[] = {0xb8, 20, 0, 0, 0, 0x0f, 0x05, 0xcb}; /* mov eax, 20; syscall; lret */
    unsigned char *p = mmap(0, 4096, 7, 0x62 /* MAP_32BIT */, -1, 0);
    unsigned char *stk = mmap(0, 8192, 3, 0x62, -1, 0);
    for (unsigned i = 0; i < sizeof code; i++) p[i] = code[i];
    static struct { unsigned off; unsigned short sel; } __attribute__((packed)) far; /* static: rsp changes */
    far.off = (unsigned)(long)p;
    far.sel = 0x23;
    long r;
    __asm__ volatile("movq %%rsp, %%r12; movq %[s], %%rsp; lcalll *%[f]; movq %%r12, %%rsp"
                     : "=a"(r) : [f] "m"(far), [s] "r"(stk + 8000) : "rcx", "rdx", "r8", "r9", "r10", "r11", "r12", "memory", "cc");
    exit((int)r == -38 ? 0 : 4);
}

/* The kernel's scratch area for converted structures is in our memory, above 4 GiB: what
 * it reads back from there can be anything, if another thread writes to it meanwhile. */
static unsigned long scratch_area(void) {
    static char m[65536];
    int fd = open("/proc/self/maps", 0, 0);
    long n = 0, r;
    while (n < (long)sizeof m - 1 && (r = read(fd, m + n, sizeof m - 1 - n)) > 0) n += r;
    close(fd);
    for (char *p = m; p < m + n;) {
        unsigned long v[2] = {0, 0};
        for (int i = 0; i < 2; i++, p++)
            for (; *p && *p != '-' && *p != ' '; p++) v[i] = v[i] << 4 | (*p <= '9' ? *p - '0' : *p - 'a' + 10);
        if (v[0] >= 1ul << 32 && v[1] <= 1ul << 33) return v[0];
        while (p < m + n && *p++ != '\n') {}
    }
    return 0;
}

static void scribbled_scratch(void) {
    int fd = open("/", 0200000, 0);
    long buf = int80(192, 0, 8192, 3, 0x22, -1);
    if (int80(141, fd, buf, 8192, 0, 0) <= 0) exit(1);
    volatile unsigned short *s = (unsigned short *)scratch_area();
    if (!s) exit(2);
    long stk = (long)mmap(0, 16384, 3, 0x22, -1, 0) + 16384 - 64, pid;
    register volatile unsigned short *at __asm__("r12") = s;
    /* CLONE_VM | SIGCHLD; the child uses nothing but registers. */
    __asm__ volatile("syscall; testq %%rax, %%rax; jnz 2f\n"
                     "1: movw $0, 16(%%r12); movw $0xffff, 16(%%r12); movw $24, 16(%%r12); movw $19, 40(%%r12); jmp 1b\n2:"
                     : "=a"(pid) : "a"(56), "D"(0x100 | 17), "S"(stk), "d"(0), "r"(at) : "rcx", "r11", "memory", "cc");
    if (pid < 0) exit(3);
    for (int i = 0; i < 20000; i++) {
        syscall3(8, fd, 0, 0);
        int80(141, fd, buf, 8192, 0, 0);
    }
    kill(pid, 9);
    int st;
    wait4(pid, &st, 0, 0);
}

static volatile int hits;
static void on_sig(int s) { hits += s; }
__attribute__((naked)) static void restorer(void) { __asm__("movl $15, %eax; syscall"); }

int main(int argc, char **argv, char **envp) {
    long pid = getpid();
    check(int80(20, 0, 0, 0, 0, 0) == pid, "getpid");
    unsigned long r12 = 0x1234567812345678, rbx = 0, rsp0, rsp1;
    __asm__ volatile("movq %%rsp, %1; movq %3, %%r13; movabsq $0xabcdef0011223344, %%rbx; movl $20, %%eax; int $0x80; movq %%rbx, %0; movq %%r13, %3; movq %%rsp, %2"
                     : "=r"(rbx), "=&r"(rsp0), "=&r"(rsp1), "+&r"(r12) :: "rax", "rbx", "r13", "memory");
    check(rbx == 0xabcdef0011223344 && r12 == 0x1234567812345678 && rsp0 == rsp1, "64-bit registers kept");
    long p = int80(192, 0, 4096, 3, 0x22, -1);
    check(p > 0 && p < (1l << 32), "mmap2 below 4 GiB");
    *(volatile int *)p = 5;
    check(int80(20, 0, 0, 0, 0, 0) == pid, "getpid after conversions");
    unsigned *ts = (unsigned *)p;
    ts[0] = 0;
    check(int80(265, 0, p, 0, 0, 0) == 0 && ts[0] > 1700000000, "clock_gettime, 32-bit times");
    struct { void (*h)(int); unsigned long flags; void (*r)(void); unsigned long mask; } act = {on_sig, 0x04000000, restorer, 0};
    syscall6(13, 10, (long)&act, 0, 8, 0, 0);
    check(int80(37, pid, 10, 0, 0, 0) == 0 && hits == 10, "64-bit handler from int 0x80");
    check(in_child(filter_x86_64_only) == 0, "seccomp sees the i386 arch");
    check(in_child(nested_task) == 42 << 8, "NT flag, then a 32-bit program");
    check(in_child(scribbled_scratch) == 0, "scratch area written by another thread");
    int st = in_child(compat_syscall);
    check(st == 0 || (st & 127) == 4, "syscall instruction in 32-bit code");
    say(bad ? "int80test FAILED\n" : "int80test ok\n");
    return bad != 0;
}
