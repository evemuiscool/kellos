/* A C program built against the Kellos libc (tools/build-kellos-libc.sh) with its
 * kellos-gcc wrapper, by tools/build-dynamic.sh: kclibtest (dynamic, interpreter
 * /lib/ld-kellos-x86_64.so.1) and kclibtest-static. Nothing in it is Kellos-specific:
 * the Kellos libc's start files brand it, so it runs with the Kellos personality
 * (tests/kellos_libc.rs). Checks plain libc work under that personality: stdio and
 * file I/O, raw syscall(), fork, POSIX threads, and (dynamic build) dlopen of
 * kplugin.so, a library also built against the Kellos libc.
 *
 *   kclibtest [exec <path> [args...]]   ... then execve the path */
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#ifndef KCLIB_STATIC
#include <dlfcn.h>
#endif

static const char *self = "kclibtest";
static int failures;

#define CHECK(c) do { if (!(c)) { printf("%s FAIL %s:%d: %s (errno %d)\n", self, __FILE__, __LINE__, #c, errno); failures++; } } while (0)

/* This process's personality, from /proc/self/status (`Abi:` line). */
static void abi(char *out, size_t n) {
    char line[256];
    snprintf(out, n, "<none>");
    FILE *f = fopen("/proc/self/status", "r");
    if (!f) return;
    while (fgets(line, sizeof line, f))
        if (sscanf(line, "Abi: %63s", out) == 1) break;
    fclose(f);
}

/* Which dynamic linker is mapped, from /proc/self/maps. */
static const char *interp(void) {
    static char found[128];
    char line[512];
    snprintf(found, sizeof found, "none");
    FILE *f = fopen("/proc/self/maps", "r");
    if (!f) return found;
    while (fgets(line, sizeof line, f)) {
        char *p = strstr(line, "/lib/ld-");
        if (p) { p[strcspn(p, "\n")] = 0; snprintf(found, sizeof found, "%s", p); break; }
    }
    fclose(f);
    return found;
}

static void file_io(void) {
    char path[64], buf[64];
    snprintf(path, sizeof path, "/tmp/kclibtest.%d", (int)getpid());
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    CHECK(fd >= 0);
    const char msg[] = "kellos libc file data\n";
    CHECK(write(fd, msg, sizeof msg - 1) == (ssize_t)(sizeof msg - 1));
    CHECK(lseek(fd, 0, SEEK_SET) == 0);
    memset(buf, 0, sizeof buf);
    CHECK(read(fd, buf, sizeof buf) == (ssize_t)(sizeof msg - 1));
    CHECK(strcmp(buf, msg) == 0);
    struct stat st;
    CHECK(fstat(fd, &st) == 0 && st.st_size == (off_t)(sizeof msg - 1));
    close(fd);
    FILE *f = fopen(path, "a+");
    CHECK(f != NULL);
    if (f) {
        fprintf(f, "line %d\n", 2);
        rewind(f);
        int lines = 0;
        while (fgets(buf, sizeof buf, f)) lines++;
        CHECK(lines == 2);
        fclose(f);
    }
    CHECK(unlink(path) == 0);
    CHECK(access(path, F_OK) != 0 && errno == ENOENT);
    printf("%s file io ok\n", self);
}

#define NTHREADS 4
#define ITERS 10000
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static long counter;
static __thread int tls_id;

static void *worker(void *arg) {
    tls_id = (int)(long)arg;
    for (int i = 0; i < ITERS; i++) {
        pthread_mutex_lock(&lock);
        counter++;
        pthread_mutex_unlock(&lock);
    }
    char a[64];
    abi(a, sizeof a);
    /* A thread is the same process: same personality. */
    return (void *)(long)(tls_id * 1000 + (strcmp(a, "kellos") == 0));
}

static void threads(void) {
    pthread_t t[NTHREADS];
    for (long i = 0; i < NTHREADS; i++) CHECK(pthread_create(&t[i], NULL, worker, (void *)(i + 1)) == 0);
    int kellos = 0;
    for (long i = 0; i < NTHREADS; i++) {
        void *r;
        CHECK(pthread_join(t[i], &r) == 0);
        CHECK((long)r / 1000 == i + 1);
        kellos += (long)r % 1000;
    }
    CHECK(counter == (long)NTHREADS * ITERS);
    printf("%s threads ok: %d threads, counter %ld, %d saw abi=kellos\n", self, NTHREADS, counter, kellos);
}

#ifndef KCLIB_STATIC
static void plugin(void) {
    void *h = dlopen("/usr/lib/kplugin.so", RTLD_NOW);
    if (!h) { printf("%s dlopen failed: %s\n", self, dlerror()); failures++; return; }
    int (*compute)(int) = (int (*)(int))dlsym(h, "kplugin_compute");
    const char *(*name)(void) = (const char *(*)(void))dlsym(h, "kplugin_libc");
    CHECK(compute && name);
    if (compute && name) {
        int first = compute(6), second = compute(6);  /* its dynamic TLS counter moves */
        printf("%s dlopen ok: kplugin_compute(6)=%d,%d, built for %s\n", self, first, second, name());
    }
    CHECK(dlclose(h) == 0);
}
#endif

/* timer_create(SIGEV_THREAD) (the libc's thread sits in sigwaitinfo), sigwait. */
static sem_t ticks;
static void tick(union sigval v) { if (v.sival_int == 1234) sem_post(&ticks); }
static void timers(void) {
    struct sigevent e = { .sigev_notify = SIGEV_THREAD, .sigev_notify_function = tick, .sigev_value.sival_int = 1234 };
    struct itimerspec s = { { 0, 10000000 }, { 0, 10000000 } }, cur;
    timer_t t;
    sem_init(&ticks, 0, 0);
    int ok = timer_create(CLOCK_MONOTONIC, &e, &t) == 0;
    CHECK(ok);
    if (!ok) return;
    CHECK(timer_settime(t, 0, &s, NULL) == 0);
    for (int i = 0; i < 5; i++) {
        struct timespec end;
        clock_gettime(CLOCK_REALTIME, &end); end.tv_sec += 5;
        CHECK(sem_timedwait(&ticks, &end) == 0);
    }
    CHECK(timer_gettime(t, &cur) == 0 && cur.it_interval.tv_nsec == 10000000);
    CHECK(timer_delete(t) == 0);
    sigset_t set;
    int sig = 0;
    sigemptyset(&set); sigaddset(&set, SIGTERM);
    CHECK(pthread_sigmask(SIG_BLOCK, &set, NULL) == 0);
    kill(getpid(), SIGTERM);
    CHECK(sigwait(&set, &sig) == 0 && sig == SIGTERM);
    printf("%s timers ok\n", self);
}

int main(int argc, char **argv) {
#ifdef KCLIB_STATIC
    self = "kclibtest-static";
#endif
    char a[64];
    abi(a, sizeof a);
    printf("%s self abi=%s interp=%s\n", self, a, interp());
    fflush(stdout);
    if (argc > 2 && !strcmp(argv[1], "exec")) {
        execv(argv[2], argv + 2);
        printf("%s execve failed: %d\n", self, errno);
        return 1;
    }
    CHECK(syscall(SYS_getpid) == getpid());
    file_io();
    threads();
    timers();
#ifndef KCLIB_STATIC
    plugin();
#endif
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        abi(a, sizeof a);
        printf("%s child abi=%s\n", self, a);
        fflush(stdout);
        _exit(0);
    }
    int st;
    CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    printf("%s %s\n", self, failures ? "FAILED" : "all ok");
    return failures != 0;
}
