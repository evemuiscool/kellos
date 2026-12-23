/* File permission checks: permtest <dir>
 * Root sets up files and directories under <dir>/perm (tmpfs /tmp or ext2 /disk), checks
 * what root itself may do, then a child drops to uid/gid 1000 and checks what that
 * allows: mode bits, search permission, directory write permission, the sticky bit,
 * set-group-ID directories, chmod/chown/utimes rules, access() with the real ids,
 * capabilities going away with uid 0, set-user-ID programs (and AT_SECURE), and writes
 * clearing set-user-ID. Prints "permtest: ok" and exits 0, or prints the failures. */
#include "sys.h"

#define SYS_stat 4
#define SYS_fstat 5
#define SYS_access 21
#define SYS_rename 82
#define SYS_link 86
#define SYS_symlink 88
#define SYS_chmod 90
#define SYS_chown 92
#define SYS_geteuid 107
#define SYS_getgid 104
#define SYS_getegid 108
#define SYS_setgroups 116
#define SYS_setresuid 117
#define SYS_setresgid 119
#define SYS_capget 125
#define SYS_utime 132
#define SYS_mknod 133
#define SYS_chroot 161
#define SYS_mount 165
#define SYS_faccessat2 439
#define AT_FDCWD -100
#define AT_EACCESS 0x200
#define EPERM 1
#define EACCES 13
#define R_OK 4
#define W_OK 2
#define X_OK 1
#define USER 1000
#define GROUP 1000
#define S_IFCHR 0020000

static int fails;
static void check(const char *what, long got, long want) {
    if (got == want) return;
    print("FAIL "); print(what); print(": got "); print_num(got); print(", want "); print_num(want); print("\n");
    fails++;
}

static char pbuf[8][256];
static const char *base;
static char *P(int slot, const char *name) {
    char *b = pbuf[slot]; strcpy(b, base); strcat(b, "/perm"); if (*name) { strcat(b, "/"); strcat(b, name); } return b;
}
static int stat_(const char *p, struct stat *s) { return syscall3(SYS_stat, p, s, 0); }
static int chmod(const char *p, int m) { return syscall3(SYS_chmod, p, m, 0); }
static int chown(const char *p, long u, long g) { return syscall3(SYS_chown, p, u, g); }
static int access_(const char *p, int m) { return syscall3(SYS_access, p, m, 0); }
static unsigned mode_of(const char *p) { struct stat s; return stat_(p, &s) == 0 ? s.st_mode & 07777 : 0xdead; }
static long uid_of(const char *p) { struct stat s; return stat_(p, &s) == 0 ? (long)s.st_uid : -1; }
static long gid_of(const char *p) { struct stat s; return stat_(p, &s) == 0 ? (long)s.st_gid : -1; }
static int put(const char *p, int mode) {
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, mode);
    if (fd < 0) return fd;
    write(fd, "data", 4); close(fd); return 0;
}

/* Run as set-user-ID root by uid USER: the ids, and AT_SECURE in the auxiliary vector. */
static int suid_child(char **argv, int argc) {
    char **e = argv + argc + 1;
    while (*e) e++;
    unsigned long *aux = (unsigned long *)(e + 1), secure = 99, at_euid = 99;
    for (; aux[0]; aux += 2) { if (aux[0] == 23) secure = aux[1]; if (aux[0] == 12) at_euid = aux[1]; }
    check("suid: getuid", getuid(), USER);
    check("suid: geteuid", syscall3(SYS_geteuid, 0, 0, 0), 0);
    check("suid: AT_SECURE", secure, 1);
    check("suid: AT_EUID", at_euid, 0);
    /* Effective root again: the files root can read. */
    int fd = open(P(0, "secret"), O_RDONLY, 0);
    check("suid: euid 0 reads secret", fd >= 0, 1);
    if (fd >= 0) close(fd);
    return fails ? 1 : 0;
}

static int run_wait(char *const *argv) {
    long pid = fork();
    if (pid == 0) { execve(argv[0], argv, (char *const[]){0}); exit(120); }
    int st = 0;
    wait4(pid, &st, 0, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 100 + WTERMSIG(st);
}

/* uid/gid USER, no capabilities left. */
static int user_child(void) {
    struct stat st;
    unsigned int g[1] = {50};
    check("setgroups", syscall3(SYS_setgroups, 1, g, 0), 0);
    check("setresgid", syscall3(SYS_setresgid, GROUP, GROUP, GROUP), 0);
    check("setresuid", syscall3(SYS_setresuid, USER, USER, USER), 0);
    struct { unsigned v; int pid; } h = {0x20080522, 0};
    struct { unsigned e, p, i; } d[2];
    check("capget", syscall3(SYS_capget, &h, d, 0), 0);
    check("caps gone with uid 0", d[0].e | d[0].p | d[1].e | d[1].p, 0);

    /* Mode bits. */
    check("open 0600 root file", open(P(0, "secret"), O_RDONLY, 0), -EACCES);
    int fd = open(P(0, "pub"), O_RDONLY, 0);
    check("open 0644 for reading", fd >= 0, 1);
    if (fd >= 0) close(fd);
    check("open 0644 for writing", open(P(0, "pub"), O_WRONLY, 0), -EACCES);
    check("group bits: 0640 group 50", (fd = open(P(0, "grp"), O_RDONLY, 0)) >= 0, 1);
    if (fd >= 0) close(fd);
    check("owner bits win: 0070 owned by us is no access", open(P(0, "mine0070"), O_RDONLY, 0), -EACCES);

    /* Search permission. */
    check("stat through 0700 dir", stat_(P(0, "closed/inside"), &st), -EACCES);
    check("chdir into 0700 dir", chdir(P(0, "closed")), -EACCES);

    /* Writing a root 0755 directory. */
    check("create in 0755 dir", open(P(0, "new"), O_WRONLY | O_CREAT, 0644), -EACCES);
    check("mkdir in 0755 dir", mkdir(P(0, "newdir"), 0755), -EACCES);
    check("unlink in 0755 dir", unlink(P(0, "pub")), -EACCES);
    check("rmdir in 0755 dir", rmdir(P(0, "empty")), -EACCES);
    check("rename in 0755 dir", syscall3(SYS_rename, P(0, "pub"), P(1, "pub2"), 0), -EACCES);
    check("symlink in 0755 dir", syscall3(SYS_symlink, "x", P(0, "lnk"), 0), -EACCES);
    check("link in 0755 dir", syscall3(SYS_link, P(0, "pub"), P(1, "hard"), 0), -EACCES);
    check("mkfifo in 0755 dir", syscall3(SYS_mknod, P(0, "fifo"), 0010644, 0), -EACCES);
    check("rename out of 0777 into 0755", syscall3(SYS_rename, P(0, "open/f"), P(1, "f"), 0), -EACCES);

    /* A 0777 directory: new files are ours. */
    check("create in 0777 dir", put(P(0, "open/mine"), 0644), 0);
    {
        /* A pipe is its maker's: opened again by name, as a shell's <(...) is. */
        int p[2];
        char name[] = "/proc/self/fd/0?";
        check("pipe", pipe(p), 0);
        if (p[0] < 10) { name[14] = '0' + p[0]; name[15] = 0; } else { name[14] = '0' + p[0] / 10; name[15] = '0' + p[0] % 10; }
        fd = open(name, O_RDONLY, 0);
        check("open our own pipe by /proc/self/fd", fd >= 0, 1);
        if (fd >= 0) close(fd);
        close(p[0]); close(p[1]);
    }
    check("new file uid", uid_of(P(0, "open/mine")), USER);
    check("new file gid", gid_of(P(0, "open/mine")), GROUP);
    check("chmod own file", chmod(P(0, "open/mine"), 0600), 0);
    check("mode after chmod", mode_of(P(0, "open/mine")), 0600);
    check("chmod g+s, own group", chmod(P(0, "open/mine"), 02755), 0);
    check("g+s kept (we are in the group)", mode_of(P(0, "open/mine")), 02755);
    check("chown own file to root", chown(P(0, "open/mine"), 0, -1), -EPERM);
    check("chgrp own file to a group we're in", chown(P(0, "open/mine"), -1, 50), 0);
    check("chgrp of a non-dir drops g+s (group exec)", mode_of(P(0, "open/mine")), 0755);
    check("chgrp own file to a group we're not in", chown(P(0, "open/mine"), -1, 7), -EPERM);
    check("chmod root's file", chmod(P(0, "pub"), 0666), -EPERM);
    check("chown root's file to us", chown(P(0, "pub"), USER, -1), -EPERM);
    long times[2] = {1000, 1000};
    check("utime explicit on root's file", syscall3(SYS_utime, P(0, "pub"), times, 0), -EPERM);
    check("utime now on root's unwritable file", syscall3(SYS_utime, P(0, "pub"), 0, 0), -EACCES);
    check("utime now on root's 0666 file", syscall3(SYS_utime, P(0, "open/f"), 0, 0), 0);
    check("utime explicit on own file", syscall3(SYS_utime, P(0, "open/mine"), times, 0), 0);
    check("rename root's file inside 0777 dir", syscall3(SYS_rename, P(0, "open/f"), P(1, "open/g"), 0), 0);
    check("rename root's 0755 dir to a new parent", syscall3(SYS_rename, P(0, "open/rdir"), P(1, "open/mine_d/rdir"), 0), -EACCES);

    /* Writing clears set-user-ID. */
    check("chmod u+s own file", chmod(P(0, "open/mine"), 04755), 0);
    fd = open(P(0, "open/mine"), O_WRONLY | O_APPEND, 0);
    check("write own u+s file", fd >= 0 ? write(fd, "x", 1) : fd, 1);
    if (fd >= 0) close(fd);
    check("write cleared u+s", mode_of(P(0, "open/mine")), 0755);

    /* Sticky directory. */
    check("unlink root's file in 1777 dir", unlink(P(0, "sticky/rootf")), -EPERM);
    check("rename root's file in 1777 dir", syscall3(SYS_rename, P(0, "sticky/rootf"), P(1, "sticky/x"), 0), -EPERM);
    check("create in 1777 dir", put(P(0, "sticky/mine"), 0644), 0);
    check("unlink own file in 1777 dir", unlink(P(0, "sticky/mine")), 0);

    /* Set-group-ID directory (group 50). */
    check("create in g+s dir", put(P(0, "sgid/f"), 0644), 0);
    check("file in g+s dir gets its group", gid_of(P(0, "sgid/f")), 50);
    check("mkdir in g+s dir", mkdir(P(0, "sgid/d"), 0755), 0);
    check("dir in g+s dir: group and g+s", gid_of(P(0, "sgid/d")) * 10000 + mode_of(P(0, "sgid/d")), 50 * 10000 + 02755);

    /* access() with real ids, faccessat2 AT_EACCESS. */
    check("access R secret", access_(P(0, "secret"), R_OK), -EACCES);
    check("access R pub", access_(P(0, "pub"), R_OK), 0);
    check("access W pub", access_(P(0, "pub"), W_OK), -EACCES);
    check("access X pub", access_(P(0, "pub"), X_OK), -EACCES);
    check("access X prog", access_(P(0, "suid"), X_OK), 0);
    check("access bad mode", access_(P(0, "pub"), 8), -22);
    check("faccessat2 AT_EACCESS", syscall6(SYS_faccessat2, AT_FDCWD, (long)P(0, "secret"), R_OK, AT_EACCESS, 0, 0), -EACCES);

    /* Privileged operations. */
    check("mount", syscall6(SYS_mount, (long)"none", (long)P(0, "open"), (long)"tmpfs", 0, 0, 0), -EPERM);
    check("chroot", syscall3(SYS_chroot, P(0, "open"), 0, 0), -EPERM);
    check("mknod char device", syscall3(SYS_mknod, P(0, "open/null"), S_IFCHR | 0666, (1 << 8) | 3), -EPERM);

    /* Our own /proc entries. */
    fd = open("/proc/self/fd", O_RDONLY | O_DIRECTORY, 0);
    check("open own /proc/self/fd", fd >= 0, 1);
    if (fd >= 0) close(fd);
    check("/proc/self owner", uid_of("/proc/self/status"), USER);

    /* A set-user-ID root program, and the same on a nosuid-less copy without the bit. */
    char *sv[] = {P(2, "suid"), "suidchild", (char *)base, 0};
    check("exec u+s root program", run_wait(sv), 0);
    char *nv[] = {P(3, "nosuid"), "plainchild", (char *)base, 0};
    check("exec plain copy keeps our ids", run_wait(nv), 0);
    check("exec 0644 file", execve(P(0, "pub"), (char *const[]){P(0, "pub"), 0}, (char *const[]){0}), -EACCES);
    return fails ? 1 : 0;
}

static int copy(const char *from, const char *to, int mode) {
    int in = open(from, O_RDONLY, 0), out = open(to, O_WRONLY | O_CREAT | O_TRUNC, mode);
    if (in < 0 || out < 0) return -1;
    static char buf[65536];
    long n;
    while ((n = read(in, buf, sizeof buf)) > 0) if (write(out, buf, n) != n) return -1;
    close(in); close(out);
    return n < 0 ? -1 : 0;
}

static void rm_tree(void) {
    static const char *files[] = {"secret", "pub", "grp", "mine0070", "closed/inside", "zero", "suid", "nosuid",
        "open/mine", "open/f", "open/g", "open/mine_d/rdir", "open/rdir", "open/mine_d", "sticky/rootf", "sticky/mine",
        "sgid/f", "sgid/d", "closed", "empty", "open", "sticky", "sgid", "", 0};
    for (int i = 0; files[i]; i++) { if (unlink(P(0, files[i])) != 0) rmdir(P(0, files[i])); }
}

int main(int argc, char **argv) {
    if (argc >= 3 && streq(argv[1], "suidchild")) { base = argv[2]; return suid_child(argv, argc); }
    if (argc >= 3 && streq(argv[1], "plainchild")) {
        check("plain: euid", syscall3(SYS_geteuid, 0, 0, 0), USER);
        return fails ? 1 : 0;
    }
    base = argc > 1 ? argv[1] : "/tmp";
    rm_tree();
    check("mkdir perm", mkdir(P(0, ""), 0755), 0);
    check("chmod perm", chmod(P(0, ""), 0755), 0);
    put(P(0, "secret"), 0600);
    put(P(0, "pub"), 0644);
    put(P(0, "grp"), 0640); chown(P(0, "grp"), 0, 50);
    put(P(0, "mine0070"), 0070); chown(P(0, "mine0070"), USER, GROUP);
    put(P(0, "zero"), 0);
    mkdir(P(0, "closed"), 0700); put(P(0, "closed/inside"), 0644);
    mkdir(P(0, "empty"), 0755);
    mkdir(P(0, "open"), 0777); chmod(P(0, "open"), 0777);
    put(P(0, "open/f"), 0666); chmod(P(0, "open/f"), 0666);
    mkdir(P(0, "open/rdir"), 0755);
    mkdir(P(0, "open/mine_d"), 0777); chmod(P(0, "open/mine_d"), 0777);
    mkdir(P(0, "sticky"), 0777); chmod(P(0, "sticky"), 01777); put(P(0, "sticky/rootf"), 0666); chmod(P(0, "sticky/rootf"), 0666);
    mkdir(P(0, "sgid"), 0777); chown(P(0, "sgid"), 0, 50); chmod(P(0, "sgid"), 02777);
    check("g+s dir mode", mode_of(P(0, "sgid")), 02777);
    check("copy suid program", copy("/usr/bin/permtest", P(0, "suid"), 0755), 0);
    check("chmod u+s", chmod(P(0, "suid"), 04755), 0);
    check("u+s set", mode_of(P(0, "suid")), 04755);
    check("copy plain program", copy("/usr/bin/permtest", P(0, "nosuid"), 0755), 0);

    /* Root: DAC_OVERRIDE reads and writes anything, but executes only what has an x bit. */
    int fd = open(P(0, "zero"), O_RDWR, 0);
    check("root opens a 0000 file", fd >= 0, 1);
    if (fd >= 0) close(fd);
    check("root access R on 0000", access_(P(0, "zero"), R_OK | W_OK), 0);
    check("root access X on 0644", access_(P(0, "pub"), X_OK), -EACCES);
    check("root stat in 0700 dir", stat_(P(0, "closed/inside"), &(struct stat){0}), 0);
    check("root writing keeps u+s (CAP_FSETID)", (fd = open(P(0, "suid"), O_WRONLY | O_APPEND, 0)) >= 0 ? (int)write(fd, "", 0) : fd, 0);
    if (fd >= 0) close(fd);

    long pid = fork();
    if (pid == 0) exit(user_child());
    int st = 0;
    check("wait", wait4(pid, &st, 0, 0), pid);
    check("child exit status", WIFEXITED(st) ? WEXITSTATUS(st) : 100 + WTERMSIG(st), 0);
    check("root again in the parent", syscall3(SYS_geteuid, 0, 0, 0), 0);
    check("u+s still on the program", mode_of(P(0, "suid")), 04755);
    rm_tree();
    print(fails ? "permtest: FAILED\n" : "permtest: ok\n");
    return fails ? 1 : 0;
}
