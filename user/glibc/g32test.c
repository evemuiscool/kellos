/* An ordinary i386 glibc program for tests/compat32.rs, built twice by
 * tools/install-glibc32.sh: g32test as old programs are (32-bit off_t and time_t) and
 * g32test-lfs with 64-bit ones, which take different system calls. Passes on Linux. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <poll.h>
#include <pthread.h>
#include <pwd.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/sysinfo.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <wchar.h>

static int checks, failures;
#define check(c) do { checks++; if (!(c)) { failures++; printf("g32test FAIL line %d: %s (errno %d)\n", __LINE__, #c, errno); } } while (0)

/* Something Kellos lacks for 64-bit programs too: said, but no failure. */
#define gap(c, what) do { if (!(c)) printf("g32test: not in this kernel: %s\n", what); } while (0)

static void files(const char *dir) {
    char path[256], path2[264], b[64] = "";
    snprintf(path, sizeof path, "%s/g32test.%d", dir, getpid());
    snprintf(path2, sizeof path2, "%s.2", path);
    FILE *f = fopen64(path, "w+"); /* O_LARGEFILE */
    check(f);
    if (!f) return;
    for (int i = 0; i < 2000; i++) fprintf(f, "line %d %.3f %lld\n", i, i / 8.0, (long long)i << 33);
    check(fflush(f) == 0 && ftell(f) > 40000);
    rewind(f);
    int n = 0, i; double d; long long ll;
    while (fscanf(f, "line %d %lf %lld\n", &i, &d, &ll) == 3 && i == n && d == i / 8.0 && ll == (long long)i << 33) n++;
    check(n == 2000);
    struct stat st, st2;
    long at = ftell(f);
    check(fstat(fileno(f), &st) == 0 && st.st_size == at && S_ISREG(st.st_mode));
    check(stat(path, &st2) == 0 && st2.st_ino == st.st_ino && st2.st_mtime == st.st_mtime);
    check(llabs((long long)time(NULL) - st.st_mtime) < 100);
    check(lstat("/proc/self/exe", &st2) == 0 && S_ISLNK(st2.st_mode) && readlink("/proc/self/exe", b, sizeof b) > 0 && strstr(b, "g32test"));
    /* Sizes past 2 GiB: fine with 64-bit offsets, EOVERFLOW without. */
    check(ftruncate64(fileno(f), 5ll << 30) == 0);
    if (sizeof(off_t) == 8) check(stat(path, &st2) == 0 && (long long)st2.st_size == 5ll << 30);
    else check(stat(path, &st2) == -1 && errno == EOVERFLOW);
    check(lseek64(fileno(f), -1, SEEK_END) == (5ll << 30) - 1 && write(fileno(f), "Z", 1) == 1);
    char *m = mmap64(0, 4096, PROT_READ, MAP_SHARED, fileno(f), (5ll << 30) - 4096);
    check(m != MAP_FAILED && m[4095] == 'Z');
    if (m != MAP_FAILED) munmap(m, 4096);
    fclose(f);
    check(rename(path, path2) == 0 && access(path, F_OK) == -1 && errno == ENOENT);
    struct timeval tv[2] = {{1000000000, 1000}, {1200000000, 2000}};
    check(utimes(path2, tv) == 0 && stat64(path2, &(struct stat64){0}) == 0);
    struct stat64 s64;
    check(stat64(path2, &s64) == 0 && s64.st_mtime == 1200000000 && s64.st_atime == 1000000000);
    struct flock fl = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 10, .l_len = 5};
    int fd = open64(path2, O_RDWR);
    check(fd >= 0 && fcntl(fd, F_SETLK, &fl) == 0);
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) {
        struct flock o = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 0};
        _exit(!(fcntl(fd, F_GETLK, &o) == 0 && o.l_type == F_WRLCK && o.l_start == 10 && o.l_len == 5 && o.l_pid == getppid()));
    }
    int ws = -1;
    check(waitpid(p, &ws, 0) == p && WIFEXITED(ws));
    gap(ws == 0, "enforced record locks");
    /* sendfile with and without an offset, then readv */
    int pp[2];
    check(pipe2(pp, O_CLOEXEC) == 0);
    off_t off = 5;
    check(sendfile(pp[1], fd, &off, 6) == 6 && off == 11 && read(pp[0], b, 64) == 6 && !memcmp(b, "0 0.00", 6));
    char x[4], y[4];
    struct iovec v[2] = {{x, 4}, {y, 4}};
    check(lseek(fd, 0, SEEK_SET) == 0 && readv(fd, v, 2) == 8 && !memcmp(x, "line", 4) && !memcmp(y, " 0 0", 4));
    close(fd); close(pp[0]); close(pp[1]);
    struct statvfs vf;
    check(statvfs(dir, &vf) == 0 && vf.f_bsize >= 512 && vf.f_blocks >= vf.f_bavail);
    DIR *dd = opendir(dir);
    int found = 0;
    for (struct dirent *e; dd && (e = readdir(dd));) found += !strcmp(e->d_name, strrchr(path2, '/') + 1);
    check(found == 1);
    if (dd) { rewinddir(dd); check(readdir(dd)); closedir(dd); }
    check(unlink(path2) == 0);
}

static void processes(void) {
    FILE *p = popen("echo from a shell; exit 3", "r");
    char b[64] = "";
    check(p && fgets(b, sizeof b, p) && !strcmp(b, "from a shell\n"));
    check(p && WEXITSTATUS(pclose(p)) == 3);
    check(WEXITSTATUS(system("exit 4")) == 4);
    struct passwd *pw = getpwuid(getuid());
    check(!pw || pw->pw_uid == getuid());
    struct utsname u;
    check(uname(&u) == 0 && !strcmp(u.nodename, u.nodename) && u.release[0]);
    struct rusage ru;
    check(getrusage(RUSAGE_SELF, &ru) == 0 && ru.ru_utime.tv_sec < 1000);
    struct rlimit rl;
    check(getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur >= 64);
    struct sysinfo si;
    check(sysinfo(&si) == 0 && si.totalram && (uint64_t)si.totalram * si.mem_unit >= 64 << 20);
    check(sysconf(_SC_NPROCESSORS_ONLN) >= 1 && sysconf(_SC_PAGESIZE) == 4096);
    gid_t g[64];
    check(getgroups(64, g) >= 0);
}

static volatile sig_atomic_t hits, info_ok;
static void on_alarm(int s) { hits++; }
static void on_info(int s, siginfo_t *i, void *uc) {
    info_ok = s == SIGRTMIN + 1 && i->si_signo == s && i->si_pid == getpid() && i->si_value.sival_int == 1234
              && ((ucontext_t *)uc)->uc_mcontext.gregs[REG_ESP] != 0;
}
static sigjmp_buf jb;
static void on_jump(int s) { siglongjmp(jb, 7); }

static void signals_and_time(void) {
    struct sigaction sa = {.sa_handler = on_alarm};
    sigaction(SIGALRM, &sa, 0);
    struct itimerval it = {{0, 20000}, {0, 20000}}, old;
    check(setitimer(ITIMER_REAL, &it, 0) == 0);
    while (hits < 3) pause();
    check(setitimer(ITIMER_REAL, &(struct itimerval){{0}}, &old) == 0 && old.it_interval.tv_usec == 20000);
    struct sigaction si = {.sa_sigaction = on_info, .sa_flags = SA_SIGINFO};
    sigaction(SIGRTMIN + 1, &si, 0);
    int q = sigqueue(getpid(), SIGRTMIN + 1, (union sigval){.sival_int = 1234});
    gap(q == 0, "sigqueue");
    check(q == 0 ? info_ok : errno == ENOSYS);
    signal(SIGUSR1, on_jump);
    for (int i = 0; i < 3; i++) { int r = sigsetjmp(jb, 1); if (!r) raise(SIGUSR1); check(r == 0 || r == 7); }
    sigset_t s, was;
    sigemptyset(&s); sigaddset(&s, SIGUSR2);
    check(sigprocmask(SIG_BLOCK, &s, &was) == 0 && !sigismember(&was, SIGUSR1) && raise(SIGUSR2) == 0);
    int got = 0;
    q = sigwait(&s, &got);
    gap(q == 0, "sigwait");
    check(q == 0 ? got == SIGUSR2 : q == ENOSYS);
    struct timespec a, b, w = {0, 30000000};
    clock_gettime(CLOCK_MONOTONIC, &a);
    check(nanosleep(&w, 0) == 0);
    clock_gettime(CLOCK_MONOTONIC, &b);
    long ms = (b.tv_sec - a.tv_sec) * 1000 + (b.tv_nsec - a.tv_nsec) / 1000000;
    check(ms >= 30 && ms < 5000);
    struct timeval tv;
    check(gettimeofday(&tv, 0) == 0 && llabs((long long)tv.tv_sec - time(NULL)) <= 1 && tv.tv_sec > 1700000000);
    struct tm tm;
    time_t t = 1000000000;
    char str[32];
    check(gmtime_r(&t, &tm) && strftime(str, sizeof str, "%F %T", &tm) && !strcmp(str, "2001-09-09 01:46:40"));
    int tf = timerfd_create(CLOCK_MONOTONIC, 0);
    uint64_t n = 0;
    check(timerfd_settime(tf, 0, &(struct itimerspec){{0, 0}, {0, 10000000}}, 0) == 0 && read(tf, &n, 8) == 8 && n == 1);
    close(tf);
}

static void *echo(void *arg) {
    int s = accept(*(int *)arg, 0, 0);
    char b[64];
    ssize_t n;
    while ((n = recv(s, b, sizeof b, 0)) > 0) send(s, b, n, 0);
    close(s);
    return 0;
}
static void sockets(void) {
    int l = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)}, o;
    socklen_t al = sizeof a;
    check(setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one) == 0);
    check(bind(l, (void *)&a, al) == 0 && listen(l, 4) == 0 && getsockname(l, (void *)&a, &al) == 0 && a.sin_port);
    pthread_t t;
    check(pthread_create(&t, 0, echo, &l) == 0);
    int c = socket(AF_INET, SOCK_STREAM, 0);
    struct timeval tv = {5, 250000}, back = {0, 0};
    socklen_t tl = sizeof back;
    check(setsockopt(c, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0);
    check(getsockopt(c, SOL_SOCKET, SO_RCVTIMEO, &back, &tl) == 0 && tl == sizeof back && back.tv_sec == 5 && back.tv_usec >= 240000 && back.tv_usec <= 260000);
    check(connect(c, (void *)&a, al) == 0 && getpeername(c, (void *)&o, &al) == 0 && o.sin_port == a.sin_port);
    char b[16] = "";
    check(send(c, "ping", 4, 0) == 4);
    struct pollfd p = {c, POLLIN, 0};
    check(poll(&p, 1, 5000) == 1 && p.revents == POLLIN);
    fd_set r; FD_ZERO(&r); FD_SET(c, &r);
    tv = (struct timeval){5, 0};
    check(select(c + 1, &r, 0, 0, &tv) == 1 && FD_ISSET(c, &r));
    int ep = epoll_create1(0);
    struct epoll_event e = {EPOLLIN, {.u64 = 0x1122334455667788}}, g;
    check(epoll_ctl(ep, EPOLL_CTL_ADD, c, &e) == 0 && epoll_wait(ep, &g, 1, 5000) == 1 && g.data.u64 == e.data.u64);
    check(recv(c, b, 16, 0) == 4 && !memcmp(b, "ping", 4));
    shutdown(c, SHUT_WR);
    check(recv(c, b, 16, 0) == 0);
    pthread_join(t, 0);
    close(c); close(l); close(ep);
    /* a descriptor over a socket pair */
    int sv[2], pp[2];
    check(socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, sv) == 0 && pipe(pp) == 0);
    union { struct cmsghdr h; char b[CMSG_SPACE(sizeof(int))]; } u = {{0}};
    struct iovec io = {"m", 1};
    struct msghdr m = {.msg_iov = &io, .msg_iovlen = 1, .msg_control = &u, .msg_controllen = sizeof u};
    struct cmsghdr *h = CMSG_FIRSTHDR(&m);
    h->cmsg_level = SOL_SOCKET; h->cmsg_type = SCM_RIGHTS; h->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(h), &pp[1], sizeof(int));
    check(sendmsg(sv[0], &m, 0) == 1);
    memset(&u, 0, sizeof u); io.iov_base = b;
    check(recvmsg(sv[1], &m, MSG_CMSG_CLOEXEC) == 1 && (h = CMSG_FIRSTHDR(&m)) && h->cmsg_type == SCM_RIGHTS);
    int fd = -1;
    memcpy(&fd, CMSG_DATA(h), sizeof fd);
    check(write(fd, "!", 1) == 1 && read(pp[0], b, 16) == 1 && b[0] == '!' && fcntl(fd, F_GETFD) == FD_CLOEXEC);
    close(fd); close(pp[0]); close(pp[1]); close(sv[0]); close(sv[1]);
}

static void memory(void) {
    enum { N = 400 };
    char *p[N];
    int good = 1;
    for (int i = 0; i < N; i++) { p[i] = malloc(1 + i * 1013); memset(p[i], i, 1 + i * 1013); }
    for (int i = 0; i < N; i += 2) p[i] = realloc(p[i], 300000);
    for (int i = 0; i < N; i++) { good &= p[i][0] == (char)i && p[i][i & ~1 ? 1 : 0] == (char)i; free(p[i]); }
    check(good);
    /* A large program's worth of address space, above and below 2 GiB. */
    char *big[6];
    int high = 0, n = 0;
    for (; n < 6; n++) {
        big[n] = mmap(0, 400 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
        if (big[n] == MAP_FAILED) break;
        big[n][0] = big[n][(400 << 20) - 1] = 1;
        high |= (uintptr_t)big[n] >> 31;
    }
    check(n == 6 && high);
    while (n--) munmap(big[n], 400 << 20);
    wchar_t w[16];
    check(swprintf(w, 16, L"%ls %d", L"wide", 5) == 6 && !wcscmp(w, L"wide 5"));
    check(strtoll("-9000000000", 0, 10) == -9000000000ll && 9000000000ll / atoi("7") == 1285714285);
}

int main(int argc, char **argv) {
    setvbuf(stdout, 0, _IOLBF, 0);
    files(argc > 1 ? argv[1] : "/tmp");
    processes();
    signals_and_time();
    sockets();
    memory();
    printf("g32test off_t=%d time_t=%d %s %d checks\n", (int)sizeof(off_t), (int)sizeof(time_t), failures ? "FAILED" : "ok", failures ? failures : checks);
    return failures != 0;
}
