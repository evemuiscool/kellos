/* Blocking calls and signals: EINTR without SA_RESTART, transparent restart with it,
 * transparent restart across a stop/continue, and a lost-wakeup stress through pipes. */
#include "sys.h"

__asm__(".text\n.global restore_rt\nrestore_rt:\n mov $15, %eax\n syscall\n");
void restore_rt(void);
struct ksigaction { void (*handler)(int); unsigned long flags; void (*restorer)(void); unsigned long mask; };
#define SA_RESTORER 0x04000000
#define SA_RESTART 0x10000000

static volatile int alarms;
static void on_alarm(int sig) { alarms++; }
static void handle(int sig, unsigned long flags) {
    struct ksigaction a = { on_alarm, SA_RESTORER | flags, restore_rt, 0 };
    syscall6(13, sig, (long)&a, 0, 8, 0, 0);
}
static void sleep_ms(long ms) { struct timespec t = { ms / 1000, (ms % 1000) * 1000000 }; nanosleep(&t); }
static void itimer_ms(long ms) { long v[4] = { 0, 0, ms / 1000, (ms % 1000) * 1000 }; syscall3(38, 0, v, 0); }

static long now_ms(void) { struct timespec t; clock_gettime(1, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static long t_last;
static void lap(const char *what) { long t = now_ms(); print("  ["); print(what); print(": "); print_num(t - t_last); print(" ms]\n"); t_last = t; }

static int fails;
static void check(const char *what, int ok) {
    print(ok ? "ok   " : "FAIL "); print(what); print("\n");
    if (!ok) fails++;
}

/* A child that writes `c` into fd after `ms`. */
static long writer_after(int fd, long ms, char c) {
    long pid = fork();
    if (pid == 0) { sleep_ms(ms); write(fd, &c, 1); exit(0); }
    return pid;
}

int main(int argc, char **argv) {
    long iters = argc > 1 ? parse_num(argv[1]) : 20000;
    int p[2]; char c = 0; long r; int st;

    t_last = now_ms();
    /* 1. No SA_RESTART: the read fails with EINTR after the handler. */
    handle(14, 0);
    pipe(p);
    itimer_ms(50);
    r = read(p[0], &c, 1);
    check("read interrupted by a handler without SA_RESTART: EINTR", r == -4 && alarms == 1);
    close(p[0]); close(p[1]);

    /* 2. SA_RESTART: the handler runs and the read carries on until data arrives. */
    handle(14, SA_RESTART);
    pipe(p);
    long w = writer_after(p[1], 250, 'x');
    itimer_ms(50);
    r = read(p[0], &c, 1);
    check("read with SA_RESTART restarts transparently after the handler", r == 1 && c == 'x' && alarms == 2);
    wait4(w, &st, 0, 0);

    /* 3. wait4 with SA_RESTART across a handler. */
    w = fork();
    if (w == 0) { sleep_ms(200); exit(3); }
    itimer_ms(50);
    r = wait4(w, &st, 0, 0);
    check("wait4 with SA_RESTART restarts after the handler", r == w && WEXITSTATUS(st) == 3 && alarms == 3);

    /* 4. Stop + continue with no handler: the read restarts transparently. */
    long me = getpid();
    w = fork();
    if (w == 0) {
        sleep_ms(80); kill(me, 19 /* SIGSTOP */);
        sleep_ms(80); kill(me, 18 /* SIGCONT */);
        sleep_ms(80); c = 'y'; write(p[1], &c, 1);
        exit(0);
    }
    r = read(p[0], &c, 1);
    check("read across SIGSTOP/SIGCONT returns the data", r == 1 && c == 'y');
    wait4(w, &st, 0, 0);
    close(p[0]); close(p[1]);

    lap("signal cases");
    /* 5. Lost-wakeup stress: ping-pong, each side blocks on every round trip. */
    int a[2], b[2];
    pipe(a); pipe(b);
    w = fork();
    if (w == 0) {
        for (long i = 0; i < iters; i++) {
            if (read(a[0], &c, 1) != 1) exit(1);
            c++;
            if (write(b[1], &c, 1) != 1) exit(2);
        }
        exit(0);
    }
    int ok = 1;
    for (long i = 0; i < iters && ok; i++) {
        c = (char)i;
        write(a[1], &c, 1);
        ok = read(b[0], &c, 1) == 1 && c == (char)(i + 1);
    }
    wait4(w, &st, 0, 0);
    check("pipe ping-pong: every round trip completed", ok && WIFEXITED(st) && WEXITSTATUS(st) == 0);

    lap("ping-pong");
    /* 6. Producer/consumer streaming through a full pipe (writer and reader both block). */
    w = fork();
    if (w == 0) {
        char buf[7];
        unsigned long sent = 0;
        while (sent < 700000) {
            for (int k = 0; k < 7; k++) buf[k] = (char)(sent + k);
            write(a[1], buf, 7);
            sent += 7;
        }
        exit(0);
    }
    unsigned long got = 0; ok = 1;
    char in[13];
    while (got < 700000 && ok) {
        long n = read(a[0], in, sizeof in);
        if (n <= 0) { print("read returned "); print_num(n); print(" at "); print_num(got); print("\n"); ok = 0; break; }
        for (long k = 0; k < n; k++) if (in[k] != (char)(got + k)) { print("mismatch at "); print_num(got + k); print("\n"); ok = 0; break; }
        got += n;
    }
    wait4(w, &st, 0, 0);
    lap("stream");
    check("pipe producer/consumer: 700000 bytes in order", ok && got == 700000);

    print(fails ? "RESTART TESTS FAILED\n" : "all restart tests passed\n");
    return fails;
}
