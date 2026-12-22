/* POSIX threads on kellos: built with musl (tools/build-dynamic.sh -> /usr/bin/threadtest,
 * which creates threads with clone) and with glibc (tools/install-glibc.sh ->
 * /disk/bin/gthreads, which uses clone3). `threadtest NAME` runs one case and prints
 * "ok NAME" or "FAIL NAME: why"; `threadtest all` runs the ones that end normally. */
#define _GNU_SOURCE
#include <sys/stat.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <spawn.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

static int failed;
#define CHECK(c, ...) do { if (!(c)) { printf("FAIL %s: ", cur); printf(__VA_ARGS__); printf(" (line %d)\n", __LINE__); fflush(stdout); failed = 1; return; } } while (0)
static const char *cur = "";

static pid_t gettid_(void) { return (pid_t)syscall(SYS_gettid); }
static void sleep_ms(long ms) { struct timespec t = { ms / 1000, (ms % 1000) * 1000000 }; while (nanosleep(&t, &t) && errno == EINTR) {} }
static long now_ms(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static void ok(void) { printf("ok %s\n", cur); fflush(stdout); }
/* The "Threads:" count from /proc/self/status (-1 if missing). */
static int status_threads(void) {
    static char buf[8192];
    int fd = open("/proc/self/status", O_RDONLY), n = 0, r;
    if (fd < 0) return -1;
    while (n < (int)sizeof buf - 1 && (r = read(fd, buf + n, sizeof buf - 1 - n)) > 0) n += r;
    close(fd);
    buf[n] = 0;
    char *l = strstr(buf, "Threads:");
    return l ? atoi(l + 8) : -1;
}

/* ---- basic: create/join, a mutex-protected counter, pids and tids ---- */
#define NT 8
#define ITERS 20000
static pthread_mutex_t mtx = PTHREAD_MUTEX_INITIALIZER;
static long counter;
static pid_t tids[NT], pids[NT];
static void *basic_worker(void *arg) {
    long i = (long)arg;
    tids[i] = gettid_();
    pids[i] = getpid();
    for (int k = 0; k < ITERS; k++) { pthread_mutex_lock(&mtx); counter++; pthread_mutex_unlock(&mtx); }
    return (void *)(i * 10);
}
static void t_basic(void) {
    pthread_t th[NT];
    counter = 0;
    for (long i = 0; i < NT; i++) CHECK(pthread_create(&th[i], 0, basic_worker, (void *)i) == 0, "create %ld", i);
    for (long i = 0; i < NT; i++) { void *r; CHECK(pthread_join(th[i], &r) == 0, "join"); CHECK((long)r == i * 10, "retval %ld", (long)r); }
    CHECK(counter == (long)NT * ITERS, "counter %ld", counter);
    for (int i = 0; i < NT; i++) {
        CHECK(pids[i] == getpid(), "thread getpid %d != %d", pids[i], getpid());
        CHECK(tids[i] != getpid() && tids[i] > 0, "tid %d", tids[i]);
        for (int j = 0; j < i; j++) CHECK(tids[i] != tids[j], "tids equal");
    }
    CHECK(gettid_() == getpid(), "main tid %d pid %d", gettid_(), getpid());
    ok();
}

/* ---- tls: __thread variables are per thread ---- */
static __thread long tls_var = 5;
static void *tls_worker(void *arg) {
    long i = (long)arg;
    if (tls_var != 5) return (void *)1;
    tls_var = i;
    for (int k = 0; k < 50; k++) { sched_yield(); if (tls_var != i) return (void *)2; }
    return 0;
}
static void t_tls(void) {
    pthread_t th[NT];
    tls_var = 99;
    for (long i = 0; i < NT; i++) pthread_create(&th[i], 0, tls_worker, (void *)(i + 100));
    for (int i = 0; i < NT; i++) { void *r; pthread_join(th[i], &r); CHECK(r == 0, "thread %d tls broken (%ld)", i, (long)r); }
    CHECK(tls_var == 99, "main tls %ld", tls_var);
    ok();
}

/* ---- condvar: bounded producer/consumer ---- */
static pthread_cond_t notfull = PTHREAD_COND_INITIALIZER, notempty = PTHREAD_COND_INITIALIZER;
static int q[16], qh, qt, qn;
#define ITEMS 20000
static void *producer(void *a) {
    for (int i = 1; i <= ITEMS; i++) {
        pthread_mutex_lock(&mtx);
        while (qn == 16) pthread_cond_wait(&notfull, &mtx);
        q[qt] = i; qt = (qt + 1) % 16; qn++;
        pthread_cond_signal(&notempty);
        pthread_mutex_unlock(&mtx);
    }
    return 0;
}
static void *consumer(void *a) {
    long sum = 0;
    for (int i = 1; i <= ITEMS / 2; i++) {
        pthread_mutex_lock(&mtx);
        while (qn == 0) pthread_cond_wait(&notempty, &mtx);
        sum += q[qh]; qh = (qh + 1) % 16; qn--;
        pthread_cond_signal(&notfull);
        pthread_mutex_unlock(&mtx);
    }
    return (void *)sum;
}
static void t_condvar(void) {
    pthread_t p, c1, c2;
    qh = qt = qn = 0;
    pthread_create(&c1, 0, consumer, 0);
    pthread_create(&c2, 0, consumer, 0);
    pthread_create(&p, 0, producer, 0);
    void *s1, *s2;
    pthread_join(p, 0); pthread_join(c1, &s1); pthread_join(c2, &s2);
    long want = (long)ITEMS * (ITEMS + 1) / 2;
    CHECK((long)s1 + (long)s2 == want, "sum %ld want %ld", (long)s1 + (long)s2, want);
    ok();
}

/* ---- barrier + broadcast ---- */
static pthread_barrier_t bar;
static atomic_int phase_count[4];
static void *barrier_worker(void *a) {
    for (int r = 0; r < 50; r++) {
        atomic_fetch_add(&phase_count[r % 4], 1);
        pthread_barrier_wait(&bar);
    }
    return 0;
}
static void t_barrier(void) {
    pthread_t th[4];
    pthread_barrier_init(&bar, 0, 4);
    for (int i = 0; i < 4; i++) pthread_create(&th[i], 0, barrier_worker, 0);
    for (int i = 0; i < 4; i++) pthread_join(th[i], 0);
    int total = 0;
    for (int i = 0; i < 4; i++) total += phase_count[i];
    CHECK(total == 200, "barrier total %d", total);
    ok();
}

/* ---- detached threads and many create/join cycles ---- */
static atomic_int detached_done;
static void *detached_worker(void *a) { atomic_fetch_add(&detached_done, 1); return 0; }
static void *nop(void *a) { return a; }
static void t_many(void) {
    pthread_attr_t at;
    pthread_attr_init(&at);
    pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
    for (int i = 0; i < 32; i++) { pthread_t t; CHECK(pthread_create(&t, &at, detached_worker, 0) == 0, "detached create"); }
    long t0 = now_ms();
    while (atomic_load(&detached_done) < 32 && now_ms() - t0 < 5000) sched_yield();
    CHECK(atomic_load(&detached_done) == 32, "detached done %d", atomic_load(&detached_done));
    for (int round = 0; round < 50; round++) {
        pthread_t th[8];
        for (long i = 0; i < 8; i++) CHECK(pthread_create(&th[i], 0, nop, (void *)i) == 0, "create round %d", round);
        for (long i = 0; i < 8; i++) { void *r; pthread_join(th[i], &r); CHECK((long)r == i, "nop ret"); }
    }
    ok();
}

/* ---- signals: pthread_kill hits that thread; kill() hits a thread not blocking it ---- */
static volatile pid_t handler_tid;
static void on_usr(int sig) { handler_tid = gettid_(); }
static atomic_int ready;
static volatile pid_t worker_tid;
static void *sig_worker(void *a) {
    worker_tid = gettid_();
    sigset_t s; sigemptyset(&s);
    atomic_store(&ready, 1);
    long t0 = now_ms();
    while (!handler_tid && now_ms() - t0 < 3000) sched_yield();
    return 0;
}
static void t_signal_thread(void) {
    struct sigaction sa = { 0 };
    sa.sa_handler = on_usr;
    sigaction(SIGUSR1, &sa, 0);
    handler_tid = 0; atomic_store(&ready, 0);
    pthread_t t;
    pthread_create(&t, 0, sig_worker, 0);
    while (!atomic_load(&ready)) sched_yield();
    CHECK(pthread_kill(t, SIGUSR1) == 0, "pthread_kill");
    pthread_join(t, 0);
    CHECK(handler_tid == worker_tid, "handler ran in %d, worker is %d", handler_tid, worker_tid);
    ok();
}
static void *paused_worker(void *a) {
    sigset_t s; sigemptyset(&s); sigaddset(&s, SIGUSR2);
    pthread_sigmask(SIG_UNBLOCK, &s, 0);
    worker_tid = gettid_();
    atomic_store(&ready, 1);
    pause(); /* the process-directed SIGUSR2 must come here */
    return 0;
}
static void t_signal_process(void) {
    struct sigaction sa = { 0 };
    sa.sa_handler = on_usr;
    sigaction(SIGUSR2, &sa, 0);
    sigset_t s; sigemptyset(&s); sigaddset(&s, SIGUSR2);
    pthread_sigmask(SIG_BLOCK, &s, 0); /* main and (inherited) the worker block it... */
    handler_tid = 0; atomic_store(&ready, 0);
    pthread_t t;
    pthread_create(&t, 0, paused_worker, 0); /* ...which unblocks it */
    while (!atomic_load(&ready)) sched_yield();
    sleep_ms(20);
    kill(getpid(), SIGUSR2);
    pthread_join(t, 0);
    pthread_sigmask(SIG_UNBLOCK, &s, 0);
    CHECK(handler_tid == worker_tid, "SIGUSR2 handled in %d, worker is %d", handler_tid, worker_tid);
    ok();
}

/* ---- shared descriptor table ---- */
static int pfd[2];
static void *fd_worker(void *a) {
    if (pipe(pfd)) return (void *)1;
    if (write(pfd[1], "hey", 3) != 3) return (void *)2;
    return 0;
}
static void *fd_closer(void *a) { close(pfd[0]); return 0; }
static void t_fds(void) {
    pthread_t t;
    void *r;
    pthread_create(&t, 0, fd_worker, 0);
    pthread_join(t, &r);
    CHECK(r == 0, "worker pipe %ld", (long)r);
    char b[4] = { 0 };
    CHECK(read(pfd[0], b, 3) == 3 && !memcmp(b, "hey", 3), "main read the thread's pipe");
    pthread_create(&t, 0, fd_closer, 0);
    pthread_join(t, 0);
    CHECK(read(pfd[0], b, 1) == -1 && errno == EBADF, "closed by the thread: errno %d", errno);
    close(pfd[1]);
    /* chdir is shared too */
    pthread_create(&t, 0, (void *(*)(void *))chdir, "/proc");
    pthread_join(t, 0);
    char cwd[64];
    CHECK(getcwd(cwd, sizeof cwd) && !strcmp(cwd, "/proc"), "cwd %s", cwd);
    chdir("/");
    ok();
}

/* ---- /proc/self/task and Threads: ---- */
static atomic_int stop_flag;
static void *idle_worker(void *a) { while (!atomic_load(&stop_flag)) sleep_ms(5); return 0; }
static void t_proc(void) {
    pthread_t th[3];
    atomic_store(&stop_flag, 0);
    for (int i = 0; i < 3; i++) pthread_create(&th[i], 0, idle_worker, 0);
    int n = 0;
    DIR *d = opendir("/proc/self/task");
    CHECK(d, "opendir /proc/self/task");
    struct dirent *e;
    while ((e = readdir(d))) if (e->d_name[0] != '.') n++;
    closedir(d);
    int st = status_threads();
    struct stat sb = { 0 };
    int sr = fstatat(AT_FDCWD, "/proc/self/task/", &sb, 0);
    atomic_store(&stop_flag, 1);
    for (int i = 0; i < 3; i++) pthread_join(th[i], 0);
    CHECK(n == 4, "task entries %d", n);
    CHECK(st == 4, "status says %d threads", st);
    CHECK(sr == 0 && sb.st_nlink == 6, "/proc/self/task has %d links", (int)sb.st_nlink);
    ok();
}

/* ---- robust mutexes: the owner dies holding it ---- */
static pthread_mutex_t rm;
static void *robust_owner(void *a) { pthread_mutex_lock(&rm); return 0; /* exits holding it */ }
static void t_robust(void) {
    pthread_mutexattr_t ma;
    pthread_mutexattr_init(&ma);
    pthread_mutexattr_setrobust(&ma, PTHREAD_MUTEX_ROBUST);
    pthread_mutex_init(&rm, &ma);
    pthread_t t;
    pthread_create(&t, 0, robust_owner, 0);
    pthread_join(t, 0);
    int r = pthread_mutex_lock(&rm);
    CHECK(r == EOWNERDEAD, "lock returned %d, want EOWNERDEAD", r);
    pthread_mutex_consistent(&rm);
    pthread_mutex_unlock(&rm);
    CHECK(pthread_mutex_lock(&rm) == 0, "relock");
    pthread_mutex_unlock(&rm);
    ok();
}

/* ---- priority-inheritance mutexes (FUTEX_LOCK_PI / UNLOCK_PI) ---- */
static pthread_mutex_t pim;
static long pi_counter;
static atomic_int pi_holding;
static void *pi_worker(void *a) {
    for (int i = 0; i < 2000; i++) {
        pthread_mutex_lock(&pim);
        long v = pi_counter;
        if (i % 500 == 0) sched_yield(); /* let the others pile up in the kernel */
        pi_counter = v + 1;
        pthread_mutex_unlock(&pim);
    }
    return 0;
}
static void *pi_holder(void *a) {
    pthread_mutex_lock(&pim);
    atomic_store(&pi_holding, 1);
    sleep_ms(150);
    pthread_mutex_unlock(&pim);
    return 0;
}
static void *pi_robust_owner(void *a) { pthread_mutex_lock(&pim); return 0; /* exits holding it */ }
static void t_pi(void) {
    pthread_mutexattr_t ma;
    pthread_mutexattr_init(&ma);
    CHECK(pthread_mutexattr_setprotocol(&ma, PTHREAD_PRIO_INHERIT) == 0, "setprotocol");
    int r = pthread_mutex_init(&pim, &ma);
    CHECK(r == 0, "PI mutex init returned %d (no PI futexes?)", r);
    /* Contention: the count is exact. */
    pthread_t t[4];
    for (int i = 0; i < 4; i++) pthread_create(&t[i], 0, pi_worker, 0);
    for (int i = 0; i < 4; i++) pthread_join(t[i], 0);
    CHECK(pi_counter == 8000, "counter %ld, want 8000", pi_counter);
    /* Held by another thread: trylock is EBUSY, a timed lock times out, a plain lock
     * sleeps in the kernel until the owner unlocks. */
    pthread_t h;
    atomic_store(&pi_holding, 0);
    pthread_create(&h, 0, pi_holder, 0);
    while (!atomic_load(&pi_holding)) sched_yield();
    r = pthread_mutex_trylock(&pim);
    CHECK(r == EBUSY, "trylock returned %d, want EBUSY", r);
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    ts.tv_nsec += 30 * 1000000;
    if (ts.tv_nsec >= 1000000000) { ts.tv_sec++; ts.tv_nsec -= 1000000000; }
    r = pthread_mutex_timedlock(&pim, &ts);
    CHECK(r == ETIMEDOUT, "timedlock returned %d, want ETIMEDOUT", r);
    long t0 = now_ms();
    CHECK(pthread_mutex_lock(&pim) == 0, "lock");
    CHECK(now_ms() - t0 >= 50, "lock returned before the owner unlocked");
    pthread_mutex_unlock(&pim);
    pthread_join(h, 0);
    pthread_mutex_destroy(&pim);
    /* Robust + PI: the owner dies holding it. */
    pthread_mutexattr_setrobust(&ma, PTHREAD_MUTEX_ROBUST);
    CHECK(pthread_mutex_init(&pim, &ma) == 0, "robust PI init");
    pthread_create(&h, 0, pi_robust_owner, 0);
    pthread_join(h, 0);
    r = pthread_mutex_lock(&pim);
    CHECK(r == EOWNERDEAD, "robust PI lock returned %d, want EOWNERDEAD", r);
    pthread_mutex_consistent(&pim);
    pthread_mutex_unlock(&pim);
    CHECK(pthread_mutex_lock(&pim) == 0, "robust PI relock");
    pthread_mutex_unlock(&pim);
    ok();
}

/* ---- TLB shootdown: another CPU must stop seeing a page we replaced ---- */
static volatile int *page;
static atomic_int seen;
static void *tlb_reader(void *a) {
    long t0 = now_ms();
    while (now_ms() - t0 < 3000) {
        int v = *page;
        if (v == 1 && atomic_load(&seen) == 0) atomic_store(&seen, 1);
        if (v == 2) { atomic_store(&seen, 2); return 0; }
    }
    return (void *)1;
}
static void t_tlb(void) {
    page = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    *page = 1;
    atomic_store(&seen, 0);
    pthread_t t;
    pthread_create(&t, 0, tlb_reader, 0);
    while (atomic_load(&seen) == 0) sched_yield();
    /* Replace the page under the spinning reader: the old one must vanish from its TLB. */
    void *p2 = mmap((void *)page, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    CHECK(p2 == (void *)page, "mmap fixed");
    *page = 2;
    void *r;
    pthread_join(t, &r);
    CHECK(r == 0 && atomic_load(&seen) == 2, "reader never saw the new page");
    munmap((void *)page, 4096);
    ok();
}

/* ---- fork from a threaded process: the child has one thread ---- */
static void *fork_worker(void *a) {
    pid_t c = fork();
    if (c == 0) {
        int n = status_threads();
        /* and the child can make threads of its own */
        pthread_t t;
        void *r;
        if (pthread_create(&t, 0, nop, (void *)7) || pthread_join(t, &r) || (long)r != 7) _exit(5);
        _exit(n == 1 ? 3 : 4);
    }
    int st;
    if (waitpid(c, &st, 0) != c) return (void *)1;
    return (void *)(long)(WIFEXITED(st) ? WEXITSTATUS(st) : 100);
}
static void t_fork(void) {
    atomic_store(&stop_flag, 0);
    pthread_t idle, t;
    pthread_create(&idle, 0, idle_worker, 0);
    pthread_create(&t, 0, fork_worker, 0);
    void *r;
    pthread_join(t, &r);
    atomic_store(&stop_flag, 1);
    pthread_join(idle, 0);
    CHECK((long)r == 3, "child status %ld", (long)r);
    ok();
}

/* ---- job control: SIGSTOP stops every thread ---- */
static volatile long *ctr;
static void *spinner(void *a) { long i = (long)a; for (;;) ctr[i]++; return 0; }
static void t_stop(void) {
    ctr = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    pid_t c = fork();
    if (c == 0) {
        pthread_t t[3];
        for (long i = 0; i < 3; i++) pthread_create(&t[i], 0, spinner, (void *)i);
        for (;;) ctr[3]++;
    }
    sleep_ms(100);
    kill(c, SIGSTOP);
    int st;
    CHECK(waitpid(c, &st, WUNTRACED) == c && WIFSTOPPED(st), "not stopped (%#x)", st);
    long a[4], b[4];
    sleep_ms(30);
    for (int i = 0; i < 4; i++) a[i] = ctr[i];
    sleep_ms(100);
    for (int i = 0; i < 4; i++) b[i] = ctr[i];
    kill(c, SIGCONT);
    sleep_ms(100);
    long moved = 0;
    for (int i = 0; i < 4; i++) moved += ctr[i] != b[i];
    kill(c, SIGKILL);
    CHECK(waitpid(c, &st, 0) == c && WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL, "status %#x", st);
    for (int i = 0; i < 4; i++) CHECK(a[i] == b[i], "thread %d ran while stopped", i);
    CHECK(moved == 4, "only %ld threads ran after SIGCONT", moved);
    ok();
}

/* ---- posix_spawn (CLONE_VM | CLONE_VFORK in both libcs) ---- */
static void t_spawn(void) {
    pid_t c;
    char *argv[] = { "sh", "-c", "exit 42", 0 };
    CHECK(posix_spawn(&c, "/bin/sh", 0, 0, argv, environ) == 0, "posix_spawn");
    int st;
    CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st) && WEXITSTATUS(st) == 42, "status %#x", st);
    char *bad[] = { "nope", 0 };
    int r = posix_spawn(&c, "/no/such/program", 0, 0, bad, environ);
    if (r == 0) { waitpid(c, &st, 0); CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 127, "bad spawn status %#x", st); }
    else CHECK(r == ENOENT, "posix_spawn of a missing program: %d", r);
    ok();
}

/* ---- cancellation of a thread blocked in a syscall ---- */
static void *cancel_target(void *a) { for (;;) sleep_ms(1000); return 0; }
static void t_cancel(void) {
    pthread_t t;
    pthread_create(&t, 0, cancel_target, 0);
    sleep_ms(30);
    CHECK(pthread_cancel(t) == 0, "pthread_cancel");
    void *r;
    pthread_join(t, &r);
    CHECK(r == PTHREAD_CANCELED, "join result %p", r);
    ok();
}

/* ---- unmap: a syscall copying to or from a buffer that another thread unmaps fails
 * with EFAULT (or returns short); the kernel must not fault ---- */
#define UBUF (1 << 20)
static _Atomic(char *) ubuf;
static atomic_int unmap_stop, unmap_bad;
static atomic_long unmap_calls, unmap_faults;
static void *unmap_copier(void *a) {
    int zero = open("/dev/zero", O_RDONLY), null = open("/dev/null", O_WRONLY);
    unsigned k = 0;
    while (!atomic_load(&unmap_stop)) {
        char *b = atomic_load(&ubuf);
        if (!b) continue;
        long r;
        switch (k++ % 3) {
        case 0: r = read(zero, b, UBUF); break;
        case 1: r = write(null, b, UBUF); break;
        default: r = syscall(SYS_getrandom, b, UBUF, 0); break;
        }
        atomic_fetch_add(&unmap_calls, 1);
        if (r < 0 && errno == EFAULT) atomic_fetch_add(&unmap_faults, 1);
        else if (r < 0) atomic_store(&unmap_bad, errno);
    }
    close(zero);
    close(null);
    return 0;
}
static void t_unmap(void) {
    atomic_store(&unmap_stop, 0);
    pthread_t t[2];
    for (int i = 0; i < 2; i++) pthread_create(&t[i], 0, unmap_copier, 0);
    long t0 = now_ms();
    unsigned spin = 1;
    while (now_ms() - t0 < 1500) {
        char *b = mmap(0, UBUF, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        CHECK(b != MAP_FAILED, "mmap");
        atomic_store(&ubuf, b);
        spin = spin * 1103515245 + 12345;
        if ((spin >> 16) % 4 == 0) sleep_ms(3); /* long enough for whole copies to finish */
        else for (volatile unsigned i = 0; i < (spin >> 16) % 20000; i++) {}
        atomic_store(&ubuf, (char *)0);
        munmap(b, UBUF);
    }
    atomic_store(&unmap_stop, 1);
    for (int i = 0; i < 2; i++) pthread_join(t[i], 0);
    printf("unmap: %ld calls, %ld EFAULT\n", atomic_load(&unmap_calls), atomic_load(&unmap_faults));
    CHECK(atomic_load(&unmap_bad) == 0, "errno %d (want EFAULT)", atomic_load(&unmap_bad));
    CHECK(atomic_load(&unmap_calls) > atomic_load(&unmap_faults), "no call succeeded");
    ok();
}

/* ---- cases that end the process (run on their own) ---- */
/* exit() from a thread ends every thread; the status is the exit code. */
static void *exiter(void *a) { sleep_ms(30); exit(7); }
static void t_exitgroup(void) {
    pthread_t t[3];
    for (int i = 0; i < 2; i++) pthread_create(&t[i], 0, cancel_target, 0);
    pthread_create(&t[2], 0, exiter, 0);
    for (;;) pause();
}
/* main returns via pthread_exit; the last thread ends the process (status 0). */
static void *last_one(void *a) { sleep_ms(100); printf("last thread done\n"); fflush(stdout); return 0; }
static void t_mainexit(void) {
    pthread_t t;
    pthread_create(&t, 0, last_one, 0);
    printf("main thread leaving\n"); fflush(stdout);
    pthread_exit(0);
}
/* A fault in one thread kills the process. */
static volatile int *volatile bad_ptr = (int *)8;
static void *faulter(void *a) { sleep_ms(30); *bad_ptr = 1; return 0; }
static void t_segv(void) {
    pthread_t t[2];
    pthread_create(&t[0], 0, cancel_target, 0);
    pthread_create(&t[1], 0, faulter, 0);
    for (;;) pause();
}
/* execve from a thread that isn't main: the process keeps its pid. */
static char self[256];
static void *execer(void *a) {
    char pid[32];
    snprintf(pid, sizeof pid, "%d", getpid());
    char *argv[] = { self, "exec-child", pid, 0 };
    execve(self, argv, environ);
    printf("FAIL exec: execve %d\n", errno);
    exit(1);
}
static void t_exec(void) {
    pthread_t t[2];
    pthread_create(&t[0], 0, cancel_target, 0);
    pthread_create(&t[1], 0, execer, 0);
    for (;;) pause();
}
static void t_exec_child(const char *want) {
    cur = "exec";
    CHECK(getpid() == atoi(want), "pid %d after exec, was %s", getpid(), want);
    CHECK(gettid_() == getpid(), "tid %d pid %d", gettid_(), getpid());
    int n = status_threads();
    CHECK(n == 1, "threads after exec: %d", n);
    ok();
}

struct { const char *name; void (*fn)(void); int in_all; } cases[] = {
    { "basic", t_basic, 1 }, { "tls", t_tls, 1 }, { "condvar", t_condvar, 1 }, { "barrier", t_barrier, 1 },
    { "many", t_many, 1 }, { "signal_thread", t_signal_thread, 1 }, { "signal_process", t_signal_process, 1 },
    { "fds", t_fds, 1 }, { "proc", t_proc, 1 }, { "robust", t_robust, 1 }, { "pi", t_pi, 1 }, { "tlb", t_tlb, 1 },
    { "fork", t_fork, 1 }, { "stop", t_stop, 1 }, { "spawn", t_spawn, 1 }, { "cancel", t_cancel, 1 }, { "unmap", t_unmap, 1 },
    { "exitgroup", t_exitgroup, 0 }, { "mainexit", t_mainexit, 0 }, { "segv", t_segv, 0 }, { "exec", t_exec, 0 },
};

int main(int argc, char **argv) {
    ssize_t n = readlink("/proc/self/exe", self, sizeof self - 1);
    if (n > 0) self[n] = 0;
    if (argc > 2 && !strcmp(argv[1], "exec-child")) { t_exec_child(argv[2]); return failed; }
    const char *want = argc > 1 ? argv[1] : "all";
    int ran = 0;
    for (unsigned i = 0; i < sizeof cases / sizeof cases[0]; i++) {
        if (strcmp(want, cases[i].name) && !(cases[i].in_all && !strcmp(want, "all"))) continue;
        cur = cases[i].name;
        cases[i].fn();
        ran++;
    }
    if (!ran) { printf("unknown case %s\n", want); return 2; }
    if (!strcmp(want, "all")) printf(failed ? "threadtest: FAILED\n" : "threadtest: all ok\n");
    return failed;
}
