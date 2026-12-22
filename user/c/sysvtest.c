/* System V semaphores and shared memory, by system call: values, all-or-nothing
 * operations, waiting (order, momentary zeros, timeouts, signals, removal), SEM_UNDO,
 * attaching (fork, split mappings, fixed addresses, read-only), IPC_RMID on attached
 * segments, permissions and the structures of the *ctl calls.
 * Runs on Linux too, 64-bit and (-m32) 32-bit, where it goes through ipc() and then
 * through the direct calls. */
#include "sys.h"

typedef unsigned long long u64;
#ifdef __i386__
#define SETUID 213
#define SETGID 214
#define SETGROUPS 206
#define ALARM 27
#define MPROTECT 125
#define FUTEX 240
#define CLONE 120
#define SA_RESTORER_ 0
#else
#define SETUID 105
#define SETGID 106
#define SETGROUPS 116
#define ALARM 37
#define MPROTECT 10
#define FUTEX 202
#define CLONE 56
#define SA_RESTORER_ 0x04000000
__asm__(".text\n.global restore_rt\nrestore_rt:\n mov $15, %eax\n syscall\n");
void restore_rt(void);
#endif
#define CREAT 01000
#define EXCL 02000
#define NOWAIT 04000
#define UNDO 0x1000
enum { RMID, SET, STAT, INFO, GETPID_ = 11, GETVAL, GETALL, GETNCNT, GETZCNT, SETVAL, SETALL, SEM_STAT, SEM_INFO };
enum { SHM_STAT = 13, SHM_INFO };
enum { EPERM = 1, EINTR = 4, E2BIG = 7, EAGAIN = 11, EACCES = 13, EFAULT = 14, EEXIST = 17, EINVAL = 22, EFBIG = 27, ERANGE = 34, EIDRM = 43 };

struct sembuf { unsigned short num; short op, flg; };
struct perm { int key; unsigned uid, gid, cuid, cgid, mode; unsigned short seq, pad;
#ifndef __i386__
    unsigned pad2;
#endif
    unsigned long u1, u2; };
#ifdef __i386__
struct semid_ds { struct perm p; unsigned otime, otimeh, ctime, ctimeh; unsigned long nsems, u3, u4; };
struct shmid_ds { struct perm p; unsigned long segsz; unsigned atime, ah, dtime, dh, ctime, ch; int cpid, lpid; unsigned long nattch, u4, u5; };
#else
struct semid_ds { struct perm p; long otime, u1, ctime, u2; unsigned long nsems, u3, u4; };
struct shmid_ds { struct perm p; unsigned long segsz; long atime, dtime, ctime; int cpid, lpid; unsigned long nattch, u4, u5; };
#endif

static int fails, direct;
static void num(long v) { char b[24]; int i = 23, n = v < 0; b[i] = 0; if (n) v = -v; do b[--i] = '0' + v % 10; while (v /= 10); if (n) b[--i] = '-'; print(b + i); }
static void check_(const char *what, int ok, long v) {
    print(ok ? "ok   " : "FAIL "); print(what);
    if (!ok) { print(" ("); num(v); print(")"); fails++; }
    print("\n");
}

/* (`ok` first: it often sets what `v` shows.) */
#define check(what, ok, v) do { int ok_ = !!(ok); check_(what, ok_, v); } while (0)

#ifdef __i386__
#define IPC(c, a, b, d, p, f) syscall6(117, c, (long)(a), (long)(b), (long)(d), (long)(p), (long)(f))
static long semget(int k, int n, int f) { return direct ? syscall3(393, k, n, f) : IPC(2, k, n, f, 0, 0); }
static long semctl(int id, int n, int cmd, long arg) { return direct ? syscall6(394, id, n, cmd, arg, 0, 0) : IPC(3, id, n, cmd | 0x100, &arg, 0); }
static long semtimedop(int id, struct sembuf *o, long n, long ms) {
    u64 t64[2] = { ms / 1000, ms % 1000 * 1000000 }; long t32[2] = { ms / 1000, ms % 1000 * 1000000 };
    if (direct) return syscall6(420, id, (long)o, n, ms < 0 ? 0 : (long)t64, 0, 0);
    return ms < 0 ? IPC(1, id, n, 0, o, 0) : IPC(4, id, n, 0, o, t32);
}
static long shmget(int k, unsigned long n, int f) { return direct ? syscall3(395, k, n, f) : IPC(23, k, n, f, 0, 0); }
static long shmctl(int id, int cmd, void *b) { return direct ? syscall3(396, id, cmd, b) : IPC(24, id, cmd | 0x100, 0, b, 0); }
static long shmat(int id, void *at, int f) {
    if (direct) return syscall3(397, id, at, f);
    long r = -1, e = IPC(21, id, f, &r, at, 0);
    return e ? e : r;
}
static long shmdt(void *at) { return direct ? syscall3(398, at, 0, 0) : IPC(22, 0, 0, 0, at, 0); }
#else
static long semget(int k, int n, int f) { return syscall3(64, k, n, f); }
static long semctl(int id, int n, int cmd, long arg) { return syscall6(66, id, n, cmd, arg, 0, 0); }
static long semtimedop(int id, struct sembuf *o, long n, long ms) {
    long t[2] = { ms / 1000, ms % 1000 * 1000000 };
    return ms < 0 ? syscall3(65, id, o, n) : syscall6(220, id, (long)o, n, (long)t, 0, 0);
}
static long shmget(int k, unsigned long n, int f) { return syscall3(29, k, n, f); }
static long shmctl(int id, int cmd, void *b) { return syscall3(31, id, cmd, b); }
static long shmat(int id, void *at, int f) { return syscall3(30, id, at, f); }
static long shmdt(void *at) { return syscall3(67, at, 0, 0); }
#endif
static int bad(long r) { return (unsigned long)r > -4096UL; }
static long op1(int id, int n, int op, int flg) { struct sembuf o = { n, op, flg }; return semtimedop(id, &o, 1, -1); }
static long val(int id, int n) { return semctl(id, n, GETVAL, 0); }

static void msleep(long ms) {
    long t[2] = { ms / 1000, ms % 1000 * 1000000 };
    syscall3(SYS_nanosleep, t, 0, 0);
}
static int join(long pid) { int st = -1; wait4(pid, &st, 0, 0); return st; }
/* Until `n` operations wait on semaphore 0 for it to grow (or be zero). */
static int waiters(int id, int zero, int n) {
    for (int i = 0; i < 500; i++) { if (semctl(id, 0, zero ? GETZCNT : GETNCNT, 0) == n) return 1; msleep(10); }
    return 0;
}

struct ksigaction { void (*h)(int); unsigned long flags; void (*restorer)(void); unsigned mask[2]; };
static void on_signal(int s) { (void)s; }

static void test_sem(void) {
    int key = 0x4b310000 + (int)getpid();
    long r, pid;
    check("semget: no such key", (r = semget(key, 2, 0600)) == -ENOENT, r);
    int id = semget(key, 3, CREAT | EXCL | 0600);
    check("semget: create", id >= 0, id);
    check("semget: again", (r = semget(key, 2, CREAT)) == id, r);
    check("semget: EXCL", (r = semget(key, 3, CREAT | EXCL)) == -EEXIST, r);
    check("semget: too many", (r = semget(key, 4, 0)) == -EINVAL, r);
    check("semget: private, none", (r = semget(0, 0, 0600)) == -EINVAL, r);

    unsigned short v[4] = { 1, 2, 3, 77 };
    check("SETALL", (r = semctl(id, 0, SETALL, (long)v)) == 0, r);
    v[0] = v[1] = v[2] = 9;
    check("GETALL", semctl(id, 0, GETALL, (long)v) == 0 && v[0] == 1 && v[1] == 2 && v[2] == 3 && v[3] == 77, v[0]);
    check("SETVAL", semctl(id, 1, SETVAL, 5) == 0 && val(id, 1) == 5 && semctl(id, 1, GETPID_, 0) == getpid(), val(id, 1));
    check("SETVAL: range", (r = semctl(id, 1, SETVAL, 32768)) == -ERANGE && semctl(id, 1, SETVAL, -1) == -ERANGE, r);
    check("GETVAL: no such one", (r = val(id, 3)) == -EINVAL && val(id, -1) == -EINVAL, r);
    check("semctl: bad", (r = semctl(id, 0, 99, 0)) == -EINVAL && semctl(-1, 0, GETVAL, 0) == -EINVAL, r);

    struct { struct semid_ds d; unsigned guard; } s = { .guard = 0xfeed };
    check("IPC_STAT", (r = semctl(id, 0, STAT, (long)&s)) == 0 && s.d.p.key == key && s.d.p.mode == 0600 && s.d.nsems == 3 && s.d.otime == 0 && s.d.ctime > 0
          && s.d.p.uid == (unsigned)getuid() && s.d.p.seq == id >> 15 && s.guard == 0xfeed, r);
    check("SEM_STAT", (r = semctl(id & 0x7fff, 0, SEM_STAT, (long)&s)) == id, r);
    s.d.p.mode = 0640;
    check("IPC_SET", (r = semctl(id, 0, SET, (long)&s)) == 0 && semctl(id, 0, STAT, (long)&s) == 0 && s.d.p.mode == 0640, r);
    int info[11] = { [10] = 0xfeed };
    check("SEM_INFO", (r = semctl(0, 0, SEM_INFO, (long)info)) >= (id & 0x7fff) && info[4] >= 250 && info[5] >= 32 && info[8] == 32767 && info[7] >= 1 && info[9] >= 3 && info[10] == 0xfeed, r);

    /* All or nothing. */
    struct sembuf two[3] = { { 0, -1, NOWAIT }, { 1, -9, NOWAIT }, { 0, 0, 0 } };
    check("semop: all or nothing", (r = semtimedop(id, two, 2, -1)) == -EAGAIN && val(id, 0) == 1 && val(id, 1) == 5, r);
    two[1].op = -5;
    check("semop: several", (r = semtimedop(id, two, 3, -1)) == 0 && val(id, 0) == 0 && val(id, 1) == 0, r);
    check("semop: sets otime", semctl(id, 0, STAT, (long)&s) == 0 && s.d.otime > 0, s.d.otime);
    check("semop: range", (r = op1(id, 2, 32767, 0)) == -ERANGE && val(id, 2) == 3, r);
    check("semop: EFBIG", (r = op1(id, 3, 1, 0)) == -EFBIG, r);
    check("semop: none", (r = semtimedop(id, two, 0, -1)) == -EINVAL, r);
    check("semop: too many", (r = semtimedop(id, two, 501, -1)) == -E2BIG, r);
    check("semop: EFAULT", (r = semtimedop(id, (void *)8, 1, -1)) == -EFAULT, r);
    check("semtimedop: timeout", (r = semtimedop(id, two, 1, 0)) == -EAGAIN, r);
    two[0].flg = 0;
    check("semtimedop: 60 ms", (r = semtimedop(id, two, 1, 60)) == -EAGAIN && semctl(id, 0, GETNCNT, 0) == 0, r);

    /* Waiting: the child's -2 needs two of our +1. */
    if ((pid = fork()) == 0) exit(op1(id, 0, -2, 0) == 0 ? 0 : 1);
    check("GETNCNT", waiters(id, 0, 1) && semctl(id, 0, GETZCNT, 0) == 0, semctl(id, 0, GETNCNT, 0));
    op1(id, 0, 1, 0);
    check("still waiting", semctl(id, 0, GETNCNT, 0) == 1 && val(id, 0) == 1, val(id, 0));
    op1(id, 0, 1, 0);
    check("woken", (r = join(pid)) == 0 && val(id, 0) == 0 && semctl(id, 0, GETPID_, 0) == pid, r);

    /* A zero that lasts no time: +1 goes straight to a waiting -1. */
    semctl(id, 0, SETVAL, 1);
    if ((pid = fork()) == 0) exit(op1(id, 0, 0, 0) == 0 ? 0 : 1);
    check("GETZCNT", waiters(id, 1, 1), semctl(id, 0, GETZCNT, 0));
    struct sembuf blink[2] = { { 0, -1, 0 }, { 0, 1, 0 } };
    semtimedop(id, blink, 2, -1);
    check("zero inside a semop does not count", semctl(id, 0, GETZCNT, 0) == 1, 0);
    op1(id, 0, -1, 0); op1(id, 0, 1, 0);
    check("a short zero does", (r = join(pid)) == 0, r);

    /* A signal ends the wait, SA_RESTART or not. */
    struct ksigaction a = { on_signal, 0x10000000 | SA_RESTORER_, 0, { 0, 0 } };
#ifndef __i386__
    a.restorer = restore_rt;
#endif
    syscall6(SYS_rt_sigaction, 14, (long)&a, 0, 8, 0, 0);
    syscall3(ALARM, 1, 0, 0);
    check("EINTR", (r = op1(id, 0, -9, 0)) == -EINTR && semctl(id, 0, GETNCNT, 0) == 0, r);

    /* SEM_UNDO. */
    semctl(id, 0, SETVAL, 1);
    if ((pid = fork()) == 0) { op1(id, 0, -1, UNDO); op1(id, 1, 4, UNDO); op1(id, 1, 1, 0); exit(0); }
    join(pid);
    check("SEM_UNDO", val(id, 0) == 1 && val(id, 1) == 1, val(id, 0) * 10 + val(id, 1));
    if ((pid = fork()) == 0) { op1(id, 0, -1, UNDO); if (fork() == 0) exit(0); wait4(-1, 0, 0, 0); exit(val(id, 0) == 0 ? 0 : 1); }
    check("fork does not inherit it", (r = join(pid)) == 0 && val(id, 0) == 1, r);
    if ((pid = fork()) == 0) { op1(id, 0, -1, UNDO); semctl(id, 0, SETVAL, 7); exit(0); }
    join(pid);
    check("SETVAL clears it", val(id, 0) == 7, val(id, 0));
    semctl(id, 0, SETVAL, 1);
    if ((pid = fork()) == 0) { op1(id, 0, -1, UNDO); msleep(200); kill(getpid(), 9); }
    while (val(id, 0) != 0) msleep(1);
    check("a killed holder lets go", op1(id, 0, -1, 0) == 0 && (join(pid) & 127) == 9, 0);

    /* Many at once: a mutex around a shared counter. */
    int shm = shmget(0, 4096, 0600);
    volatile int *count = (int *)shmat(shm, 0, 0);
    semctl(id, 0, SETVAL, 1);
    long pids[6];
    for (int i = 0; i < 6; i++) if ((pids[i] = fork()) == 0) {
        for (int j = 0; j < 300; j++) { op1(id, 0, -1, UNDO); int c = *count; if (j % 16 == 0) syscall3(SYS_getpid, 0, 0, 0); *count = c + 1; op1(id, 0, 1, UNDO); }
        exit(0);
    }
    for (int i = 0; i < 6; i++) join(pids[i]);
    check("mutual exclusion", *count == 1800 && val(id, 0) == 1, *count);
    shmdt((void *)count); shmctl(shm, RMID, 0);

    /* Removal. */
    semctl(id, 0, SETVAL, 0);
    if ((pid = fork()) == 0) exit(-op1(id, 0, -1, 0));
    waiters(id, 0, 1);
    check("IPC_RMID", (r = semctl(id, 0, RMID, 0)) == 0, r);
    check("EIDRM", (r = join(pid)) == EIDRM << 8, r);
    check("gone", (r = val(id, 0)) == -EINVAL && semget(key, 1, 0) == -ENOENT, r);
    r = semget(0, 1, 0600);
    check("a new id", r >= 0 && r != id, r);
    semctl(r, 0, RMID, 0);
}

static unsigned long nattch(int id) { struct shmid_ds d; long r = shmctl(id, STAT, &d); return r ? (unsigned long)r : d.nattch; }

static void test_shm(void) {
    int key = 0x4b320000 + (int)getpid();
    long r, pid;
    check("shmget: no such key", (r = shmget(key, 100, 0600)) == -ENOENT, r);
    check("shmget: empty", (r = shmget(key, 0, CREAT | 0600)) == -EINVAL, r);
    int id = shmget(key, 3 * 4096 - 100, CREAT | EXCL | 0600);
    check("shmget", id >= 0 && shmget(key, 0, 0) == id && shmget(key, 3 * 4096, 0) == -EINVAL, id);
    struct { struct shmid_ds d; unsigned guard; } s = { .guard = 0xfeed };
    check("IPC_STAT", (r = shmctl(id, STAT, &s)) == 0 && s.d.segsz == 3 * 4096 - 100 && s.d.nattch == 0 && s.d.cpid == getpid() && s.d.p.key == key
          && s.d.atime == 0 && s.d.ctime > 0 && s.guard == 0xfeed, r);
    check("SHM_STAT", (r = shmctl(id & 0x7fff, SHM_STAT, &s)) == id, r);
    unsigned long info[16];
    for (int i = 0; i < 16; i++) info[i] = 0xfeed;
    check("SHM_INFO", (r = shmctl(0, SHM_INFO, info)) >= (id & 0x7fff) && (int)info[0] >= 1 && info[1] >= 3 && info[6] == 0xfeed, r);
    check("IPC_INFO", (r = shmctl(0, INFO, info)) >= (id & 0x7fff) && info[0] >= 1 << 20 && info[1] == 1 && info[2] >= 1 && info[9] == 0xfeed, r);

    char *a = (char *)shmat(id, 0, 0), *b = (char *)shmat(id, 0, 0);
    check("shmat", !bad((long)a) && !bad((long)b) && a != b && nattch(id) == 2 && a[0] == 0 && a[12287] == 0, (long)a);
    a[5000] = 42; b[1] = 7;
    check("the same memory", b[5000] == 42 && a[1] == 7, b[5000]);
    if ((pid = fork()) == 0) { int ok = nattch(id) == 4 && a[5000] == 42; a[5001] = 43; shmdt(b); exit(ok && nattch(id) == 3 ? 0 : 1); }
    check("fork", (r = join(pid)) == 0 && b[5001] == 43 && nattch(id) == 2, r);

    check("shmdt: bad", (r = shmdt(a + 4096)) == -EINVAL && shmdt(a + 1) == -EINVAL, r);
    check("a hole", (r = munmap(a + 4096, 4096)) == 0 && nattch(id) == 3, nattch(id));
    check("shmdt takes both pieces", (r = shmdt(a)) == 0 && nattch(id) == 1 && b[5000] == 42, r);
    check("shmdt again", (r = shmdt(a)) == -EINVAL, r);

    char *c = (char *)shmat(id, a, 0);
    check("at an address", c == a && c[5000] == 42, (long)c);
    check("in use", (r = shmat(id, a, 0)) == -EINVAL && shmat(id, a + 9, 0) == -EINVAL, r);
    check("SHM_REMAP", (r = shmat(id, a + 100, 020000 | 040000)) == (long)a && nattch(id) == 2, r);
    shmdt(a);
    c = (char *)shmat(id, 0, 010000);
    check("read-only", c[5000] == 42 && (r = syscall3(MPROTECT, c, 4096, 3)) == -EACCES, r);
    check("read into it", (r = syscall3(SYS_getrandom, c, 8, 0)) == -EFAULT, r);
    if ((pid = fork()) == 0) { c[0] = 1; exit(0); }
    check("a write is SIGSEGV", ((r = join(pid)) & 127) == 11, r);
    shmdt(c);

    /* A futex in it, by different addresses in two processes. */
    int *f = (int *)(b + 8192);
    if ((pid = fork()) == 0) {
        int *g = (int *)((char *)shmat(id, 0, 0) + 8192);
        long t[2] = { 10, 0 };
        while (*(volatile int *)g == 0) if (syscall6(FUTEX, (long)g, 0, 0, (long)t, 0, 0) == -110) exit(1);
        exit(0);
    }
    msleep(50); *f = 1; syscall3(FUTEX, f, 1, 1);
    check("shared futex", (r = join(pid)) == 0, r);

    /* Removed while attached. */
    check("IPC_RMID", (r = shmctl(id, RMID, 0)) == 0 && b[5000] == 42 && shmget(key, 1, 0) == -ENOENT, r);
    check("SHM_DEST", (r = shmctl(id, STAT, &s)) == 0 && s.d.p.mode == 01600 && s.d.p.key == 0 && s.d.nattch == 1, s.d.p.mode);
    c = (char *)shmat(id, 0, 0);
    check("attached once more", !bad((long)c) && c[5000] == 42 && shmdt(c) == 0 && b[5000] == 42, (long)c);
    check("the last shmdt", (r = shmdt(b)) == 0 && shmctl(id, STAT, &s) == -EINVAL, r);
    /* ... and by exiting. */
    id = shmget(0, 1 << 20, 0600);
    if ((pid = fork()) == 0) { c = (char *)shmat(id, 0, 0); for (int i = 0; i < 1 << 20; i += 4096) c[i] = i >> 12; shmctl(id, RMID, 0); exit(c[4096] == 1 ? 0 : 1); }
    check("exit detaches", (r = join(pid)) == 0 && shmctl(id, STAT, &s) == -EINVAL, r);
}

static void test_perms(void) {
    if (getuid() != 0) { print("(not root: no permission tests)\n"); return; }
    int sem = semget(0, 1, 0604), shm = shmget(0, 4096, 0604);
    long pid, r;
    if ((pid = fork()) == 0) {
        struct semid_ds d;
        syscall3(SETGROUPS, 0, 0, 0); syscall3(SETGID, 1000, 0, 0); syscall3(SETUID, 1000, 0, 0);
        check("others: read", val(sem, 0) == 0 && op1(sem, 0, 0, 0) == 0, val(sem, 0));
        check("others: alter", (r = op1(sem, 0, 1, 0)) == -EACCES && semctl(sem, 0, SETVAL, 1) == -EACCES, r);
        check("others: STAT, SET", semctl(sem, 0, STAT, (long)&d) == 0 && (r = semctl(sem, 0, SET, (long)&d)) == -EPERM, r);
        check("others: RMID", (r = semctl(sem, 0, RMID, 0)) == -EPERM && shmctl(shm, RMID, 0) == -EPERM, r);
        check("others: attach", (r = shmat(shm, 0, 0)) == -EACCES && !bad(shmat(shm, 0, 010000)), r);
        exit(fails);
    }
    if (join(pid)) fails++;
    semctl(sem, 0, RMID, 0); shmctl(shm, RMID, 0);
}

int main(void) {
    for (direct = 0; direct <= (sizeof(long) == 4); direct++) {
        if (direct) print("-- direct calls\n");
        test_sem();
        test_shm();
        test_perms();
    }
    print(fails ? "sysvtest FAILED\n" : "sysvtest ok\n");
    return fails != 0;
}
