/* Linux's i386 ABI as Kellos implements it (src/compat/linux32.rs): old and new
 * generations of the calls, signal frames, TLS descriptors, threads, descriptor passing.
 * Runs on a 32-bit capable Linux host too. */
#include "sys32.h"

enum { EBADF = 9, ENOMEM = 12, EFAULT = 14, EINVAL = 22, ENOSYS = 38, EOVERFLOW = 75, EINTR = 4, EAGAIN = 11 };
#define PATH "/tmp/lin32test.tmp"
struct ts { int s, ns; };
struct ts64 { i64 s, ns; };

static void test_entry(void) {
    u32 b = 0x11111111, c = 0x22222222, d = 0x33333333, S = 0x44444444, D = 0x55555555, a;
    __asm__ volatile("int $0x80" : "=a"(a), "+b"(b), "+c"(c), "+d"(d), "+S"(S), "+D"(D) : "a"(20) : "memory");
    check(a > 0 && a == (u32)S0(20), "getpid", a);
    check(b == 0x11111111 && c == 0x22222222 && d == 0x33333333 && S == 0x44444444 && D == 0x55555555, "registers kept", c);
    u16 cs, ds, es, ss;
    __asm__("mov %%cs, %0; mov %%ds, %1; mov %%es, %2; mov %%ss, %3" : "=r"(cs), "=r"(ds), "=r"(es), "=r"(ss));
    check(cs == 0x23 && ds == 0x2b && es == 0x2b && ss == 0x2b, "selectors", cs << 16 | ss);
    check(S0(500) == -ENOSYS && S0(0x7fffffff) == -ENOSYS && S0(-1) == -ENOSYS, "unknown calls", S0(500));
    check(aux(6) == 4096 && aux(5) > 0 && eq((char *)aux(15), "i686") && aux(25), "auxv", aux(5));
    check(aux(3) && *(u32 *)aux(3) < 0x70000000, "AT_PHDR", aux(3));
    char un[390];
    check(S1(122, un) == 0 && un[0], "uname", un[0]);
    /* getuid: 16- and 32-bit. */
    u32 u16_ = S0(24), u32_ = S0(199), r[3] = {9, 9, 9};
    check(u16_ == (u32_ > 65535 ? 65534 : u32_), "getuid", u16_);
    check(S3(209, &r[0], &r[1], &r[2]) == 0 && r[0] == u32_, "getresuid32", r[0]);
    u16 q[3] = {9, 9, 9};
    check(S3(165, &q[0], &q[1], &q[2]) == 0 && q[0] == u16_, "getresuid16", q[0]);
    /* 64-bit code, by a far call, and back. */
    u32 hi = 0;
    __asm__ volatile("lcall $0x33, $1f\n\tjmp 2f\n"
                     "1:\n\t.byte 0x48, 0xb8\n\t.quad 0x1234567800000000\n\t" /* movabs rax */
                     ".byte 0x48, 0xc1, 0xe8, 0x20\n\t" /* shr rax, 32 */
                     "lret\n2:" : "=a"(hi) :: "memory", "cc");
    check(hi == 0x12345678, "long mode round trip", hi);
}

static u32 rd32(const u8 *p) { return p[0] | p[1] << 8 | p[2] << 16 | (u32)p[3] << 24; }

static void test_files(void) {
    S1(10, PATH);
    int fd = S3(5, PATH, 0x8242 /* O_RDWR, O_CREAT, O_TRUNC, O_LARGEFILE */, 0640);
    check(fd >= 0, "open", fd);
    struct { const void *p; u32 n; } v[3] = {{"hello ", 6}, {"", 0}, {"world", 5}};
    check(S3(146, fd, v, 3) == 11, "writev", 0);
    v[1].n = -1;
    check(S3(146, fd, v, 3) == -EINVAL, "writev negative", 0);
    char b[256];
    check(S3(19, fd, -5, 2) == 6 && S3(3, fd, b, 64) == 5 && same(b, "world", 5), "lseek, read", b[0]);
    struct { void *p; u32 n; } rv[2] = {{b, 3}, {b + 10, 20}};
    check(S5(333, fd, rv, 2, 1, 0) == 10 && same(b, "ell", 3) && same(b + 10, "o world", 7), "preadv", b[0]);

    u8 st[100];
    memset(st, 0xee, sizeof st);
    check(S2(106, PATH, st) == 0 && rd32(st + 20) == 11 && (st[8] | st[9] << 8) == 0100640, "stat", rd32(st + 20));
    check(st[64] == 0xee, "stat size", st[64]);
    u32 ino = rd32(st + 4), mtime = rd32(st + 40);
    memset(st, 0xee, sizeof st);
    check(S2(195, PATH, st) == 0 && rd32(st + 44) == 11 && rd32(st + 48) == 0 && rd32(st + 16) == 0100640, "stat64", rd32(st + 44));
    check(rd32(st + 88) == ino && rd32(st + 12) == ino && rd32(st + 72) == mtime && st[96] == 0xee, "stat64 ino, mtime", rd32(st + 88));
    check(S2(197, fd, st) == 0 && rd32(st + 88) == ino, "fstat64", 0);
    check(S4(300, -100, PATH, st, 0) == 0 && rd32(st + 88) == ino, "fstatat64", 0);

    /* Past 4 GiB: 64-bit offsets in register pairs; the old calls must refuse. */
    u64 big = 5ull << 30;
    check(S5(181, fd, "X", 1, (u32)big, big >> 32) == 1, "pwrite64", 0);
    b[0] = 0;
    check(S5(180, fd, b, 1, (u32)big, big >> 32) == 1 && b[0] == 'X', "pread64", b[0]);
    u64 at = 0;
    check(S5(140, fd, 1, 1u << 30, &at, 0) == 0 && at == big, "_llseek", at >> 30);
    int lr = S3(19, fd, 0, 1); /* a 64-bit Linux kernel truncates instead */
    check(lr == -EOVERFLOW || lr == (int)(u32)big, "lseek overflow", lr);
    check(S2(106, PATH, st) == -EOVERFLOW, "stat overflow", S2(106, PATH, st));
    check(S2(195, PATH, st) == 0 && rd32(st + 48) == 1 && rd32(st + 44) == (u32)big + 1, "stat64 large", rd32(st + 48));
    check(S3(194, fd, 5, 0) == 0 && S2(195, PATH, st) == 0 && rd32(st + 44) == 5, "ftruncate64", rd32(st + 44));
    check(S3(221, fd, 3, 0) >= 0, "fcntl64", 0);
    u8 fs[84];
    u32 fs32[16];
    check(S3(268, "/", 84, fs) == 0 && S2(99, "/", fs32) == 0 && rd32(fs) == fs32[0] && rd32(fs + 4) == fs32[1], "statfs", fs32[1]);
    check(S3(268, "/", 80, fs) == -EINVAL, "statfs64 size", 0);

    struct ts t[2] = {{1000000000, 5000}, {1200000000, 7000}};
    check(S4(320, -100, PATH, t, 0) == 0 && S2(195, PATH, st) == 0 && rd32(st + 72) == 1200000000, "utimensat", rd32(st + 72));
    check(S2(30, PATH, &t[0]) == 0, "utime", 0);

    /* The same directory through both getdents. */
    u8 d1[4096], d2[4096];
    int dd = S3(5, "/", 0x10000, 0), n1 = S3(141, dd, d1, sizeof d1);
    S3(19, dd, 0, 0);
    int n2 = S3(220, dd, d2, sizeof d2), i = 0, j = 0, names = 0, good = 1;
    while (i < n1 && j < n2) {
        u32 l1 = d1[i + 8] | d1[i + 9] << 8, l2 = d2[j + 16] | d2[j + 17] << 8;
        char *a = (char *)d1 + i + 10, *c = (char *)d2 + j + 19;
        if (!eq(a, c) || d1[i + l1 - 1] != d2[j + 18] || rd32(d1 + i) != rd32(d2 + j)) good = 0;
        i += l1; j += l2; names++;
    }
    check(n1 > 0 && n2 > 0 && good && names > 3 && i == n1, "getdents", names);
    S1(6, dd);
    S1(6, fd);
    S1(10, PATH);
}

static void test_memory(void) {
    u8 *p = (u8 *)S6(192, 0, 8192, 3, 0x22, -1, 0);
    check(!FAILED(p) && p[8191] == 0, "mmap2", p);
    p[0] = 7;
    u32 old[6] = {0, 4096, 3, 0x22, -1, 0};
    u8 *q = (u8 *)S1(90, old);
    check(!FAILED(q) && q[0] == 0, "old mmap", q);
    u8 *m = (u8 *)S5(163, p, 8192, 1 << 20, 1, 0);
    check(!FAILED(m) && m[0] == 7, "mremap", m);
    check(S2(91, m, 1 << 20) == 0 && S2(91, q, 4096) == 0, "munmap", 0);
    check(FAILED(S6(192, 0xfffff000, 4096, 3, 0x32, -1, 0)), "mmap fixed at the top", 0);
    check(FAILED(S2(91, 0xffffe000, 4096)), "munmap past the end", 0);
    u32 b0 = S1(45, 0), b1 = S1(45, b0 + 100000);
    check(b1 == b0 + 100000, "brk", b1);
    *(u8 *)(b1 - 1) = 1;
    /* Page offsets: 8 KiB into a file is page 2. */
    int fd = S3(5, PATH, 0x242, 0600);
    S5(181, fd, "page two", 8, 8192, 0);
    p = (u8 *)S6(192, 0, 4096, 1, 2, fd, 2);
    check(!FAILED(p) && same(p, "page two", 8), "mmap2 offset", p);
    S1(6, fd);
    S1(10, PATH);
    /* All there is: more than 2.5 GiB, every address below 4 GiB, then ENOMEM. */
    u32 got = 0, where[64];
    int r = 0;
    while (got < 64 && !FAILED(r = S6(192, 0, 64 << 20, 0, 0x4022, -1, 0))) where[got++] = r;
    check(got >= 40 && got < 64 && r == -ENOMEM, "address space", got);
    while (got) S2(91, where[--got], 64 << 20);
    fd = S3(5, "/proc/self/exe", 0, 0);
    check(S3(3, fd, 0xfffffff0, 4) == -EFAULT && S1(6, fd) == 0 && S2(195, "/", 0xfffff000) == -EFAULT && S2(195, 0xffffffff, obuf) == -EFAULT, "bad pointers", 0);
}

static void test_time(void) {
    struct ts a = {0, 0};
    struct ts64 b = {0, 0};
    struct { int s, us; } tv;
    check(S2(265, 0, &a) == 0 && S2(403, 0, &b) == 0 && b.s - a.s < 2 && b.s >= a.s && a.s > 1700000000, "clock_gettime", a.s);
    check(S2(78, &tv, 0) == 0 && tv.s - a.s < 2 && tv.us < 1000000, "gettimeofday", tv.s);
    check(S1(13, 0) - a.s < 2, "time", S1(13, 0));
    S2(265, 1, &a);
    struct ts d = {0, 30000000}, e;
    check(S2(162, &d, 0) == 0, "nanosleep", 0);
    struct ts64 d64 = {0, 20000000};
    check(S4(407, 1, 0, &d64, 0) == 0, "clock_nanosleep_time64", 0);
    S2(265, 1, &e);
    int ms = (e.s - a.s) * 1000 + (e.ns - a.ns) / 1000000;
    check(ms >= 49 && ms < 5000, "slept", ms);
    d.ns = 2000000000;
    check(S2(162, &d, 0) == -EINVAL, "nanosleep invalid", 0);
    int fd = S2(322, 1, 0), one = 1, z = 0;
    int it[4] = {0, 0, 0, 1000000}, cur[4] = {9, 9, 9, 9};
    u64 n = 0;
    check(S4(325, fd, 0, it, 0) == 0 && S3(3, fd, &n, 8) == 8 && n == 1 && S2(326, fd, cur) == 0 && !cur[2] && !cur[3], "timerfd", n);
    S1(6, fd);
    (void)one; (void)z;
    u32 si[17];
    si[16] = 0xeeeeeeee;
    check(S1(116, si) == 0 && si[4] && si[13] && si[16] == 0xeeeeeeee, "sysinfo", si[4]);
}

static volatile int hits, hsig;
static volatile u32 hcode, hpid, hip, hesp, hgs;
typedef struct { u32 gs, fs, es, ds, di, si, bp, sp, bx, dx, cx, ax, trap, err, ip, cs, fl, sp2, ss, fp, mask, cr2; } ctx;
static void on_sig(int s) {
    hits++; hsig = s;
    u16 ds;
    __asm__("mov %%ds, %0; mov %%esp, %1" : "=r"(ds), "=r"(hesp));
    if (ds != 0x2b) hits += 100;
    /* Leave the FPU and all registers in a mess. */
    __asm__ volatile("fninit; fldpi; fldpi; pcmpeqd %%xmm0, %%xmm0; pcmpeqd %%xmm7, %%xmm7; cld" ::: "eax", "ecx", "edx", "memory");
}
static void on_info(int s, u32 *info, u8 *uc) {
    ctx *c = (ctx *)(uc + 20);
    hits++; hsig = s; hcode = info[2]; hip = c->ip; hgs = c->gs;
    c->ax = 12345; /* what the interrupted call seems to return */
    if (info[0] != (u32)s) hits += 100;
}

static int raise_with_state(int sig) {
    /* kill(getpid(), sig) with known values everywhere. */
    static u8 x[16] __attribute__((aligned(16))), y[16] __attribute__((aligned(16)));
    static double out;
    for (int i = 0; i < 16; i++) x[i] = i * 7 + 1;
    u32 b = S0(20), c = sig, d = 0xd00d, S = 0x5151, D = 0xd1d1, r;
    __asm__ volatile("fninit; fld1; fld1; faddp; movdqa %[x], %%xmm7\n\tint $0x80\n\tmovdqa %%xmm7, %[y]; fstpl %[o]"
                     : "=a"(r), "+b"(b), "+c"(c), "+d"(d), "+S"(S), "+D"(D), [y] "=m"(y), [o] "=m"(out) : "a"(37), [x] "m"(x) : "memory");
    check(c == (u32)sig && d == 0xd00d && S == 0x5151 && D == 0xd1d1, "registers over a handler", c);
    check(same(x, y, 16) && out == 2.0, "FPU over a handler", y[0]);
    return r;
}

static void test_signals(void) {
    u32 act[4] = {(u32)on_sig, 0, 0, 0}, old[4] = {1, 1, 1, 1}; /* handler, mask, flags, restorer */
    check(S3(67, 10, act, old) == 0 && old[0] == 0, "sigaction", old[0]);
    int r = raise_with_state(10);
    check(r == 0 && hits == 1 && hsig == 10, "old-style handler", hits);
    u32 rt[5] = {(u32)on_info, 4 /* SA_SIGINFO */, 0, 0, 0};
    check(S4(174, 12, rt, 0, 8) == 0 && S4(174, 12, rt, 0, 4) == -EINVAL, "rt_sigaction", 0);
    hits = 0;
    r = raise_with_state(12);
    check(hits == 1 && hsig == 12 && hip > 0x10000 && r == 12345, "rt handler, context", r);
    check(S2(48, 10, on_sig) == (int)on_sig, "signal()", 0);
    raise_with_state(10);
    check(S3(67, 10, 0, old) == 0 && old[0] == 0, "signal() is one-shot", old[0]);

    /* Blocking, with 32-bit masks, and sigsuspend. */
    S3(67, 10, act, 0);
    u32 set = 1 << 9, was = 0, pend = 0;
    hits = 0;
    check(S3(126, 0, &set, &was) == 0 && was == 0, "sigprocmask", was);
    S2(37, S0(20), 10);
    check(S1(73, &pend) == 0 && pend == set && hits == 0, "sigpending", pend);
    check(S3(72, 0, 0, 0) == -EINTR && hits == 1, "sigsuspend", hits);
    check(S3(126, 1, &set, &was) == 0 && was == set, "mask restored", was);

    /* alarm() interrupting read(): restarted with SA_RESTART, EINTR without. */
    int p[2];
    char c;
    S1(42, p);
    act[0] = (u32)on_sig; act[2] = 0;
    S3(67, 14, act, 0);
    int it[4] = {0, 0, 0, 30000};
    hits = 0;
    check(S3(104, 0, it, 0) == 0 && S3(3, p[0], &c, 1) == -EINTR && hits == 1, "EINTR", hits);
    act[2] = 0x10000000;
    S3(67, 14, act, 0);
    int pid = S0(2);
    if (pid == 0) {
        struct ts t = {0, 200000000};
        S2(162, &t, 0);
        S3(4, p[1], "r", 1);
        S1(1, 0);
    }
    hits = 0; c = 0;
    S3(104, 0, it, 0);
    check(S3(3, p[0], &c, 1) == 1 && c == 'r' && hits == 1, "SA_RESTART", hits);
    S3(7, pid, 0, 0);

    /* SIGSEGV's default, and a frame whose selectors were scribbled on. */
    int st = 0;
    if ((pid = S0(2)) == 0) { __asm__ volatile("movl $1, 8"); S1(1, 0); }
    check(S3(7, pid, &st, 0) == pid && (st & 127) == 11, "fault kills", st);
}

/* sigreturn with every selector replaced by something unloadable. */
static u32 evil_sel;
static void on_evil(int s, u32 *info, u8 *uc) {
    ctx *c = (ctx *)(uc + 20);
    (void)s; (void)info;
    c->gs = c->fs = c->es = evil_sel;
}
static void on_evil_cs(int s, u32 *info, u8 *uc) { (void)s; (void)info; ((ctx *)(uc + 20))->cs = evil_sel; }
static void test_evil_frames(void) {
    static const u16 sels[] = {0x10, 0x18, 0x40, 0x43, 0x53, 0x63, 0x73, 0x78, 0x7b, 0x83, 0x7, 0xffff, 0xfff8};
    u32 rt[5] = {(u32)on_evil, 4, 0, 0, 0};
    S4(174, 12, rt, 0, 8);
    for (u32 i = 0; i < sizeof sels / 2; i++) {
        int pid = S0(2), st = 0;
        if (pid == 0) { evil_sel = sels[i]; S2(37, S0(20), 12); S0(158); S1(1, 0); }
        S3(7, pid, &st, 0);
        check(st == 0 || (st & 127) == 11, "bad selector in a frame", st);
    }
    rt[0] = (u32)on_evil_cs;
    S4(174, 12, rt, 0, 8);
    for (u32 i = 0; i < sizeof sels / 2; i++) {
        int pid = S0(2), st = 0;
        if (pid == 0) { evil_sel = sels[i]; S2(37, S0(20), 12); S1(1, 0); }
        S3(7, pid, &st, 0);
        check((st & 127) == 11, "bad code segment in a frame", st);
    }
}

struct desc { u32 entry, base, limit, flags; };
static u32 tls_main[4], tls_child[4][4];
static volatile int tid_word[4], go, bad_tls;
static u8 stacks[4][16384] __attribute__((aligned(16)));
static u32 gs0(void) { u32 v; __asm__ volatile("movl %%gs:0, %0" : "=r"(v)); return v; }

__attribute__((used)) static void thread_body(int i) {
    for (int k = 0; k < 2000; k++) {
        if (gs0() != 0x1000u + i) { bad_tls++; break; }
        if (k % 16 == 0) S0(158);
    }
    __sync_fetch_and_add(&go, 1);
}

/* clone(flags, stack, parent tid, tls, child tid); the child runs thread_body(*stack). */
__attribute__((naked)) static int spawn(u32 flags, void *stack, volatile int *ptid, void *tls, volatile int *ctid) {
    __asm__("pushl %ebx\n\tpushl %esi\n\tpushl %edi\n\t"
            "movl 16(%esp), %ebx\n\tmovl 20(%esp), %ecx\n\tmovl 24(%esp), %edx\n\tmovl 28(%esp), %esi\n\tmovl 32(%esp), %edi\n\t"
            "movl $120, %eax\n\tint $0x80\n\ttestl %eax, %eax\n\tjz 1f\n\tpopl %edi\n\tpopl %esi\n\tpopl %ebx\n\tret\n"
            "1:\tcall thread_body\n\tmovl $1, %eax\n\txorl %ebx, %ebx\n\tint $0x80");
}

static void test_tls_threads(void) {
    struct desc d = {-1, (u32)tls_main, 0xfffff, 0x51};
    tls_main[0] = 0xabcd;
    check(S1(243, &d) == 0 && d.entry >= 12 && d.entry <= 14, "set_thread_area", d.entry);
    __asm__ volatile("movw %w0, %%gs" :: "r"(d.entry << 3 | 3));
    check(gs0() == 0xabcd, "%gs:0", gs0());
    struct desc g = {d.entry, 0, 0, 0};
    check(S1(244, &g) == 0 && g.base == (u32)tls_main && g.limit == 0xfffff && g.flags == 0x51, "get_thread_area", g.flags);
    struct desc bad = {d.entry, 0, 0xfffff, 0x50}; /* a 16-bit segment */
    check(S1(243, &bad) == -EINVAL, "16-bit segment refused", 0);
    bad.flags = 0x51; bad.entry = 5;
    check(S1(243, &bad) == -EINVAL, "entry 5 refused", 0);
    /* fork keeps it. */
    int st = 1, pid = S0(2);
    if (pid == 0) { S0(158); S1(1, gs0() != 0xabcd); }
    S3(7, pid, &st, 0);
    check(st == 0, "TLS after fork", st);

    for (int i = 0; i < 4; i++) {
        tls_child[i][0] = 0x1000 + i;
        struct desc t = {d.entry, (u32)tls_child[i], 0xfffff, 0x51};
        u32 *sp = (u32 *)(stacks[i] + sizeof stacks[i] - 16);
        sp[0] = i;
        /* VM FS FILES SIGHAND THREAD SYSVSEM SETTLS PARENT_SETTID CHILD_CLEARTID */
        int r = spawn(0x3d0f00, sp, &tid_word[i], &t, &tid_word[i]);
        check(r > 0, "clone", r);
    }
    for (int i = 0; i < 4; i++) {
        struct ts t = {10, 0};
        int v;
        while ((v = tid_word[i]) != 0) if (S4(240, &tid_word[i], 0, v, &t) == -110) break;
        check(v == 0, "thread joined", v);
    }
    check(go == 4 && !bad_tls && gs0() == 0xabcd, "each thread its own %gs", bad_tls);
    struct ts t = {0, 30000000};
    check(S4(240, &go, 0, 4, &t) == -110 && S4(240, &go, 0, 5, 0) == -EAGAIN, "futex timeout", 0);
    struct ts64 t64 = {0, 30000000};
    check(S4(422, &go, 0, 4, &t64) == -110, "futex_time64", 0);

    /* Clearing the descriptor of a loaded selector, then switching tasks: the next load
     * finds nothing there. Ours to survive or die of, not the kernel's. */
    if ((pid = S0(2)) == 0) {
        struct desc z = {d.entry, 0, 0, 0x28};
        check(S1(243, &z) == 0, "clear thread area", 0);
        for (int i = 0; i < 50; i++) S0(158);
        struct ts n = {0, 20000000};
        S2(162, &n, 0);
        S1(1, 0);
    }
    S3(7, pid, &st, 0);
    check(st == 0, "cleared descriptor", st);
    /* Robust futexes: a 32-bit list, walked at exit. */
    u32 *sh = (u32 *)S6(192, 0, 4096, 3, 0x21, -1, 0);
    if ((pid = S0(2)) == 0) {
        static u32 node, head[3];
        u32 *lk = sh + 1;
        node = (u32)head; head[0] = (u32)&node; head[1] = (u32)lk - (u32)&node; head[2] = 0;
        *lk = S0(224);
        S1(1, S2(311, head, 12) != 0 || S2(311, head, 24) != -EINVAL);
    }
    S3(7, pid, &st, 0);
    check(st == 0 && sh[1] == 0x40000000, "robust list", sh[1]);
    u32 hp = 0, hl = 0;
    check(S3(312, 0, &hp, &hl) == 0 && hl == 12, "get_robust_list", hl);
}

struct msg { void *name; u32 namelen; void *iov; u32 iovlen; void *ctl; u32 ctllen, flags; };
static void test_sockets(void) {
    int sv[2], ds;
    u32 a[6] = {1, 1, 0, (u32)sv};
    check(S2(102, 8, a) == 0, "socketcall socketpair", 0);
    int p[2];
    S1(42, p);
    struct { void *p; u32 n; } iov = {"fd", 2};
    u32 c[8] = {12 + 8, 1, 1, p[0], p[1]};
    struct msg m = {0, 0, &iov, 1, c, 20, 0};
    u32 sm[3] = {sv[0], (u32)&m, 0};
    check(S2(102, 16, sm) == 2, "sendmsg with descriptors", 0);
    char b[16] = {0};
    u32 rc[16];
    memset(rc, 0, sizeof rc);
    iov.p = b; iov.n = sizeof b;
    struct msg r = {0, 0, &iov, 1, rc, sizeof rc, 0xff};
    check(S3(372, sv[1], &r, 0) == 2 && same(b, "fd", 2), "recvmsg", b[0]);
    check(r.ctllen == 20 && rc[0] == 20 && rc[1] == 1 && rc[2] == 1 && r.flags == 0, "SCM_RIGHTS", r.ctllen);
    S3(4, rc[4], "through", 7);
    check(S3(3, p[0], b, 16) == 7 && same(b, "through", 7), "passed descriptor works", 0);
    S1(6, rc[3]); S1(6, rc[4]);
    /* Room for one of two: the other is closed, and the program told. */
    iov.p = "x"; iov.n = 1; m.ctl = c; m.ctllen = 20;
    S3(370, sv[0], &m, 0);
    iov.p = b;
    r.ctl = rc; r.ctllen = 16; r.flags = 0;
    int n0 = S1(41, 0);
    S1(6, n0);
    check(S3(372, sv[1], &r, 0) == 1 && r.ctllen == 16 && rc[0] == 16 && (r.flags & 8), "truncated SCM_RIGHTS", r.flags);
    S1(6, rc[3]);
    ds = S1(41, 0);
    check(ds == n0, "no descriptor leaked", ds - n0);
    S1(6, ds);

    /* Timeouts with a 32-bit timeval, both ways. */
    int tv[2] = {0, 50000}, got[2] = {0, 0};
    u32 l = 8;
    check(S5(366, sv[0], 1, 20, tv, 8) == 0 && S5(365, sv[0], 1, 20, got, &l) == 0 && l == 8 && !got[0] && got[1] >= 40000 && got[1] <= 60000, "SO_RCVTIMEO", got[1]);
    check(S3(3, sv[0], b, 1) == -EAGAIN, "read timed out", 0);

    /* UDP over loopback, with addresses and sendmmsg. */
    struct { u16 fam, port; u32 ip; u32 z[2]; } ad = {2, 0, 0x0100007f, {0, 0}};
    int s1 = S3(359, 2, 2, 0), s2 = S3(359, 2, 2, 0);
    l = 16;
    check(S3(361, s1, &ad, 16) == 0 && S3(367, s1, &ad, &l) == 0 && ad.port, "bind", ad.port);
    struct { struct msg h; u32 n; } mm[2];
    struct { void *p; u32 n; } io[2] = {{"one", 3}, {"three", 5}};
    for (int i = 0; i < 2; i++) { mm[i].h = (struct msg){&ad, 16, &io[i], 1, 0, 0, 0}; mm[i].n = 99; }
    check(S4(345, s2, mm, 2, 0) == 2 && mm[0].n == 3 && mm[1].n == 5, "sendmmsg", mm[1].n);
    char rb[2][8];
    for (int i = 0; i < 2; i++) { io[i].p = rb[i]; io[i].n = 8; mm[i].h = (struct msg){0, 0, &io[i], 1, 0, 0, 0}; }
    check(S5(337, s1, mm, 2, 0x10000, 0) == 2 && mm[1].n == 5 && same(rb[1], "three", 5), "recvmmsg", mm[1].n);

    /* select on 32-bit words: the word after the set must stay as it was. */
    int lo = s1 < 32 ? s1 : 0;
    S6(369, s2, "q", 1, 0, &ad, 16);
    u32 set[2] = {1u << lo, 0xdeadbeef};
    int stv[2] = {2, 0};
    check(S5(142, lo + 1, set, 0, 0, stv) == 1 && set[0] == 1u << lo && set[1] == 0xdeadbeef, "_newselect", set[1]);
    u32 os[5] = {lo + 1, (u32)set, 0, 0, (u32)stv};
    check(S1(82, os) == 1, "old select", 0);
    struct { int fd; short ev, rev; } pf = {s1, 1, 0};
    struct ts pt = {1, 0};
    check(S5(309, &pf, 1, &pt, 0, 8) == 1 && pf.rev == 1, "ppoll", pf.rev);
    int ep = S1(329, 0);
    struct { u32 ev; u32 d[2]; } ev = {1, {7, 8}}, oe = {0, {0, 0}};
    check(S4(255, ep, 1, s1, &ev) == 0 && S4(256, ep, &oe, 1, 1000) == 1 && oe.d[0] == 7 && oe.d[1] == 8, "epoll", oe.d[0]);

    /* Interfaces: 32-byte ifreqs. */
    struct { char name[16]; u32 d[4]; } ifr[8];
    u32 ifc[2] = {sizeof ifr, (u32)ifr};
    memset(ifr, 0, sizeof ifr);
    check(S3(54, s1, 0x8912, ifc) == 0 && ifc[0] >= 32 && ifc[0] % 32 == 0, "SIOCGIFCONF", ifc[0]);
    int found = 0;
    for (u32 i = 0; i < ifc[0] / 32; i++) if (eq(ifr[i].name, "lo") && ifr[i].d[1] == 0x0100007f) found = 1;
    check(found, "lo in SIOCGIFCONF", ifr[0].d[1]);
    struct { struct { char name[16]; u32 d[4]; } r; u32 guard; } one = {{"lo", {0}}, 0xdeadbeef};
    check(S3(54, s1, 0x8913, &one) == 0 && (one.r.d[0] & 9) == 9 && one.guard == 0xdeadbeef, "SIOCGIFFLAGS", one.r.d[0]);
    S1(6, s1); S1(6, s2); S1(6, ep); S1(6, sv[0]); S1(6, sv[1]); S1(6, p[0]); S1(6, p[1]);
}

static void on_sigsys(int s, u32 *info, u8 *uc) {
    (void)s;
    hits++; hcode = info[4]; hpid = info[5];
    ((ctx *)(uc + 20))->ax = 777;
}
static void test_seccomp(void) {
    int st = 0, pid = S0(2);
    if (pid == 0) {
        struct { u16 op; u8 t, f; u32 k; } prog[] = {
            {0x20, 0, 0, 4}, {0x15, 1, 0, 0x40000003}, {0x06, 0, 0, 0x80000000}, /* arch: i386 or die */
            {0x20, 0, 0, 0}, {0x15, 0, 1, 20}, {0x06, 0, 0, 0x00050000 | 99},    /* getpid: errno 99 */
            {0x15, 0, 1, 64}, {0x06, 0, 0, 0x00030000}, {0x06, 0, 0, 0x7fff0000} /* getppid: trap */
        };
        struct { u16 n; void *p; } fp = {9, prog};
        u32 rt[5] = {(u32)on_sigsys, 4, 0, 0, 0};
        S4(174, 31, rt, 0, 8);
        check(S5(172, 38, 1, 0, 0, 0) == 0 && S3(172, 22, 2, &fp) == 0, "seccomp filter", 0);
        check(S0(20) == -99, "filtered by i386 number", S0(20));
        hits = 0;
        check(S0(64) == 777 && hits == 1 && hcode == 64 && hpid == 0x40000003, "SIGSYS", hcode);
        S1(1, failures);
    }
    S3(7, pid, &st, 0);
    check(st == 0, "seccomp child", st);
    if ((pid = S0(2)) == 0) { S2(172, 22, 1); S3(4, 1, "", 0); S0(20); S1(1, 0); }
    S3(7, pid, &st, 0);
    check((st & 127) == 9 || (st & 127) == 31, "strict mode", st);
}

/* Calls today's glibc doesn't make (any more). */
static void test_rest(void) {
    u32 uid = S0(199);
    u64 ca[8] = {0, 0, 0, 0, 17 /* exit_signal */, 0, 0, 0};
    int st = 0, pid = S2(435, ca, sizeof ca);
    if (pid == 0) S1(1, 6);
    check(pid > 0 && S3(7, pid, &st, 0) == pid && st == 6 << 8, "clone3", pid);

    int fd = S3(5, PATH, 0x242, 0600);
    S3(4, fd, "0123456789", 10);
    int tv[4] = {1000000000, 1000, 1100000000, 2000};
    u8 s[100];
    check(S2(271, PATH, tv) == 0 && S2(195, PATH, s) == 0 && rd32(s + 72) == 1100000000 && rd32(s + 76) == 2000000, "utimes", rd32(s + 72));
    tv[2] = 1150000000;
    check(S3(299, -100, PATH, tv) == 0 && S2(195, PATH, s) == 0 && rd32(s + 72) == 1150000000, "futimesat", rd32(s + 72));

    int p[2], off = 4;
    S1(42, p);
    char b[16] = {0};
    check(S4(187, p[1], fd, &off, 3) == 3 && off == 7 && S3(3, p[0], b, 16) == 3 && same(b, "456", 3), "sendfile", off);
    u64 off64 = 8;
    check(S4(239, p[1], fd, &off64, 9) == 2 && off64 == 10 && S3(3, p[0], b, 16) == 2 && same(b, "89", 2), "sendfile64", off64);
    S1(6, p[0]); S1(6, p[1]); S1(6, fd); S1(10, PATH);

    /* Socket timeouts in their 2038-proof form: 64-bit times whatever the program. */
    int sk = S3(359, 2, 2, 0);
    i64 t[2] = {0, 40000}, g[2] = {9, 9};
    u32 l = 16;
    check(S5(366, sk, 1, 66, t, 16) == 0 && S5(365, sk, 1, 66, g, &l) == 0 && l == 16 && g[0] == 0 && g[1] >= 30000 && g[1] <= 50000, "SO_RCVTIMEO_NEW", g[1]);
    check(S3(3, sk, b, 1) == -EAGAIN, "read timed out (new)", 0);
    S1(6, sk);

    u16 was[64], set[2] = {7, 65534}, got[4] = {0};
    int n = S2(80, 64, was);
    check(n >= 0, "getgroups16", n);
    int r = S2(81, 2, set);
    if (uid == 0) {
        check(r == 0 && S2(80, 4, got) == 2 && got[0] == 7 && got[1] == 65534, "setgroups16", got[1]);
        S2(81, n, was);
    } else check(r == -1, "setgroups16 refused", r);

    /* Devices only root opens: the same size from both calls, one with a long in it. */
    static const char *disks[] = {"/dev/sda", "/dev/nvme0n1", "/dev/ahci0p0"};
    for (int i = 0; i < 3; i++) {
        if ((fd = S3(5, disks[i], 0, 0)) < 0) continue;
        struct { u32 v, guard; } sec = {0, 0xdeadbeef};
        u64 bytes = 0;
        r = S3(54, fd, 0x1260, &sec);
        check(r == 0 && S3(54, fd, 0x80041272, &bytes) == 0 && bytes >> 9 == sec.v && sec.v && sec.guard == 0xdeadbeef, "BLKGETSIZE", r ? r : (int)sec.v);
        puts_("(disk)"); flush();
        S1(6, fd);
    }
    if ((fd = S3(5, "/dev/fb0", 0, 0)) >= 0) {
        u8 fix[72];
        memset(fix, 0xee, sizeof fix);
        u32 var[40];
        r = S3(54, fd, 0x4602, fix);
        check(r == 0 && S3(54, fd, 0x4600, var) == 0 && rd32(fix + 44) >= var[0] * var[6] / 8 && rd32(fix + 20) >= rd32(fix + 44) * var[1] && fix[68] == 0xee,
              "FBIOGET_FSCREENINFO", r ? r : (int)rd32(fix + 44));
        puts_("(frame buffer)"); flush();
        S1(6, fd);
    }
}

static void test_exec(char **envp) {
    int p[2], st = 0, pid, ru[19];
    S1(42, p);
    char b[64];
    if ((pid = S0(190)) == 0) { /* vfork */
        S2(63, p[1], 1);
        char *av[] = {"sh", "-c", "echo $X 64; exit 5", 0}, *ev[] = {"X=from32", "PATH=/bin:/usr/bin", 0};
        S3(11, "/bin/sh", av, ev);
        S1(1, 99);
    }
    S1(6, p[1]);
    ru[18] = 0x77;
    check(S4(114, pid, &st, 0, ru) == pid && st == 5 << 8 && ru[18] == 0x77, "wait4, rusage", st);
    check(S3(3, p[0], b, 64) == 10 && same(b, "from32 64\n", 10), "execve of a 64-bit program", b[0]);
    S1(6, p[0]);
    if ((pid = S0(2)) == 0) {
        char *av[] = {"/proc/self/exe", "child", "arg two", 0};
        S3(11, "/proc/self/exe", av, envp);
        S1(1, 98);
    }
    S3(7, pid, &st, 0);
    check(st == 42 << 8, "execve of itself", st);
}

int main(int argc, char **argv, char **envp) {
    if (argc > 2 && eq(argv[1], "child")) return eq(argv[2], "arg two") && argc == 3 && argv[3] == 0 ? 42 : 1;
    test_entry();
    test_files();
    test_memory();
    test_time();
    test_signals();
    test_evil_frames();
    test_tls_threads();
    test_sockets();
    test_seccomp();
    test_rest();
    test_exec(envp);
    return report();
}
