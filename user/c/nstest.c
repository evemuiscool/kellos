/* User, mount and PID namespaces, pivot_root and close_range, as an unprivileged user (root
 * becomes uid and gid 1000 first): id maps and who may write them, what capabilities in a
 * user namespace do and don't allow, private mount trees, bind mounts of files and
 * trees, flags and mounts a less privileged namespace can't undo, and the steps bwrap
 * takes to build a sandbox. Runs on Linux too. */
#include "sys.h"

#define SYS_access 21
#define SYS_clone 56
#define SYS_fcntl 72
#define SYS_rename 82
#define SYS_symlink 88
#define SYS_readlink 89
#define SYS_chmod 90
#define SYS_chown 92
#define SYS_geteuid 107
#define SYS_getgid 104
#define SYS_setgroups 116
#define SYS_setresuid 117
#define SYS_setresgid 119
#define SYS_capget 125
#define SYS_mknod 133
#define SYS_statfs 137
#define SYS_pivot_root 155
#define SYS_mount 165
#define SYS_umount2 166
#define SYS_unshare 272
#define SYS_setns 308
#define SYS_close_range 436
enum { EPERM = 1, ESRCH = 3, ECHILD = 10, EBADF = 9, EACCES = 13, EBUSY = 16, EINVAL = 22, EROFS = 30, ELOOP = 40, SIGCHLD = 17 };
enum { NEWNS = 0x20000, NEWUSER = 0x10000000, NEWPID = 0x20000000, NEWNET = 0x40000000, FS = 0x200, THREAD = 0x10000, SIGHAND = 0x800, VM = 0x100 };
enum { RDONLY = 1, NOSUID = 2, NODEV = 4, NOEXEC = 8, REMOUNT = 32, BIND = 4096, MOVE = 8192, REC = 16384, SILENT = 32768,
       UNBINDABLE = 1 << 17, PRIVATE = 1 << 18, SLAVE = 1 << 19, DETACH = 2 };
#define B "/tmp/nstest"

static int strcmp(const char *a, const char *b) { while (*a && *a == *b) a++, b++; return *a - *b; }
static int fails;
static void check(const char *what, long got, long want) {
    if (got == want) return;
    print("FAIL "); print(what); print(": got "); print_num(got); print(", want "); print_num(want); print("\n");
    fails++;
}
static long mount(const char *s, const char *t, const char *ty, long fl, const char *d) { return syscall6(SYS_mount, (long)s, (long)t, (long)ty, fl, (long)d, 0); }
static long umount(const char *t, int fl) { return syscall3(SYS_umount2, t, fl, 0); }
static long unshare(long f) { return syscall3(SYS_unshare, f, 0, 0); }
static long clone(long f) { return syscall6(SYS_clone, f | SIGCHLD, 0, 0, 0, 0, 0); }
static long pivot(const char *n, const char *o) { return syscall3(SYS_pivot_root, n, o, 0); }
static long put(const char *p, const char *s, int flags) {
    int fd = open(p, O_WRONLY | flags, 0644);
    if (fd < 0) return fd;
    long r = write(fd, s, strlen(s)); close(fd); return r < 0 ? r : 0;
}
static char buf[16384];
static const char *get(const char *p) {
    int fd = open(p, O_RDONLY, 0), n = 0, r;
    buf[0] = 0;
    if (fd < 0) return 0;
    while (n < (int)sizeof buf - 1 && (r = read(fd, buf + n, sizeof buf - 1 - n)) > 0) n += r;
    buf[n] = 0; close(fd); return buf;
}
static int is(const char *p, const char *s) { const char *g = get(p); return g && strcmp(g, s) == 0; }
static int has(const char *h, const char *n) {
    if (!h) return 0;
    for (; *h; h++) { const char *a = h, *b = n; while (*b && *a == *b) a++, b++; if (!*b) return 1; }
    return 0;
}
static long opens(const char *p, int fl) { int fd = open(p, fl, 0644); if (fd >= 0) { close(fd); return 0; } return fd; }
static int exists(const char *p) { return syscall3(SYS_access, p, 0, 0) == 0; }
static long uid_of(const char *p) { struct stat s; return syscall3(SYS_stat, p, &s, 0) == 0 ? (long)s.st_uid : -1; }
static long readlink(const char *p, char *b) { long n = syscall3(SYS_readlink, p, b, 63); b[n > 0 ? n : 0] = 0; return n; }
static unsigned eff_low(void) { unsigned h[2] = { 0x20080522, 0 }, d[6] = {0}; syscall3(SYS_capget, h, d, 0); return d[0]; }
static int reap(long pid) { int st = -1; wait4(pid, &st, 0, 0); return st; }
/* Run f in a child; its failures count as ours. */
#define IN_CHILD(name, ...) do { long p_ = fork(); if (p_ == 0) { fails = 0; __VA_ARGS__; exit(fails ? 1 : 0); } check(name, reap(p_), 0); } while (0)

/* Our uid and gid as root of the namespace we have just entered. */
static void become_root(void) {
    check("deny setgroups", put("/proc/self/setgroups", "deny", 0), 0);
    check("write uid_map", put("/proc/self/uid_map", "0 1000 1\n", 0), 0);
    check("write gid_map", put("/proc/self/gid_map", "0 1000 1\n", 0), 0);
}
static void enter(long more) { check("unshare", unshare(NEWUSER | more), 0); become_root(); }

static void user_ns(void) {
    char a[64], b[64];
    readlink("/proc/self/ns/user", a);
    check("no capabilities before", eff_low(), 0);
    check("NEWNS alone", unshare(NEWNS), -EPERM);
    check("clone NEWNS alone", clone(NEWNS), -EPERM);
    check("NEWUSER with FS", clone(NEWUSER | FS), -EINVAL);
    check("NEWNS with FS", clone(NEWUSER | NEWNS | FS), -EINVAL);
    check("NEWUSER with THREAD", clone(NEWUSER | THREAD | SIGHAND | VM), -EINVAL);
    check("own map can't change", put("/proc/self/uid_map", "0 1000 1\n", 0) < 0, 1);
    check("unshare", unshare(NEWUSER), 0);
    readlink("/proc/self/ns/user", b);
    check("a new namespace", strcmp(a, b) != 0, 1);
    check("unmapped uid", getuid(), 65534);
    check("unmapped gid", syscall3(SYS_getgid, 0, 0, 0), 65534);
    check("empty map", is("/proc/self/uid_map", ""), 1);
    check("every capability", eff_low(), 0xffffffff);
    check("bad map", put("/proc/self/uid_map", "0 1000\n", 0), -EINVAL);
    check("someone else's uid", put("/proc/self/uid_map", "0 0 1\n", 0), -EPERM);
    check("more than one uid", put("/proc/self/uid_map", "0 1000 2\n", 0), -EPERM);
    check("gid before deny", put("/proc/self/gid_map", "0 1000 1\n", 0), -EPERM);
    check("setgroups allowed", is("/proc/self/setgroups", "allow\n"), 1);
    become_root();
    check("mapped uid", getuid(), 0);
    check("mapped gid", syscall3(SYS_getgid, 0, 0, 0), 0);
    check("uid_map", is("/proc/self/uid_map", "         0       1000          1\n"), 1);
    check("only once", put("/proc/self/uid_map", "0 1000 1\n", 0), -EPERM);
    check("setgroups denied", is("/proc/self/setgroups", "deny\n"), 1);
    check("deny is for good", put("/proc/self/setgroups", "allow", 0), -EPERM);
    check("setgroups", syscall3(SYS_setgroups, 0, 0, 0), -EPERM);
    check("setresuid to nobody we know", syscall3(SYS_setresuid, 5, 5, 5), -EINVAL);
    check("my file is root's", uid_of(B "/mine"), 0);
    check("root's file is nobody's", uid_of("/"), 65534);
    check("chown to an unmapped uid", syscall3(SYS_chown, B "/mine", 5, -1), -EINVAL);
    check("chown root's directory", syscall3(SYS_chown, "/", 0, 0) < 0, 1);
    check("chmod root's directory", syscall3(SYS_chmod, "/", 0777, 0) < 0, 1);
    check("write in root's directory", opens("/nstest-file", O_WRONLY | O_CREAT) < 0, 1);
    check("device node", syscall3(SYS_mknod, B "/dev", 0020666, 0x103), -EPERM);
    check("mount in the old mount namespace", mount("t", B "/a", "tmpfs", 0, 0), -EPERM);
    /* Not root in there: execve takes the capabilities away. */
    IN_CHILD("nested", {
        check("nested unshare", unshare(NEWUSER), 0);
        check("nested deny", put("/proc/self/setgroups", "deny", 0) == 0 || is("/proc/self/setgroups", "deny\n"), 1);
        check("nested map", put("/proc/self/uid_map", "77 0 1\n", 0), 0);
        check("nested uid", getuid(), 77);
        check("nested uid_map", is("/proc/self/uid_map", "        77          0          1\n"), 1);
        char *av[] = { "nstest", "nocaps", 0 }, *ev[] = { 0 };
        execve("/proc/self/exe", av, ev); fails++;
    });
    IN_CHILD("exec as root", { char *av[] = { "nstest", "caps", 0 }, *ev[] = { 0 }; execve("/proc/self/exe", av, ev); fails++; });
}

/* The parent writes its child's map; clone gives the child everything at once. */
static void map_by_parent(void) {
    int a[2], b[2]; char c, p[64] = "/proc/", n[24]; int k = 0;
    pipe(a); pipe(b);
    long pid = clone(NEWUSER | NEWNS);
    if (pid == 0) {
        fails = 0;
        write(b[1], "x", 1); read(a[0], &c, 1);
        check("uid from the parent", getuid(), 1000);
        check("mount", mount("t", B "/a", "tmpfs", 0, 0), 0);
        check("its root is mine", uid_of(B "/a"), 1000);
        exit(fails ? 1 : 0);
    }
    check("clone", pid > 0, 1);
    read(b[0], &c, 1);
    for (long v = pid; v; v /= 10) n[k++] = '0' + v % 10;
    int e = strlen(p); while (k) p[e++] = n[--k];
    strcpy(p + e, "/uid_map");
    check("parent writes uid_map", put(p, "1000 1000 1", 0), 0);
    write(a[1], "x", 1);
    check("child", reap(pid), 0);
    close(a[0]); close(a[1]); close(b[0]); close(b[1]);
    check("not mounted here", exists(B "/a/in"), 0);
}

static void mounts(void) {
    long s[15];
    enter(NEWNS);
    check("slave", mount(0, "/", 0, SILENT | SLAVE | REC, 0), 0);
    check("two propagation types", mount(0, "/", 0, SLAVE | PRIVATE, 0), -EINVAL);
    check("private, not a mount", mount(0, B "/a", 0, PRIVATE, 0), -EINVAL);
    check("inherited mount", umount("/proc", DETACH), -EINVAL);
    check("proc", mount("proc", B "/a", "proc", 0, 0), -EPERM);
    check("tmpfs", mount("tmp fs", B "/a", "tmpfs", NOSUID | NODEV, "mode=0755"), 0);
    check("tmpfs root owner", uid_of(B "/a"), 0);
    check("in mountinfo", has(get("/proc/self/mountinfo"), " / " B "/a rw,nosuid,nodev"), 1);
    check("escaped", has(buf, " - tmpfs tmp\\040fs rw"), 1);
    check("in mounts", has(get("/proc/self/mounts"), "tmp\\040fs " B "/a tmpfs rw,nosuid,nodev"), 1);
    check("statfs flags", (syscall3(SYS_statfs, B "/a", s, 0), s[10] & 15), NOSUID | NODEV);
    mkdir(B "/a/d", 0755); mkdir(B "/a/d/sub", 0755); mkdir(B "/a/e", 0755);
    check("write", put(B "/a/f", "one", O_CREAT), 0);
    put(B "/a/g", "two", O_CREAT);

    /* Files */
    check("file on directory", mount(B "/a/f", B "/a/d", 0, BIND, 0) < 0, 1);
    check("bind a file", mount(B "/a/f", B "/a/g", 0, BIND, 0), 0);
    check("reads the other", is(B "/a/g", "one"), 1);
    check("unlink a mount point", unlink(B "/a/g"), -EBUSY);
    check("rename a mount point", syscall3(SYS_rename, B "/a/g", B "/a/h", 0), -EBUSY);
    check("umount a file", umount(B "/a/g", 0), 0);
    check("back", is(B "/a/g", "two"), 1);

    /* Trees and flags */
    check("tmpfs in it", mount("t2", B "/a/d/sub", "tmpfs", 0, 0), 0);
    put(B "/a/d/sub/in", "x", O_CREAT);
    check("bind", mount(B "/a/d", B "/a/e", 0, BIND, 0), 0);
    check("without what's mounted", exists(B "/a/e/sub/in"), 0);
    check("bind keeps flags", (syscall3(SYS_statfs, B "/a/e", s, 0), s[10] & 15), NOSUID | NODEV);
    umount(B "/a/e", 0);
    check("rbind", mount(B "/a/d", B "/a/e", 0, BIND | REC, 0), 0);
    check("with what's mounted", exists(B "/a/e/sub/in"), 1);
    check("busy", umount(B "/a/e", 0), -EBUSY);
    check("read-only bind", mount(0, B "/a/e", 0, REMOUNT | BIND | RDONLY | NOSUID | NODEV, 0), 0);
    check("ro create", opens(B "/a/e/new", O_WRONLY | O_CREAT), -EROFS);
    check("ro mkdir", mkdir(B "/a/e/new", 0755), -EROFS);
    check("ro rmdir", rmdir(B "/a/e/sub") < 0, 1);
    check("ro chmod", syscall3(SYS_chmod, B "/a/e", 0700, 0), -EROFS);
    check("ro access", syscall3(SYS_access, B "/a/e", 2, 0), -EROFS);
    check("original writable", put(B "/a/d/new", "x", O_CREAT), 0);
    check("ro open", opens(B "/a/e/new", O_WRONLY), -EROFS);
    check("ro unlink", unlink(B "/a/e/new"), -EROFS);
    check("the other mount isn't", put(B "/a/e/sub/in2", "x", O_CREAT), 0);
    check("detach a tree", umount(B "/a/e", DETACH), 0);
    check("detached", exists(B "/a/e/sub"), 0);
    check("original stays", exists(B "/a/d/sub/in"), 1);
    check("unbindable", mount(0, B "/a/d/sub", 0, UNBINDABLE, 0), 0);
    check("bind unbindable", mount(B "/a/d/sub", B "/a/e", 0, BIND, 0), -EINVAL);

    /* Moves */
    check("move into itself", mount(B "/a", B "/a/e", 0, MOVE, 0), -ELOOP);
    check("move no mount", mount(B "/a/d", B "/a/e", 0, MOVE, 0), -EINVAL);
    check("move", mount(B "/a/d/sub", B "/a/e", 0, MOVE, 0), 0);
    check("moved", exists(B "/a/e/in") && !exists(B "/a/d/sub/in"), 1);
    check("move back", mount(B "/a/e", B "/a/d/sub", 0, MOVE, 0), 0);

    /* Recursive binds double what is there: there is a limit (skipped on Linux, whose
     * limit is 100000). */
    if (has(get("/proc/version"), "ellos")) IN_CHILD("limit", {
        long r = 0; check("own copy", unshare(NEWNS), 0);
        for (int i = 0; i < 40 && r == 0; i++) r = mount(B "/a", B "/a/e", 0, BIND | REC, 0);
        check("too many mounts", r, -28);
    });

    /* What a namespace below this one can't undo */
    check("ro nosuid", mount(0, B "/a/d/sub", 0, REMOUNT | BIND | RDONLY | NOSUID, 0), 0);
    IN_CHILD("less privileged", {
        check("again", unshare(NEWUSER | NEWNS), 0);
        put("/proc/self/uid_map", "0 0 1", 0);
        check("clear ro", mount(0, B "/a/d/sub", 0, REMOUNT | BIND | NOSUID, 0), -EPERM);
        check("clear nosuid", mount(0, B "/a/d/sub", 0, REMOUNT | BIND | RDONLY, 0), -EPERM);
        check("add nodev", mount(0, B "/a/d/sub", 0, REMOUNT | BIND | RDONLY | NOSUID | NODEV, 0), 0);
        check("remount the filesystem", mount(0, B "/a", 0, REMOUNT | NOSUID | NODEV, 0), -EPERM);
        check("umount", umount(B "/a/d/sub", 0), -EINVAL);
        check("move locked", mount(B "/a/d/sub", B "/a/e", 0, MOVE, 0), -EINVAL);
        check("bind around it", mount(B "/a/d", B "/a/e", 0, BIND, 0), -EINVAL);
        check("rbind around it", mount(B "/a/d", B "/a/e", 0, BIND | REC, 0), -EPERM);
        check("bindable", mount(0, B "/a/d/sub", 0, PRIVATE, 0), 0);
        check("rbind", mount(B "/a/d", B "/a/e", 0, BIND | REC, 0), 0);
        check("umount what's in the rbind", umount(B "/a/e/sub", 0), -EINVAL);
        check("umount the rbind", umount(B "/a/e", DETACH), 0);
    });
    check("untouched above", exists(B "/a/d/sub/in"), 1);
}

/* A name that is a mount point only in someone else's namespace can be removed. */
static void remove_elsewhere(void) {
    int a[2], b[2]; char c;
    pipe(a); pipe(b);
    mkdir(B "/gone", 0755);
    long pid = fork();
    if (pid == 0) {
        fails = 0;
        enter(NEWNS);
        check("mount", mount("t", B "/gone", "tmpfs", 0, 0), 0);
        put(B "/gone/x", "x", O_CREAT);
        write(b[1], "x", 1); read(a[0], &c, 1);
        check("went with the name", exists(B "/gone"), 0);
        check("out of mountinfo", has(get("/proc/self/mountinfo"), B "/gone"), 0);
        exit(fails ? 1 : 0);
    }
    read(b[0], &c, 1);
    check("rmdir", rmdir(B "/gone"), 0);
    write(a[1], "x", 1);
    check("child", reap(pid), 0);
    close(a[0]); close(a[1]); close(b[0]); close(b[1]);
}

/* What bwrap does: a tmpfs with the new root and the old one, pivot into it, bind what is
 * wanted, pivot again so that nothing else is left. */
static void sandbox(void) {
    char cwd[64];
    int mntns = open("/proc/self/ns/mnt", O_RDONLY, 0), userns = open("/proc/self/ns/user", O_RDONLY, 0);
    long pid = fork();
    if (pid == 0) {
        fails = 0;
        enter(NEWNS);
        check("slave", mount(0, "/", 0, SILENT | SLAVE | REC, 0), 0);
        check("base", mount("tmpfs", B "/a", "tmpfs", NODEV | NOSUID, 0), 0);
        check("chdir", chdir(B "/a"), 0);
        mkdir("newroot", 0755); mkdir("oldroot", 0755);
        check("newroot", mount("newroot", "newroot", 0, SILENT | BIND | REC, 0), 0);
        check("pivot: not a mount", pivot("oldroot", "oldroot"), -EINVAL);
        check("pivot: put_old outside", pivot(B "/a", "/proc") < 0, 1);
        check("pivot", pivot(B "/a", "oldroot"), 0);
        check("chdir /", chdir("/"), 0);
        check("at the new root", exists("/newroot") && exists("/oldroot/proc/self") && !exists("/proc"), 1);
        mkdir("newroot/proc", 0755); mkdir("newroot/lib", 0755); mkdir("newroot/tmp", 01777);
        check("proc", mount("oldroot/proc", "newroot/proc", 0, SILENT | BIND | REC, 0), 0);
        check("lib", mount("oldroot/" B "/lib", "newroot/lib", 0, SILENT | BIND | REC, 0), 0);
        check("lib ro", mount("none", "/newroot/lib", 0, SILENT | BIND | REMOUNT | RDONLY | NOSUID | NODEV, 0), 0);
        check("old private", mount("oldroot", "oldroot", 0, SILENT | REC | PRIVATE, 0), 0);
        check("old away", umount("oldroot", DETACH), 0);
        int old = open("/", O_RDONLY | O_DIRECTORY, 0);
        check("into newroot", chdir("/newroot"), 0);
        check("pivot . .", pivot(".", "."), 0);
        check("fchdir", syscall3(81, old, 0, 0), 0);
        check("umount .", umount(".", DETACH), 0);
        check("chdir / again", chdir("/"), 0);
        close(old);
        check("only what was bound", exists("/lib/file") && exists("/proc/self") && !exists("/newroot") && !exists(B), 1);
        check("..", chdir("/.."), 0);
        check("cwd", getcwd(cwd, 64), 2);
        check("read-only", opens("/lib/new", O_WRONLY | O_CREAT), -EROFS);
        check("writable", put("/tmp/x", "x", O_CREAT), 0);
        check("mountinfo: root", has(get("/proc/self/mountinfo"), " /newroot / rw,nosuid,nodev"), 1);
        check("mountinfo: lib", has(buf, B "/lib /lib ro,nosuid,nodev") || has(buf, "/nstest/lib /lib ro,nosuid,nodev"), 1);
        check("mountinfo: nothing else", has(buf, "oldroot") || has(buf, " " B), 0);
        check("setns back", syscall3(SYS_setns, mntns, NEWNS, 0), -EPERM);
        check("setns to the parent", syscall3(SYS_setns, userns, 0, 0), -EPERM);
        check("setns: wrong kind", syscall3(SYS_setns, userns, NEWNS, 0), -EINVAL);
        exit(fails ? 1 : 0);
    }
    check("child", reap(pid), 0);
    check("nothing mounted here", exists(B "/a/newroot"), 0);
    close(mntns); close(userns);
}

#define SYS_getpgid 121
#define SYS_setsid 112
#define SYS_getsid 124
#define SYS_gettid 186
#define SYS_tgkill 234
#define SYS_capset 126
static long me(long nr) { return syscall3(nr, 0, 0, 0); }
static void nap(int ms) { long t[2] = { ms / 1000, ms % 1000 * 1000000L }; syscall3(35, t, 0, 0); }
static char *number(char *p, long v) { char n[24]; int k = 0; do n[k++] = '0' + v % 10; while (v /= 10); while (k) *p++ = n[--k]; *p = 0; return p; }

/* Processes numbered from 1, that see nobody outside. */
static void pid_ns(void) {
    int a[2], b[2], st; char c, l0[64], l[64], p[64]; long me0 = getpid(), n;
    readlink("/proc/self/ns/pid", l0);
    check("NEWPID alone", clone(NEWPID), -EPERM);
    check("unshare NEWPID alone", unshare(NEWPID), -EPERM);
    check("NEWPID with THREAD", clone(NEWUSER | NEWPID | THREAD | SIGHAND | VM), -EINVAL);
    pipe(a); pipe(b);
    long pid = clone(NEWUSER | NEWPID | NEWNS);
    if (pid == 0) {
        fails = 0;
        close(b[0]); close(a[1]);
        become_root();
        check("pid 1", getpid(), 1);
        check("tid 1", me(SYS_gettid), 1);
        check("no parent", me(SYS_getppid), 0);
        check("group from outside", syscall3(SYS_getpgid, 0, 0, 0), 0);
        check("outside pid", kill(me0, 0), -ESRCH);
        check("SIGKILL to init from inside", kill(1, 9), 0);
        check("SIGTERM to init from inside", kill(1, 15), 0);
        check("tgkill init", syscall3(SYS_tgkill, 1, 1, 9), 0);
        check("setsid", me(SYS_setsid), 1);
        check("getsid", syscall3(SYS_getsid, 0, 0, 0), 1);
        n = fork();
        if (n == 0) exit(getpid() == 2 && me(SYS_getppid) == 1 && syscall3(SYS_getpgid, 0, 0, 0) == 1 ? 7 : 8);
        check("child is 2", n, 2);
        check("wait by number", wait4(2, &st, 0, 0), 2);
        check("its status", st, 7 << 8);
        check("no such child", wait4(me0, &st, 0, 0), -ECHILD);
        /* Orphans are init's: 3 starts 4 and goes. */
        n = fork();
        if (n == 0) { if (fork() == 0) { nap(50); exit(me(SYS_getppid) == 1 ? 5 : 6); } exit(0); }
        check("3 ends", wait4(3, &st, 0, 0), 3);
        check("its orphan", wait4(-1, &st, 0, 0), 4);
        check("adopted", st, 5 << 8);
        /* The old proc has the outside's numbers, a new one ours. */
        check("outside's proc", getpid() == 1 && !is("/proc/self/comm", ""), 1);
        readlink("/proc/self/ns/pid", l);
        check("another namespace", strcmp(l, l0) != 0, 1);
        check("mount proc", mount("proc", "/proc", "proc", NOSUID | NODEV | NOEXEC, 0), 0);
        readlink("/proc/self", l);
        check("self is 1", strcmp(l, "1"), 0);
        check("status", has(get("/proc/1/status"), "\nPid:\t1\n") && has(buf, "\nPPid:\t0\n"), 1);
        number(strcpy(p, "/proc/") + 6, me0);
        check("nobody else in it", me0 < 10 || !exists(p), 1);
        /* One namespace in another: its init is 5 here. */
        n = clone(NEWPID);
        if (n == 0) { int r = getpid() == 1 && me(SYS_getppid) == 0; exit(r && fork() >= 0 ? 3 : 4); }
        check("nested", n, 5);
        check("nested ends", wait4(5, &st, 0, 0), 5);
        check("nested status", st & 0xff00, 3 << 8);
        /* kill(-1) spares us and reaches everyone else. */
        n = fork();
        if (n == 0) for (;;) nap(1000);
        check("kill all", kill(-1, 9), 0);
        check("it went", wait4(n, &st, 0, 0), n);
        check("killed", st, 9);
        /* Left running when we go: they must go too. */
        for (int i = 0; i < 3; i++) if (fork() == 0) { if (i == 1) me(SYS_setsid); for (;;) nap(1000); }
        write(b[1], fails ? "f" : "x", 1); read(a[0], &c, 1);
        exit(fails ? 1 : 0);
    }
    check("its number here", pid > 1, 1);
    close(b[1]); close(a[0]);
    read(b[0], &c, 1);
    check("inside", c, 'x');
    check("alive", kill(pid, 0), 0);
    check("SIGTERM from outside", kill(pid, 15), 0);
    nap(20);
    check("still alive", kill(pid, 0), 0);
    close(a[1]);
    check("ends", reap(pid), 0);
    check("the pipe's other holders are gone", read(b[0], &c, 1), 0);
    close(b[0]);
    /* SIGKILL works from outside. */
    pid = clone(NEWUSER | NEWPID);
    if (pid == 0) for (;;) nap(1000);
    check("kill init", kill(pid, 9), 0);
    check("killed", reap(pid), 9);
    /* unshare: only children move, and none can start once their init has ended. */
    IN_CHILD("unshare NEWPID", {
        long self = getpid();
        check("unshare", unshare(NEWUSER | NEWPID), 0);
        check("same pid", getpid(), self);
        check("not twice", unshare(NEWPID), -EINVAL);
        long k = fork();
        if (k == 0) exit(getpid() == 1 && me(SYS_getppid) == 0 ? 0 : 1);
        check("child is 1", reap(k), 0);
        check("too late", fork(), -12);
    });
    /* Join one: through /proc/<pid>/ns/pid, again for children only. */
    pipe(a); pipe(b);
    pid = clone(NEWUSER | NEWPID);
    if (pid == 0) { close(a[1]); write(b[1], "x", 1); read(a[0], &c, 1); while (wait4(-1, 0, 0, 0) > 0); exit(0); }
    read(b[0], &c, 1);
    IN_CHILD("join pid", {
        char *e = number(strcpy(p, "/proc/") + 6, pid);
        strcpy(e, "/ns/user"); int u = open(p, O_RDONLY, 0);
        strcpy(e, "/ns/pid"); int f = open(p, O_RDONLY, 0);
        int own = open("/proc/self/ns/pid", O_RDONLY, 0);
        check("pid first", syscall3(SYS_setns, f, NEWPID, 0), -EPERM);
        check("user", syscall3(SYS_setns, u, NEWUSER, 0), 0);
        check("pid", syscall3(SYS_setns, f, NEWPID, 0), 0);
        check("upwards", syscall3(SYS_setns, own, NEWPID, 0), -EPERM);
        long k = fork();
        if (k == 0) exit(getpid() == 2 ? 0 : 1);
        check("child is 2", reap(k), 0);
    });
    close(a[0]); close(a[1]); check("joined one ends", reap(pid), 0); close(b[0]); close(b[1]);
}

/* What Chromium does for its sandbox: see whether a user namespace can be made without
 * capabilities, even inside a container, then a process that is pid 1 of a namespace. */
static void chromium(void) {
    IN_CHILD("in a container", {
        enter(NEWNS);
        check("base", mount("tmpfs", B "/a", "tmpfs", 0, 0), 0);
        mkdir(B "/a/old", 0755); mkdir(B "/a/proc", 0755);
        check("proc", mount("/proc", B "/a/proc", 0, BIND | REC, 0), 0);
        check("pivot", pivot(B "/a", B "/a/old"), 0);
        chdir("/"); check("old away", umount("/old", DETACH), 0);
        IN_CHILD("probe", {
            check("userns", unshare(NEWUSER), 0);
            check("deny", put("/proc/self/setgroups", "deny", 0), 0);
            check("gid", put("/proc/self/gid_map", "0 0 1\n", 0), 0);
            check("uid", put("/proc/self/uid_map", "0 0 1\n", 0), 0);
            unsigned h[2] = { 0x20080522, 0 }, d[6] = {0};
            check("drop capabilities", syscall3(SYS_capset, h, d, 0), 0);
            check("and again", unshare(NEWUSER), 0);
        });
        long pid = clone(NEWUSER | NEWPID | NEWNET);
        if (pid == 0) {
            fails = 0;
            check("pid 1", getpid(), 1);
            put("/proc/self/setgroups", "deny", 0); put("/proc/self/gid_map", "0 0 1\n", 0);
            check("map", put("/proc/self/uid_map", "0 0 1\n", 0), 0);
            /* A child sharing our root moves it to a directory that goes with it. */
            long k = clone(FS);
            if (k == 0) exit(syscall3(161, "/proc/self/fdinfo/", 0, 0) == 0 && chdir("/") == 0 ? 0 : 1);
            check("chroot by a child", reap(k), 0);
            check("nothing left", opens("/proc", O_RDONLY) < 0, 1);
            exit(fails ? 1 : 0);
        }
        check("zygote", reap(pid), 0);
    });
}

/* Join another process's namespaces. */
static void join(void) {
    int a[2], b[2]; char c, p[64] = "/proc/", n[24]; int k = 0;
    pipe(a); pipe(b);
    long pid = fork();
    if (pid == 0) {
        enter(NEWNS);
        mount("t", B "/a", "tmpfs", 0, 0); put(B "/a/joined", "x", O_CREAT);
        write(b[1], "x", 1); read(a[0], &c, 1); exit(0);
    }
    read(b[0], &c, 1);
    for (long v = pid; v; v /= 10) n[k++] = '0' + v % 10;
    int e = strlen(p); while (k) p[e++] = n[--k];
    IN_CHILD("join", {
        strcpy(p + e, "/ns/user"); int u = open(p, O_RDONLY, 0);
        strcpy(p + e, "/ns/mnt"); int m = open(p, O_RDONLY, 0);
        check("mnt first", syscall3(SYS_setns, m, NEWNS, 0), -EPERM);
        check("user", syscall3(SYS_setns, u, NEWUSER, 0), 0);
        check("root there", getuid(), 0);
        check("mnt", syscall3(SYS_setns, m, 0, 0), 0);
        check("sees its mounts", exists(B "/a/joined"), 1);
    });
    write(a[1], "x", 1); reap(pid);
    close(a[0]); close(a[1]); close(b[0]); close(b[1]);
}

static void fdinfo(void) {
    int fd = open(B "/lib/file", O_RDONLY | 0x80000, 0); char c;
    read(fd, &c, 1); dup2(fd, 77);
    check("fdinfo of a copy", has(get("/proc/self/fdinfo/77"), "pos:\t1\nflags:\t0") && has(buf, "\nmnt_id:\t") && !has(buf, "flags:\t02"), 1);
    char p[64]; number(strcpy(p, "/proc/self/fdinfo/") + 18, fd);
    check("close-on-exec", has(get(p), "flags:\t02"), 1);
    close(77); close(fd);
    check("closed", exists("/proc/self/fdinfo/77"), 0);
}

static void close_range(void) {
    int p[2]; pipe(p);
    for (int fd = 50; fd < 60; fd++) dup2(1, fd);
    check("bad range", syscall3(SYS_close_range, 60, 50, 0), -EINVAL);
    check("bad flags", syscall3(SYS_close_range, 50, 60, 1), -EINVAL);
    check("cloexec", syscall3(SYS_close_range, 50, 51, 4), 0);
    check("is cloexec", syscall3(SYS_fcntl, 51, 1, 0), 1);
    check("52 isn't", syscall3(SYS_fcntl, 52, 1, 0), 0);
    check("close", syscall3(SYS_close_range, 52, 55, 0), 0);
    check("closed", syscall3(SYS_fcntl, 55, 1, 0), -EBADF);
    check("56 open", syscall3(SYS_fcntl, 56, 1, 0), 0);
    /* A shared table: the child's unshared copy closes, ours doesn't. */
    long pid = clone(0x400);
    if (pid == 0) exit(syscall3(SYS_close_range, 50, ~0u, 2) != 0 || syscall3(SYS_fcntl, 59, 1, 0) != -EBADF);
    check("unshare", reap(pid), 0);
    check("still open here", syscall3(SYS_fcntl, 59, 1, 0), 0);
    check("rest", syscall3(SYS_close_range, 50, ~0u, 0), 0);
    check("rest closed", syscall3(SYS_fcntl, 59, 1, 0), -EBADF);
    close(p[0]); close(p[1]);
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "nocaps") == 0) { check("not root: no capabilities", eff_low(), 0); return fails; }
    if (argc > 1 && strcmp(argv[1], "caps") == 0) { check("root: capabilities", eff_low() != 0, 1); return fails; }
    if (getuid() == 0) {
        syscall3(SYS_setgroups, 0, 0, 0); syscall3(SYS_setresgid, 1000, 1000, 1000); syscall3(SYS_setresuid, 1000, 1000, 1000);
    }
    mkdir(B, 0755); mkdir(B "/a", 0755); mkdir(B "/lib", 0755);
    put(B "/mine", "x", O_CREAT); put(B "/lib/file", "x", O_CREAT);
    IN_CHILD("user_ns", user_ns());
    map_by_parent();
    IN_CHILD("mounts", mounts());
    remove_elsewhere();
    sandbox();
    IN_CHILD("pid_ns", pid_ns());
    chromium();
    join();
    close_range();
    fdinfo();
    unlink(B "/lib/file"); unlink(B "/mine"); rmdir(B "/lib"); rmdir(B "/a");
    check("clean up", rmdir(B), 0);
    if (!fails) print("nstest: ok\n");
    return fails ? 1 : 0;
}
