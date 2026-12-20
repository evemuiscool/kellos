/* The native Kellos 32-bit ABI (docs/abi32.md, src/compat/kellos32.rs): Kellos call
 * numbers, 64-bit times and offsets, ILP32 structures with pointers, plain-address TLS. */
#include "sys32.h"

enum { ENOMEM = 12, EFAULT = 14, EINVAL = 22, ENOSYS = 38, EINTR = 4, EAGAIN = 11 };
#define PATH "kel32test.tmp" /* in the working directory: several copies may run */
#define LO(v) (u32)(v)
#define HI(v) (u32)((u64)(v) >> 32)

static i64 lseek(int fd, i64 off, int whence) {
    u32 lo, hi;
    __asm__ volatile("int $0x80" : "=a"(lo), "=d"(hi) : "a"(8), "b"(fd), "c"(LO(off)), "d"(HI(off)), "S"(whence) : "memory");
    return (i64)((u64)hi << 32 | lo);
}

static int status_abi(char *out) {
    char b[1024];
    int fd = S3(2, "/proc/self/status", 0, 0), n = S3(0, fd, b, sizeof b - 1);
    S1(3, fd);
    for (int i = 0; i + 5 < n; i++)
        if (same(b + i, "\nAbi:\t", 6)) { int k = 0; for (i += 6; b[i] != '\n' && k < 15; i++) out[k++] = b[i]; out[k] = 0; return 1; }
    return 0;
}

static void test_abi(void) {
    struct { u32 size, version, min, max, personality, cpus; u64 features; char release[32], build[64]; } info;
    check(S2(1024, &info, sizeof info) == 128 && info.size == 128 && info.version == 1 && info.personality == 1, "kellos_abi_info", info.size);
    check(info.features & 64, "KELLOS_FEATURE_COMPAT32", info.features);
    char abi[16];
    check(status_abi(abi) && eq(abi, "kellos"), "personality", 0);
    /* Linux's i386 numbers mean nothing here: 20 is writev, 102 getuid, not socketcall. */
    check(S0(102) == 0 && S0(78) == -ENOSYS && S0(1025) == -ENOSYS && S0(403) == -ENOSYS && S0(-1) == -ENOSYS, "Kellos numbers", S0(78));
    u32 b = 1, c = 2, d = 3, S = 4, D = 5, a;
    __asm__ volatile("int $0x80" : "=a"(a), "+b"(b), "+c"(c), "+d"(d), "+S"(S), "+D"(D) : "a"(39) : "memory");
    check(a > 0 && b == 1 && c == 2 && d == 3 && S == 4 && D == 5, "registers kept", c);
    check(aux(6) == 4096 && eq((char *)aux(15), "i686"), "auxv", aux(6));
}

static void test_files(void) {
    int fd = S3(2, PATH, 0x242, 0600);
    i64 big = (5ll << 30) + 3;
    struct { const void *p; u32 n; } v[2] = {{"native ", 7}, {"words", 5}};
    check(fd >= 0 && S3(20, fd, v, 2) == 12, "writev", fd);
    check(S5(18, fd, "Z", 1, LO(big), HI(big)) == 1, "pwrite64", 0);
    check(lseek(fd, 0, 2) == big + 1, "lseek, 64-bit result", lseek(fd, 0, 2) >> 30);
    check(lseek(fd, -1, 1) == big && lseek(fd, -big - 5, 1) == -EINVAL, "lseek backwards", 0);
    char b[32] = {0};
    check(S3(0, fd, b, 9) == 1 && b[0] == 'Z', "read", b[0]);
    struct { void *p; u32 n; } rv[2] = {{b, 4}, {b + 16, 16}};
    check(S5(295, fd, rv, 2, 7, 0) == 20 && same(b, "word", 4) && b[16] == 's', "preadv", b[0]);
    /* struct stat is the 64-bit one: st_size at 48, st_mtime at 88. */
    u64 st[19];
    st[18] = 0xeeee;
    check(S2(5, fd, st) == 0 && st[6] == (u64)big + 1 && st[11] > 1700000000 && st[18] == 0xeeee, "fstat", st[6] >> 30);
    check(S3(77, fd, 5000, 0) == 0 && S2(4, PATH, st) == 0 && st[6] == 5000, "ftruncate", st[6]);
    S5(18, fd, "page 1", 6, 4096, 0);
    u8 *p = (u8 *)S6(9, 0, 4096, 1, 2, fd, 1);
    check(!FAILED(p) && same(p, "page 1", 6), "mmap offset in pages", p);
    S1(3, fd);
    S1(87, PATH);
    u64 ts[2], lim[2] = {0, 0};
    check(S2(228, 0, ts) == 0 && ts[0] > 1700000000 && ts[1] < 1000000000, "clock_gettime", ts[0]);
    ts[0] = 0; ts[1] = 20000000;
    check(S2(35, ts, 0) == 0, "nanosleep", 0);
    check(S4(302, 0, 7, 0, lim) == 0 && lim[0] >= 256, "prlimit64", lim[0]);
}

static void test_memory(void) {
    u32 n = 0, where[64];
    int r = 0;
    while (n < 64 && !FAILED(r = S6(9, 0, 64 << 20, 0, 0x4022, -1, 0))) where[n++] = r;
    check(n >= 40 && n < 64 && r == -ENOMEM, "address space", n);
    while (n) S2(11, where[--n], 64 << 20);
    u32 b0 = S1(12, 0);
    check(S1(12, b0 + 8192) == (int)(b0 + 8192), "brk", b0);
    int fd = S3(2, "/proc/self/exe", 0, 0);
    check(S3(0, fd, 0xfffffff0, 4) == -EFAULT && S1(3, fd) == 0 && S2(4, "/", 0xfffff000) == -EFAULT, "bad pointers", 0);
}

static u32 tls0[2] = {0x1111, 0}, tls1[2] = {0x2222, 0}, tlst[3][2];
static volatile int words[3], go, bad;
static u8 stacks[3][16384] __attribute__((aligned(16)));
static u32 gs0(void) { u32 v; __asm__ volatile("movl %%gs:0, %0" : "=r"(v)); return v; }
static u32 fs0(void) { u32 v; __asm__ volatile("movl %%fs:0, %0" : "=r"(v)); return v; }
__attribute__((used)) static void thread_body(int i) {
    for (int k = 0; k < 2000; k++) {
        if (gs0() != 0x100u + i) { bad++; break; }
        if (k % 16 == 0) S0(24);
    }
    __sync_fetch_and_add(&go, 1);
}
__attribute__((naked)) static int spawn(u32 flags, void *stack, volatile int *ptid, volatile int *ctid, void *tls) {
    __asm__("pushl %ebx\n\tpushl %esi\n\tpushl %edi\n\t"
            "movl 16(%esp), %ebx\n\tmovl 20(%esp), %ecx\n\tmovl 24(%esp), %edx\n\tmovl 28(%esp), %esi\n\tmovl 32(%esp), %edi\n\t"
            "movl $56, %eax\n\tint $0x80\n\ttestl %eax, %eax\n\tjz 1f\n\tpopl %edi\n\tpopl %esi\n\tpopl %ebx\n\tret\n"
            "1:\tcall thread_body\n\tmovl $60, %eax\n\txorl %ebx, %ebx\n\tint $0x80");
}
static void test_tls_threads(void) {
    u32 back = 0;
    check(S2(158, 0x1001, tls0) == 0 && S2(158, 0x1002, tls1) == 0, "arch_prctl", 0);
    check(gs0() == 0x1111 && fs0() == 0x2222, "%gs and %fs", gs0());
    check(S2(158, 0x1004, &back) == 0 && back == (u32)tls0, "ARCH_GET_GS", back);
    check(S2(158, 0x1003, &back) == 0 && back == (u32)tls1, "ARCH_GET_FS", back);
    for (int i = 0; i < 3; i++) {
        tlst[i][0] = 0x100 + i;
        u32 *sp = (u32 *)(stacks[i] + sizeof stacks[i] - 16);
        sp[0] = i;
        words[i] = 1;
        int r = spawn(0x3d0f00, sp, &words[i], &words[i], tlst[i]);
        check(r > 0, "clone", r);
    }
    for (int i = 0; i < 3; i++) {
        u64 t[2] = {10, 0};
        int v;
        while ((v = words[i]) != 0) if (S4(202, &words[i], 0, v, t) == -110) break;
        check(v == 0, "thread joined", v);
    }
    check(go == 3 && !bad && gs0() == 0x1111 && fs0() == 0x2222, "TLS per thread", bad);
}

static volatile int hits, hsig;
static void on_sig(int s, u32 *info, u8 *uc) {
    hits++; hsig = s;
    if (info[0] != (u32)s || ((u32 *)(uc + 20))[15] != 0x23) hits += 100;
    __asm__ volatile("pcmpeqd %%xmm7, %%xmm7; fninit" ::: "eax", "ecx", "edx", "memory");
    ((u32 *)(uc + 20))[11] = 4321;
}
static void test_signals(void) {
    struct { void *h; u32 flags; void *restorer; u32 mask[2]; } act = {on_sig, 0, 0, {0, 0}}, old;
    check(S4(13, 10, &act, 0, 8) == 0 && S4(13, 10, 0, &old, 8) == 0 && old.h == on_sig, "rt_sigaction", 0);
    static u8 x[16] __attribute__((aligned(16))), y[16] __attribute__((aligned(16)));
    for (int i = 0; i < 16; i++) x[i] = i * 3 + 1;
    u32 r, b = S0(39), c = 10, d = 77;
    __asm__ volatile("movdqa %[x], %%xmm7\n\tint $0x80\n\tmovdqa %%xmm7, %[y]" : "=a"(r), "+b"(b), "+c"(c), "+d"(d), [y] "=m"(y) : "a"(62), [x] "m"(x) : "memory");
    check(hits == 1 && hsig == 10 && r == 4321 && c == 10 && d == 77 && same(x, y, 16), "handler without a restorer", r);
    int p[2];
    char ch;
    S1(22, p);
    S4(13, 14, &act, 0, 8);
    i64 it[4] = {0, 0, 0, 30000};
    hits = 0;
    S3(38, 0, it, 0);
    int rr = S3(0, p[0], &ch, 1);
    check(hits == 1 && rr == 4321, "handler during read", rr);
}

struct msg { void *name; u32 namelen; void *iov; u32 iovlen; void *ctl; u32 ctllen, flags; };
static void test_sockets_exec(char **argv, char **envp) {
    int sv[2], st = 0, pid;
    check(S4(53, 1, 1, 0, sv) == 0, "socketpair", 0);
    struct { void *p; u32 n; } iov = {"hi", 2};
    u32 c[4] = {16, 1, 1, sv[0]}, rc[4] = {0};
    char b[8] = {0};
    struct msg m = {0, 0, &iov, 1, c, 16, 0}, r = {0, 0, &iov, 1, rc, 16, 0};
    check(S3(46, sv[0], &m, 0) == 2, "sendmsg", 0);
    iov.p = b; iov.n = 8;
    check(S3(47, sv[1], &r, 0) == 2 && same(b, "hi", 2) && rc[0] == 16 && rc[3] > 2, "recvmsg, SCM_RIGHTS", rc[0]);
    i64 tv[2] = {0, 20000}; /* a 64-bit timeval */
    check(S5(54, sv[0], 1, 20, tv, 16) == 0 && S3(0, sv[0], b, 1) == -EAGAIN, "SO_RCVTIMEO", 0);
    if ((pid = S0(57)) == 0) {
        char *av[] = {argv[0], "child", 0};
        S3(59, "/proc/self/exe", av, envp);
        S1(60, 98);
    }
    u64 ru[19];
    ru[18] = 7;
    check(S4(61, pid, &st, 0, ru) == pid && st == 43 << 8 && ru[18] == 7, "fork, execve, wait4", st);
    /* A Linux i386 program, from a Kellos one. */
    if ((pid = S0(58)) == 0) {
        char *av[] = {"lin32test", "child", "arg two", 0};
        S3(59, "/usr/bin/lin32test", av, envp);
        S1(60, 98);
    }
    S4(61, pid, &st, 0, 0);
    check(st == 42 << 8, "execve of a Linux program", st);
}

int main(int argc, char **argv, char **envp) {
    if (argc > 1 && eq(argv[1], "child")) return 43;
    test_abi();
    test_files();
    test_memory();
    test_tls_threads();
    test_signals();
    test_sockets_exec(argv, envp);
    return report();
}
