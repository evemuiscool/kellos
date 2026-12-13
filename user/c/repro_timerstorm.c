/* Trinity regression (fuzz/bugs/trinity 56aa206f42, dc85aab650): a periodic timer with
 * a tiny interval re-armed itself from the timer softirq, already in the past, so the
 * softirq ran again at once, forever: the CPU never got back to user mode, its task
 * could not be killed and Trinity's run never ended. timerfd (1 ns period) and
 * ITIMER_REAL (1 us period) now re-arm only when read / when SIGALRM is dequeued, like
 * Linux. Passes if spinning children with such timers die promptly on SIGKILL, and a
 * periodic timerfd and itimer still count/deliver their expiries. */
#include "sys.h"

#define SYS_setitimer 38
#define SYS_timerfd_create 283
#define SYS_timerfd_settime 286
#define SYS_timerfd_gettime 287
#define SIGALRM 14
#define SA_RESTORER 0x04000000

__asm__(".text\n.global restore_rt\nrestore_rt:\n mov $15, %eax\n syscall\n");
void restore_rt(void);
struct ksigaction { void (*handler)(int); unsigned long flags; void (*restorer)(void); unsigned long mask; };

static volatile long alarms;
static void on_alarm(int sig) { (void)sig; alarms++; }
static void handle_alarm(void) {
    struct ksigaction a = { on_alarm, SA_RESTORER, restore_rt, 0 };
    syscall6(SYS_rt_sigaction, SIGALRM, (long)&a, 0, 8, 0, 0);
}

static long now_ms(void) { struct timespec t; clock_gettime(1, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static void sleep_ms(long ms) { struct timespec t = { ms / 1000, ms % 1000 * 1000000 }; nanosleep(&t); }

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("repro_timerstorm: FAIL "); print(what); print("\n"); fails++; }
}

static int tfd_periodic(long first_ns, long period_ns) {
    int fd = syscall3(SYS_timerfd_create, 1, 0, 0);
    long its[4] = { 0, period_ns, 0, first_ns };
    syscall6(SYS_timerfd_settime, fd, 0, (long)its, 0, 0, 0);
    return fd;
}

/* Fork children that arm the timer and spin in user mode (one per CPU, so CPU 0, which
 * runs the timers, gets one); SIGKILL them all after 200 ms. */
static void spinners_die(const char *what, int itimer) {
    long pids[4];
    for (int i = 0; i < 4; i++) {
        pids[i] = fork();
        if (pids[i] == 0) {
            if (itimer) {
                handle_alarm();
                long itv[4] = { 0, 1, 0, 1 };
                syscall3(SYS_setitimer, 0, itv, 0);
            } else {
                tfd_periodic(1, 1);
            }
            for (;;) __asm__ volatile("" ::: "memory");
        }
    }
    sleep_ms(200);
    long t0 = now_ms();
    for (int i = 0; i < 4; i++) kill(pids[i], 9);
    for (int i = 0; i < 4; i++) { int st; wait4(pids[i], &st, 0, 0); }
    long dt = now_ms() - t0;
    print("repro_timerstorm: "); print(what); print(" children killed in "); print_num(dt); print(" ms\n");
    check(what, dt < 2000);
}

int main(void) {
    /* A 10 ms periodic timerfd still counts every period, read or not. */
    int fd = tfd_periodic(10000000, 10000000);
    sleep_ms(105);
    unsigned long n = 0;
    check("timerfd read", read(fd, &n, 8) == 8);
    check("timerfd count", n >= 8 && n <= 30);
    long cur[4];
    check("timerfd gettime", syscall3(SYS_timerfd_gettime, fd, cur, 0) == 0 && cur[1] == 10000000 && cur[2] == 0 && cur[3] > 0 && cur[3] <= 10000000);
    sleep_ms(55);
    check("timerfd read 2", read(fd, &n, 8) == 8 && n >= 3 && n <= 15);
    close(fd);

    /* A 1 ns timerfd: reads still return quickly with big counts. */
    fd = tfd_periodic(1, 1);
    check("timerfd 1ns read", read(fd, &n, 8) == 8 && n >= 1);
    sleep_ms(20);
    check("timerfd 1ns count", read(fd, &n, 8) == 8 && n >= 1000000);
    close(fd);

    /* A 5 ms itimer delivers SIGALRM repeatedly. */
    handle_alarm();
    long itv[4] = { 0, 5000, 0, 5000 }, off[4] = { 0 };
    syscall3(SYS_setitimer, 0, itv, 0);
    long t0 = now_ms();
    while (now_ms() - t0 < 100) __asm__ volatile("" ::: "memory");
    syscall3(SYS_setitimer, 0, off, 0);
    print("repro_timerstorm: "); print_num(alarms); print(" alarms in 100 ms\n");
    check("itimer periodic", alarms >= 5 && alarms <= 30);

    spinners_die("timerfd 1ns", 0);
    spinners_die("itimer 1us", 1);

    if (fails) return 1;
    print("repro_timerstorm: ok\n");
    return 0;
}
