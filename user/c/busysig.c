/* Signal handlers in a program that is busy and makes no system calls: they run at an
 * interrupt, between any two instructions, and the program must find every register, the
 * flags, the SSE state and its red zone as they were. Also from another process, moving
 * the program elsewhere through the ucontext, blocked signals, a busy handler, and page
 * faults. Runs on Linux too, 64-bit and (-m32) 32-bit. */
#include "sys.h"

#ifdef __i386__
#define SIGPROCMASK 175
#define SETITIMER 104
#define SA_RESTORER_ 0
#define restore_rt ((void (*)(void))0)
#define UC_IP(uc) (((unsigned *)(uc))[5 + 14])
#define NREG 7
#define NXMM 8
#else
#define SIGPROCMASK 14
#define SETITIMER 38
#define SA_RESTORER_ 0x04000000
__asm__(".text\n.global restore_rt\nrestore_rt:\n mov $15, %eax\n syscall\n");
void restore_rt(void);
#define UC_IP(uc) (((unsigned long *)(uc))[5 + 16])
#define NREG 15
#define NXMM 16
#endif
#define SA_SIGINFO 4
#define USR1 10
#define ALRM 14

struct ksigaction { void (*handler)(int, void *, void *); unsigned long flags; void (*restorer)(void); unsigned mask[2]; };

int failed;
static void check(int ok, const char *what) {
    static long last;
    long ts[2], ms, shown;
    syscall6(SYS_clock_gettime, 1, (long)ts, 0, 0, 0, 0);
    ms = ts[0] * 1000 + ts[1] / 1000000;
    shown = last ? ms - last : 0; last = ms;
    print(ok ? "ok   " : "FAIL "); print(what); print(" ("); print_num(shown); print(" ms)\n");
    if (!ok) failed = 1;
}

static void on(int sig, void (*h)(int, void *, void *)) {
    struct ksigaction a = { h, SA_SIGINFO | SA_RESTORER_, restore_rt, { 0, 0 } };
    syscall6(SYS_rt_sigaction, sig, (long)&a, 0, 8, 0, 0);
}
/* SIGALRM every `us` microseconds, 0: no more. */
static void every(long us) {
    long it[4] = { 0, us, 0, us };
    syscall6(SETITIMER, 0, (long)it, 0, 0, 0, 0);
}
static void mask(int how, int sig) {
    unsigned m[2] = { 1u << (sig - 1), 0 };
    syscall6(SIGPROCMASK, how, (long)m, 0, 8, 0, 0);
}

volatile int alarms, usr1s, bad_entry;

/* Leave nothing in any register a handler may change. */
static void alarm_handler(int sig, void *info, void *uc) {
    unsigned long flags;
    __asm__ volatile("pushf\n\tpop %0" : "=r"(flags));
    if (flags & 0x400 || sig != ALRM) bad_entry = 1; /* the ABI wants the direction flag clear */
    alarms++;
#ifdef __i386__
    __asm__ volatile("xor %%eax, %%eax\n xor %%ecx, %%ecx\n xor %%edx, %%edx\n"
        "pxor %%xmm0, %%xmm0\n pxor %%xmm3, %%xmm3\n pxor %%xmm7, %%xmm7\n" : : : "eax", "ecx", "edx", "cc");
#else
    __asm__ volatile("xor %%eax, %%eax\n xor %%ecx, %%ecx\n xor %%edx, %%edx\n xor %%esi, %%esi\n xor %%edi, %%edi\n"
        "xor %%r8d, %%r8d\n xor %%r9d, %%r9d\n xor %%r10d, %%r10d\n xor %%r11d, %%r11d\n"
        "pxor %%xmm0, %%xmm0\n pxor %%xmm7, %%xmm7\n pxor %%xmm8, %%xmm8\n pxor %%xmm15, %%xmm15\n"
        : : : "rax", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11", "cc");
#endif
}
static void usr1_handler(int sig, void *info, void *uc) { usr1s++; }

/* The registers' values before and after the loop: rax is what a system call to be
 * restarted returns inside the kernel (-512), which mustn't be taken for one. */
unsigned long before[NREG], after[NREG], flags_after, saved_sp;
unsigned char xmm_before[16 * NXMM] __attribute__((aligned(16))), xmm_after[16 * NXMM] __attribute__((aligned(16)));
unsigned long red_after[4];
int until;
void busy_registers(void);
#ifdef __i386__
#define XMM(op) op(0) op(1) op(2) op(3) op(4) op(5) op(6) op(7)
#define LOADX(n) "movdqa xmm_before+16*" #n ", %xmm" #n "\n"
#define SAVEX(n) "movdqa %xmm" #n ", xmm_after+16*" #n "\n"
__asm__(".text\n.global busy_registers\nbusy_registers:\n"
    "pusha\n mov %esp, saved_sp\n" XMM(LOADX)
    "mov before, %eax\n mov before+4, %ebx\n mov before+8, %ecx\n mov before+12, %edx\n"
    "mov before+16, %esi\n mov before+20, %edi\n mov before+24, %ebp\n std\n"
    "1: push %eax\n mov alarms, %eax\n cmp until, %eax\n pop %eax\n jl 1b\n"
    "mov %eax, after\n mov %ebx, after+4\n mov %ecx, after+8\n mov %edx, after+12\n"
    "mov %esi, after+16\n mov %edi, after+20\n mov %ebp, after+24\n"
    "pushf\n pop flags_after\n cld\n" XMM(SAVEX)
    "mov saved_sp, %esp\n popa\n ret\n");
#else
#define XMM(op) op(0) op(1) op(2) op(3) op(4) op(5) op(6) op(7) op(8) op(9) op(10) op(11) op(12) op(13) op(14) op(15)
#define LOADX(n) "movdqa xmm_before+16*" #n "(%rip), %xmm" #n "\n"
#define SAVEX(n) "movdqa %xmm" #n ", xmm_after+16*" #n "(%rip)\n"
#define REGS(op) op(rax,0) op(rbx,1) op(rcx,2) op(rdx,3) op(rsi,4) op(rdi,5) op(rbp,6) op(r8,7) op(r9,8) \
    op(r10,9) op(r11,10) op(r12,11) op(r13,12) op(r14,13) op(r15,14)
#define LOADR(r, n) "mov before+8*" #n "(%rip), %" #r "\n"
#define SAVER(r, n) "mov %" #r ", after+8*" #n "(%rip)\n"
__asm__(".text\n.global busy_registers\nbusy_registers:\n"
    "push %rbx\n push %rbp\n push %r12\n push %r13\n push %r14\n push %r15\n"
    XMM(LOADX) REGS(LOADR)
    "movq $0x1234567, -8(%rsp)\n movq $0x89abcde, -128(%rsp)\n std\n"
    /* rax is lent to the comparison for one instruction pair, through the red zone. */
    "1: mov %rax, -16(%rsp)\n mov alarms(%rip), %eax\n cmp until(%rip), %eax\n mov -16(%rsp), %rax\n jl 1b\n"
    REGS(SAVER)
    "mov -8(%rsp), %rax\n mov %rax, red_after(%rip)\n mov -128(%rsp), %rax\n mov %rax, red_after+8(%rip)\n"
    "pushf\n popq flags_after(%rip)\n cld\n" XMM(SAVEX)
    "pop %r15\n pop %r14\n pop %r13\n pop %r12\n pop %rbp\n pop %rbx\n ret\n");
#endif

static void registers(void) {
    for (int i = 0; i < NREG; i++) before[i] = (unsigned long)0xa5c3f00d9e3779b9ULL * (i + 1);
    before[0] = -512L;
    for (int i = 0; i < 16 * NXMM; i++) xmm_before[i] = i * 7 + 1;
    alarms = 0; until = 400;
    every(1000);
    busy_registers();
    every(0);
    int regs = 1, xmm = 1;
    for (int i = 0; i < NREG; i++) if (after[i] != before[i]) regs = 0;
    for (int i = 0; i < 16 * NXMM; i++) if (xmm_after[i] != xmm_before[i]) xmm = 0;
    check(alarms >= 400, "a timer's handler runs in a busy loop, 400 times");
    check(regs, "every register is kept");
    check(xmm, "the SSE registers too");
    check(flags_after & 0x400 && !bad_entry, "the direction flag is kept, but clear in the handler");
#ifndef __i386__
    check(red_after[0] == 0x1234567 && red_after[1] == 0x89abcde, "and the red zone");
#endif
}

static void from_another_process(void) {
    long me = syscall6(SYS_getpid, 0, 0, 0, 0, 0, 0);
    usr1s = 0;
    long child = syscall6(SYS_fork, 0, 0, 0, 0, 0, 0);
    if (child == 0) {
        long ts[2] = { 0, 20000000 };
        for (int i = 0; i < 5; i++) {
            syscall6(SYS_nanosleep, (long)ts, 0, 0, 0, 0, 0);
            syscall6(SYS_kill, me, USR1, 0, 0, 0, 0);
        }
        syscall6(SYS_exit, 0, 0, 0, 0, 0, 0);
    }
    while (usr1s < 5) ;
    check(1, "signals from another process");
    syscall6(SYS_wait4, child, 0, 0, 0, 0, 0);
}

extern char stuck_out[];
static void move_on(int sig, void *info, void *uc) { UC_IP(uc) = (unsigned long)stuck_out; }
static void moved_by_the_handler(void) {
    on(ALRM, move_on);
    every(5000);
    __asm__ volatile("1: jmp 1b\n.global stuck_out\nstuck_out:\n" : : : "memory");
    every(0);
    on(ALRM, alarm_handler);
    check(1, "a handler moves the program out of an endless loop");
}

static void blocked(void) {
    long me = syscall6(SYS_getpid, 0, 0, 0, 0, 0, 0);
    usr1s = 0; alarms = 0;
    mask(0, USR1);
    syscall6(SYS_kill, me, USR1, 0, 0, 0, 0);
    every(1000);
    while (alarms < 30) ;
    every(0);
    check(usr1s == 0, "a blocked signal waits while others are handled");
    mask(1, USR1);
    check(usr1s == 1, "until it is unblocked");
}

volatile int inside;
static void busy_handler(int sig, void *info, void *uc) {
    int start = alarms;
    while (alarms < start + 10) ;
    inside = 1;
}
static void nested(void) {
    long me = syscall6(SYS_getpid, 0, 0, 0, 0, 0, 0);
    on(USR1, busy_handler);
    every(1000);
    syscall6(SYS_kill, me, USR1, 0, 0, 0, 0);
    while (!inside) ;
    every(0);
    on(USR1, usr1_handler);
    check(inside, "a busy handler is interrupted too");
}

static void faulting(void) {
    enum { PAGES = 4096 };
    int ok = 1;
    alarms = 0;
    every(500);
    for (int round = 0; round < 1000 && (round < 4 || alarms < 20); round++) {
        long p = syscall6(SYS_mmap, 0, PAGES * 4096L, 3, 0x22, -1, 0);
        for (long i = 0; i < PAGES; i++) *(volatile long *)(p + i * 4096) = i ^ round;
        for (long i = 0; i < PAGES; i++) if (*(volatile long *)(p + i * 4096) != (i ^ round)) ok = 0;
        syscall6(SYS_munmap, p, PAGES * 4096L, 0, 0, 0, 0);
    }
    every(0);
    check(ok && alarms >= 20, "among page faults");
}

/* A timer due again before its handler is done must leave the program some time. */
static void starving(void) {
    alarms = 0;
    every(1);
    for (volatile long i = 0; i < 3000000; i++) ;
    every(0);
    check(alarms > 0, "the program gets on in spite of a 1 us timer");
}

/* No stack for the frame: the program dies, and only it. */
static void without_a_stack(void) {
    int st = 0;
    long child = syscall6(SYS_fork, 0, 0, 0, 0, 0, 0);
    if (child == 0) {
        every(2000);
#ifdef __i386__
        __asm__ volatile("mov $8, %esp\n1: jmp 1b");
#else
        __asm__ volatile("mov $8, %rsp\n1: jmp 1b");
#endif
    }
    syscall6(SYS_wait4, child, (long)&st, 0, 0, 0, 0);
    check((st & 0x7f) == 11, "without a stack to run on, SIGSEGV");
}

int main(void) {
    on(ALRM, alarm_handler);
    on(USR1, usr1_handler);
    registers();
    from_another_process();
    moved_by_the_handler();
    blocked();
    nested();
    faulting();
    starving();
    without_a_stack();
    if (!failed) print("busysig ok\n");
    return failed;
}
