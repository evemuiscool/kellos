/* Handlers for the program's own faults, with their siginfo and ucontext: ones that repair
 * the cause, skip the instruction or move the program elsewhere; and alternate signal
 * stacks (sigaltstack), without which nothing can handle a stack overflow. Runs on Linux
 * too, 64-bit and (-m32) 32-bit. */
#include "sys.h"

typedef unsigned long ul;
#ifdef __i386__
#define SIGPROCMASK 175
#define SIGALTSTACK 186
#define MPROTECT 125
#define SA_RESTORER_ 0
#define restore_rt ((void (*)(void))0)
#define UC(uc, i) (((ul *)(uc))[i])
#define STACK_FLAGS 3
#define SP (5 + 7)
#define TRAPNO (5 + 12)
#define ERR (5 + 13)
#define IP (5 + 14)
#define CR2 (5 + 21)
#define FLAGS (5 + 16)
#define INFO_ADDR 3
struct stack { ul sp; int flags; ul size; };
#else
#define SIGPROCMASK 14
#define SIGALTSTACK 131
#define MPROTECT 10
#define SA_RESTORER_ 0x04000000
__asm__(".text\n.global restore_rt\nrestore_rt:\n mov $15, %eax\n syscall\n");
void restore_rt(void);
#define UC(uc, i) (((ul *)(uc))[i])
#define STACK_FLAGS 3
#define SP (5 + 15)
#define IP (5 + 16)
#define ERR (5 + 19)
#define TRAPNO (5 + 20)
#define CR2 (5 + 22)
#define FLAGS (5 + 17)
#define INFO_ADDR 4
struct stack { ul sp; int flags, pad; ul size; };
#endif
#define SA_SIGINFO 4
#define SA_ONSTACK 0x08000000
#define ILL 4
#define TRAP 5
#define BUS 7
#define FPE 8
#define SEGV 11
#define USR1 10
#define PAGE 4096

struct ksigaction { void (*handler)(int, int *, void *); ul flags; void (*restorer)(void); unsigned mask[2]; };

int failed;
static void check(int ok, const char *what) {
    print(ok ? "ok   " : "FAIL "); print(what); print("\n");
    if (!ok) failed = 1;
}
static void on(int sig, void (*h)(int, int *, void *), ul flags) {
    struct ksigaction a = { h, SA_SIGINFO | SA_RESTORER_ | flags, restore_rt, { 0, 0 } };
    syscall6(SYS_rt_sigaction, sig, (long)&a, 0, 8, 0, 0);
}
static long altstack(struct stack *new, struct stack *old) { return syscall6(SIGALTSTACK, (long)new, (long)old, 0, 0, 0, 0); }
static ul map(ul size, int prot) { return syscall6(SYS_mmap, 0, size, prot, 0x22, -1, 0); }

/* What the last handler saw. */
volatile int hits, sig_, code_, info_sig;
volatile ul addr_, ip_, err_, trapno_, cr2_, handler_sp;
/* What it does about it: make this page usable, or go on from there. */
volatile ul fix_page, go_on, go_on_sp;

static void handler(int sig, int *info, void *uc) {
    ul here;
    hits++; sig_ = sig; info_sig = info[0]; code_ = info[2]; addr_ = *(ul *)(info + INFO_ADDR);
    ip_ = UC(uc, IP); err_ = UC(uc, ERR); trapno_ = UC(uc, TRAPNO); cr2_ = UC(uc, CR2);
    handler_sp = (ul)&here;
    if (sig == TRAP && code_ == 2 && hits == 3) UC(uc, FLAGS) &= ~0x100UL; /* enough steps */
    if (fix_page) { syscall6(MPROTECT, fix_page, PAGE, 3, 0, 0, 0); fix_page = 0; }
    if (go_on && sig != TRAP) { UC(uc, IP) = go_on; go_on = 0; }
    if (go_on_sp) { UC(uc, SP) = go_on_sp; go_on_sp = 0; }
}
static int saw(int sig, int code, ul addr, ul trapno) {
    int ok = hits == 1 && sig_ == sig && info_sig == sig && code_ == code && addr_ == addr && trapno_ == trapno;
    if (!ok) {
        char b[2] = { 0, 0 };
        print("(sig "); b[0] = '0' + sig_ / 10; print(b); b[0] = '0' + sig_ % 10; print(b);
        print(" code "); b[0] = '0' + code_ / 100 % 10; print(b); b[0] = '0' + code_ / 10 % 10; print(b); b[0] = '0' + code_ % 10; print(b);
        print(" trap "); b[0] = '0' + trapno_ / 10 % 10; print(b); b[0] = '0' + trapno_ % 10; print(b); print(")\n");
    }
    hits = 0;
    return ok;
}

/* Run `insn`, at label name_at, going on from name_out if it faults. */
#define TRY(name, insn, ...) do { \
    extern char name##_at[], name##_out[]; \
    go_on = (ul)name##_out; at = (ul)name##_at; \
    __asm__ volatile(".global " #name "_at, " #name "_out\n" #name "_at: " insn "\n" #name "_out:\n" __VA_ARGS__); \
    go_on = 0; } while (0)

static void memory(void) {
    ul p = map(2 * PAGE, 0);
    fix_page = p;
    *(volatile int *)(p + 8) = 42; /* tried again once the handler has made it writable */
    check(*(volatile int *)(p + 8) == 42 && saw(SEGV, 2, p + 8, 14) && cr2_ == p + 8 && (err_ & 6) == 6,
          "a write to a protected page, repaired by the handler");
    fix_page = p + PAGE;
    int v = *(volatile int *)(p + PAGE);
    check(v == 0 && saw(SEGV, 2, p + PAGE, 14) && (err_ & 6) == 4, "and a read");
    ul at;
    TRY(null_read, "movl 16, %%eax", : : : "eax", "memory");
    check(saw(SEGV, 1, 16, 14) && ip_ == at, "a null pointer: skipped by the handler");
    syscall6(SYS_munmap, p, 2 * PAGE, 0, 0, 0, 0);
}

static void arithmetic(void) {
    ul at;
    TRY(div_zero, "divl %%ecx", : : "a"(1), "d"(0), "c"(0) : "cc");
    check(saw(FPE, 1, at, 0) && ip_ == at, "division by zero");
    unsigned short cw = 0x37b, normal = 0x37f; /* division by zero unmasked */
    TRY(x87, "fldcw %0\n fld1\n fldz\n fdivrp\n fwait", : : "m"(cw) : "memory");
    __asm__ volatile("fninit\n fldcw %0" : : "m"(normal));
    check(hits == 1 && sig_ == FPE && code_ == 3 && trapno_ == 16, "an x87 exception");
    hits = 0;
    unsigned csr = 0x1f80 & ~0x200, usual = 0x1f80;
    float one = 1, zero = 0;
    __asm__ volatile("ldmxcsr %0" : : "m"(csr));
    TRY(sse, "divss %1, %0", : "+x"(one) : "x"(zero));
    __asm__ volatile("ldmxcsr %0" : : "m"(usual));
    if (hits == 0) print("skip an SSE exception (this CPU is emulated without them)\n");
    else check(saw(FPE, 3, at, 19), "an SSE exception");
}

static void instructions(void) {
    ul at;
    TRY(ud, "ud2", : : : "memory");
    check(saw(ILL, 2, at, 6), "an illegal instruction");
    TRY(bp, "int3", : : : "memory");
    check(saw(TRAP, 128, 0, 3) && ip_ == at + 1, "a breakpoint");
    TRY(priv, "hlt", : : : "memory");
    check(saw(SEGV, 128, 0, 13), "a privileged instruction");
#ifdef __i386__
    TRY(step, "pushf\n orl $0x100, (%%esp)\n popf\n nop\n nop\n nop\n nop", : : : "memory", "cc");
#else
    TRY(gp, "mov (%0), %%rax", : : "r"(0x8000000000000000UL) : "rax", "memory");
    check(saw(SEGV, 128, 0, 13), "a non-canonical address");
    TRY(step, "sub $128, %%rsp\n pushf\n orl $0x100, (%%rsp)\n popf\n nop\n nop\n nop\n nop\n add $128, %%rsp", : : : "memory", "cc");
#endif
    check(hits == 3 && sig_ == TRAP && code_ == 2 && trapno_ == 1, "single steps, until the handler ends them");
    hits = 0;
}

volatile unsigned handler_csr; /* alternate stacks */
volatile int handler_flags, handler_eperm;
static ul alt;
#define ALT_SIZE (8 * PAGE)
static void alt_handler(int sig, int *info, void *uc) {
    struct stack old, new = { .sp = alt };
    new.size = ALT_SIZE;
    unsigned csr;
    __asm__ volatile("stmxcsr %0" : "=m"(csr));
    handler_csr = csr;
    altstack(0, &old);
    handler_flags = old.flags;
    if (old.flags != 2) handler_eperm = altstack(&new, 0);
    handler(sig, info, uc);
}
static int on_alt(void) { return handler_sp > alt && handler_sp < alt + ALT_SIZE; }

__attribute__((noinline)) static int recurse(int n) {
    volatile char fill[2000];
    fill[0] = n; fill[1999] = n;
    int r = recurse(n + 1); /* never ends */
    return r + fill[n % 2000];
}

/* The child's wait status. */
static int in_child(void (*f)(void)) {
    int st = 0;
    long child = syscall6(SYS_fork, 0, 0, 0, 0, 0, 0);
    if (child == 0) { f(); syscall6(SYS_exit, failed, 0, 0, 0, 0, 0); }
    syscall6(SYS_wait4, child, (long)&st, 0, 0, 0, 0);
    return st;
}

static void overflow_the_stack(void) {
    ul sp;
    extern char recovered[];
#ifdef __i386__
    __asm__ volatile("mov %%esp, %0" : "=r"(sp));
#else
    __asm__ volatile("mov %%rsp, %0" : "=r"(sp));
#endif
    go_on = (ul)recovered; go_on_sp = sp;
#ifdef __i386__
    __asm__ volatile("push %%ebp\n call *%0\n.global recovered\nrecovered:\n mov -4(%%esp), %%ebp" : : "r"(recurse)
                     : "eax", "ecx", "edx", "ebx", "esi", "edi", "memory", "cc");
#else
    __asm__ volatile("sub $128, %%rsp\n mov %%rbp, 120(%%rsp)\n call *%0\n.global recovered\nrecovered:\n mov -8(%%rsp), %%rbp"
                     : : "r"(recurse)
                     : "rax", "rcx", "rdx", "rbx", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15", "memory", "cc");
#endif
    check(hits == 1 && sig_ == SEGV && on_alt(), "a stack overflow, handled on the alternate stack");
    hits = 0;
}

static void kill_me(int sig) {
    syscall6(SYS_kill, syscall6(SYS_getpid, 0, 0, 0, 0, 0, 0), sig, 0, 0, 0, 0);
}

static void blocked_fault(void) {
    unsigned m[2] = { 1u << (SEGV - 1), 0 };
    syscall6(SIGPROCMASK, 0, (long)m, 0, 8, 0, 0);
    *(volatile int *)16 = 1;
}
static void default_fault(void) { on(FPE, 0, 0); __asm__ volatile("divl %%ecx" : : "a"(1), "d"(0), "c"(0) : "cc"); }
static void no_alternate_stack_there(void) {
    struct stack s = { .sp = 0x10000 };
    s.size = ALT_SIZE;
    altstack(&s, 0);
    kill_me(USR1);
}
static void inherited(void) {
    struct stack old;
    altstack(0, &old);
    if (old.sp != alt || old.size != ALT_SIZE || old.flags != 0) failed = 1;
}

static void stacks(void) {
    struct stack s = { .sp = 0 }, old;
    altstack(0, &old);
    check(old.flags == 2 && old.size == 0, "no alternate stack to begin with");
    alt = map(ALT_SIZE, 3);
    s.sp = alt; s.size = 1024;
    check(altstack(&s, 0) == -12, "one too small: ENOMEM");
    s.size = ALT_SIZE; s.flags = 8;
    check(altstack(&s, 0) == -22, "unknown flags: EINVAL");
    s.flags = 0;
    check(altstack(&s, 0) == 0 && altstack(0, &old) == 0 && old.sp == alt && old.size == ALT_SIZE && old.flags == 0, "set and read back");
    unsigned odd = 0x1f80 | 0x6000, csr;
    __asm__ volatile("ldmxcsr %0" : : "m"(odd));
    on(USR1, alt_handler, SA_ONSTACK);
    kill_me(USR1);
    __asm__ volatile("stmxcsr %0" : "=m"(csr));
    check(hits == 1 && on_alt() && handler_flags == 1 && handler_eperm == -1, "a handler on it: SS_ONSTACK, and it can't be changed");
    check(handler_csr == 0x1f80 && (csr & ~0x3f) == odd, "handlers start with a fresh FPU; the program's comes back");
    odd = 0x1f80;
    __asm__ volatile("ldmxcsr %0" : : "m"(odd));
    altstack(0, &old);
    check(old.sp == alt && old.flags == 0, "still set afterwards");
    hits = 0;
    on(USR1, alt_handler, 0);
    kill_me(USR1);
    check(hits == 1 && !on_alt() && handler_flags == 0, "without SA_ONSTACK, on the program's stack");
    hits = 0;
    on(USR1, alt_handler, SA_ONSTACK);
    on(SEGV, alt_handler, SA_ONSTACK);
    overflow_the_stack();
    overflow_the_stack();
    check(in_child(inherited) == 0, "fork keeps it");
    s.flags = 1u << 31; /* SS_AUTODISARM */
    altstack(&s, 0);
    kill_me(USR1);
    altstack(0, &old);
    check(hits == 1 && on_alt() && handler_flags == 2 && old.sp == alt && old.flags == (int)(1u << 31), "SS_AUTODISARM: gone in the handler, back after it");
    hits = 0;
    s.flags = 2;
    altstack(&s, 0); altstack(0, &old);
    check(old.flags == 2 && old.size == 0, "SS_DISABLE");
    check((in_child(no_alternate_stack_there) & 0x7f) == SEGV, "one that isn't there: SIGSEGV");
}

int main(void) {
    on(SEGV, handler, 0); on(BUS, handler, 0); on(FPE, handler, 0); on(ILL, handler, 0); on(TRAP, handler, 0);
    memory();
    arithmetic();
    instructions();
    check((in_child(blocked_fault) & 0x7f) == SEGV, "a fault while its signal is blocked kills");
    check((in_child(default_fault) & 0x7f) == FPE, "and with no handler");
    stacks();
    if (!failed) print("faulttest ok\n");
    return failed;
}
