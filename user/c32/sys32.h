/* Freestanding 32-bit test programs: entry, `int 0x80`, output and checks. Built twice
 * over by user/build.sh: for Linux's i386 ABI (lin32test also runs on a Linux host, the
 * reference for what it expects) and, with KELLOS32, for the Kellos 32-bit one. */
#pragma once
typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef long long i64;
typedef unsigned long size_t;

static inline int sys(int n, u32 a, u32 b, u32 c, u32 d, u32 e, u32 f) {
    int r;
    /* ebp can't be an operand: push the sixth argument and swap it in. */
    __asm__ volatile("pushl %[f]\n\tpushl %%ebp\n\tmovl 4(%%esp), %%ebp\n\tint $0x80\n\tpopl %%ebp\n\taddl $4, %%esp"
                     : "=a"(r) : "a"(n), "b"(a), "c"(b), "d"(c), "S"(d), "D"(e), [f] "m"(f) : "memory", "cc");
    return r;
}
#define S0(n) sys(n, 0, 0, 0, 0, 0, 0)
#define S1(n, a) sys(n, (u32)(a), 0, 0, 0, 0, 0)
#define S2(n, a, b) sys(n, (u32)(a), (u32)(b), 0, 0, 0, 0)
#define S3(n, a, b, c) sys(n, (u32)(a), (u32)(b), (u32)(c), 0, 0, 0)
#define S4(n, a, b, c, d) sys(n, (u32)(a), (u32)(b), (u32)(c), (u32)(d), 0, 0)
#define S5(n, a, b, c, d, e) sys(n, (u32)(a), (u32)(b), (u32)(c), (u32)(d), (u32)(e), 0)
#define S6(n, a, b, c, d, e, f) sys(n, (u32)(a), (u32)(b), (u32)(c), (u32)(d), (u32)(e), (u32)(f))
#define FAILED(r) ((u32)(r) > -4096u)

#ifdef KELLOS32
#define NR_write 1
#define NR_exit_group 231
#else
#define NR_write 4
#define NR_exit_group 252
#endif

int main(int argc, char **argv, char **envp);
static const char *me;

void *memset(void *d, int c, size_t n) { u8 *p = d; while (n--) *p++ = c; return d; }
void *memcpy(void *d, const void *s, size_t n) { u8 *a = d; const u8 *b = s; while (n--) *a++ = *b++; return d; }
static size_t len(const char *s) { size_t n = 0; while (s[n]) n++; return n; }
static int same(const void *a, const void *b, size_t n) { const u8 *x = a, *y = b; while (n--) if (*x++ != *y++) return 0; return 1; }
static int eq(const char *a, const char *b) { return len(a) == len(b) && same(a, b, len(a)); }

static char obuf[512];
static int olen;
static void puts_(const char *s) { while (*s && olen < 500) obuf[olen++] = *s++; }
static void num(int v) {
    char t[12]; int n = 0; u32 u = v < 0 ? -(u32)v : (u32)v;
    do t[n++] = '0' + u % 10; while (u /= 10);
    if (v < 0) obuf[olen++] = '-';
    while (n) obuf[olen++] = t[--n];
}
static void hex(u32 v) { puts_("0x"); for (int i = 28; i >= 0; i -= 4) obuf[olen++] = "0123456789abcdef"[v >> i & 15]; }
static void flush(void) { obuf[olen++] = '\n'; S3(NR_write, 1, obuf, olen); olen = 0; }

static int checks, failures;
/* One check; on failure says which, with a value that helps. */
static void check_(int good, const char *what, int v) {
    checks++;
    if (good) return;
    failures++;
    puts_(me); puts_(" FAIL "); puts_(what); puts_(" ("); num(v); puts_(" = "); hex(v); puts_(")"); flush();
}
#define check(c, what, v) check_(!!(c), what, (int)(v))
static int report(void) {
    puts_(me); puts_(failures ? " FAILED " : " ok "); num(failures ? failures : checks); puts_(failures ? " checks" : " checks"); flush();
    return failures != 0;
}

__attribute__((naked, noreturn, used)) void _start(void) {
    __asm__("movl %esp, %eax\n\txorl %ebp, %ebp\n\tandl $-16, %esp\n\tsubl $12, %esp\n\tpushl %eax\n\tcall cstart\n\tud2");
}
static u32 *auxv;
static u32 aux(u32 k) { for (u32 *a = auxv; a[0]; a += 2) if (a[0] == k) return a[1]; return 0; }
__attribute__((used, noreturn)) void cstart(u32 *sp) {
    int argc = sp[0];
    char **argv = (char **)(sp + 1), **envp = argv + argc + 1, **e = envp;
    while (*e) e++;
    auxv = (u32 *)(e + 1);
    me = argv[0];
    for (const char *p = me; *p; p++) if (*p == '/') me = p + 1;
    int r = main(argc, argv, envp);
    S1(NR_exit_group, r);
    __builtin_unreachable();
}
