/* VFS semantics, one check per run: vfstest <test> [dir]
 * dir is where to make files (/tmp: tmpfs, /disk: ext2). Prints "ok <test>" and
 * exits 0, or prints what went wrong and exits 1. */
#include "sys.h"

#define SYS_lseek 8
#define SYS_pread64 17
#define SYS_fsync 74
#define SYS_rename 82
#define SYS_symlink 88
#define SYS_readlink 89
#define SYS_mknod 133
#define SYS_statfs 137
#define SYS_sync 162
#define SYS_mount 165
#define SYS_umount2 166
#define SYS_renameat2 316
#define AT_FDCWD -100
#define RENAME_NOREPLACE 1
#define RENAME_EXCHANGE 2
#define O_EXCL 0200
#define S_IFIFO 0010000
#define EEXIST 17
#define ELOOP 40
#define EBUSY 16

static long lseek(int fd, long off, int whence) { return syscall3(SYS_lseek, fd, off, whence); }
static long pread(int fd, void *b, long n, long off) { return syscall6(SYS_pread64, fd, (long)b, n, off, 0, 0); }
static int fstat(int fd, struct stat *s) { return syscall3(SYS_fstat, fd, s, 0); }
static int rename(const char *a, const char *b) { return syscall3(SYS_rename, a, b, 0); }
static int renameat2(const char *a, const char *b, int fl) { return syscall6(SYS_renameat2, AT_FDCWD, (long)a, AT_FDCWD, (long)b, fl, 0); }
static int symlink(const char *t, const char *p) { return syscall3(SYS_symlink, t, p, 0); }
static int mknod(const char *p, int mode, long dev) { return syscall3(SYS_mknod, p, mode, dev); }
static int fsync(int fd) { return syscall3(SYS_fsync, fd, 0, 0); }
static int mount(const char *src, const char *tgt, const char *type) { return syscall6(SYS_mount, (long)src, (long)tgt, (long)type, 0, 0, 0); }
static int umount(const char *tgt) { return syscall3(SYS_umount2, tgt, 0, 0); }
struct statfs { long f_type, f_bsize; unsigned long f_blocks, f_bfree, f_bavail, f_files, f_ffree; long f_fsid, f_namelen, f_frsize, f_flags, f_spare[4]; };
static int statfs(const char *p, struct statfs *s) { return syscall3(SYS_statfs, p, s, 0); }

static const char *test;
static char path_buf[4][256];

static int fail(const char *what, long v) {
    print("FAIL "); print(test); print(": "); print(what); print(" ("); print_num(v); print(")\n");
    return 1;
}
#define CHECK(c, what, v) do { if (!(c)) return fail(what, (long)(v)); } while (0)

static char *P(int slot, const char *dir, const char *name) {
    char *b = path_buf[slot]; strcpy(b, dir); strcat(b, "/"); strcat(b, name); return b;
}
static int memeq(const char *a, const char *b, long n) { while (n--) if (*a++ != *b++) return 0; return 1; }
static int put_file(const char *p, const char *data) {
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return fd;
    write(fd, data, strlen(data)); close(fd); return 0;
}
static long get_file(const char *p, char *buf, long n) {
    int fd = open(p, O_RDONLY, 0);
    if (fd < 0) return fd;
    long r = read(fd, buf, n); close(fd); return r;
}
static int waitchild(long pid) { int st = 0; wait4(pid, &st, 0, 0); return WIFEXITED(st) ? WEXITSTATUS(st) : 128; }

/* dup and fork share the open file description, and with it the offset. */
static int t_dupfork(const char *d) {
    char *f = P(0, d, "dupfork");
    int fd = open(f, O_RDWR | O_CREAT | O_TRUNC, 0644);
    CHECK(fd >= 0, "open", fd);
    write(fd, "abc", 3);
    int fd2 = syscall3(32 /* dup */, fd, 0, 0);
    long pid = fork();
    if (pid == 0) { write(fd2, "def", 3); exit(0); }
    CHECK(waitchild(pid) == 0, "child", 0);
    write(fd, "ghi", 3);
    CHECK(lseek(fd2, 0, 1) == 9, "shared offset", lseek(fd2, 0, 1));
    char b[16]; long n = pread(fd, b, 16, 0);
    CHECK(n == 9 && memeq(b, "abcdefghi", 9), "contents", n);
    close(fd); close(fd2); unlink(f);
    return 0;
}

/* O_APPEND from two processes with separate descriptions: no write lost or torn. */
static int t_append(const char *d) {
    char *f = P(0, d, "append");
    unlink(f);
    long pid = fork();
    int fd = open(f, O_WRONLY | O_CREAT | O_APPEND, 0644);
    if (fd < 0) { if (pid == 0) exit(1); return fail("open", fd); }
    const char *line = pid == 0 ? "child-ln\n" : "paren-ln\n";
    for (int i = 0; i < 300; i++) write(fd, line, 9);
    close(fd);
    if (pid == 0) exit(0);
    CHECK(waitchild(pid) == 0, "child", 0);
    struct stat st; stat(f, &st);
    CHECK(st.st_size == 600 * 9, "size", st.st_size);
    static char buf[600 * 9];
    CHECK(get_file(f, buf, sizeof buf) == sizeof buf, "read", 0);
    int c = 0, p = 0;
    for (int i = 0; i < 600; i++) {
        if (memeq(buf + i * 9, "child-ln\n", 9)) c++;
        else if (memeq(buf + i * 9, "paren-ln\n", 9)) p++;
        else return fail("torn line at", i);
    }
    CHECK(c == 300 && p == 300, "line counts", c);
    unlink(f);
    return 0;
}

/* An unlinked file lives until its last close; on ext2 its blocks come back then. */
static int t_unlinkopen(const char *d) {
    char *f = P(0, d, "unlinkme");
    struct statfs s0, s1, s2;
    /* tmpfs counts free RAM: fault in our own buffers (bss is allocated on first touch)
     * before taking the first count. */
    static char big[256 * 1024], back[256 * 1024];
    for (unsigned i = 0; i < sizeof big; i++) big[i] = (char)(i * 7);
    for (unsigned i = 0; i < sizeof back; i += 4096) back[i] = 0;
    syscall3(SYS_sync, 0, 0, 0);
    CHECK(statfs(d, &s0) == 0, "statfs", 0);
    int fd = open(f, O_RDWR | O_CREAT | O_TRUNC, 0644);
    CHECK(fd >= 0, "open", fd);
    CHECK(write(fd, big, sizeof big) == sizeof big, "write", 0);
    fsync(fd);
    CHECK(unlink(f) == 0, "unlink", 0);
    struct stat st;
    CHECK(stat(f, &st) == -ENOENT, "name still there", 0);
    CHECK(fstat(fd, &st) == 0 && st.st_nlink == 0, "nlink after unlink", st.st_nlink);
    statfs(d, &s1);
    CHECK(pread(fd, back, sizeof back, 0) == sizeof back && memeq(back, big, sizeof big), "data after unlink", 0);
    CHECK(write(fd, "more", 4) == 4, "write after unlink", 0);
    close(fd);
    syscall3(SYS_sync, 0, 0, 0);
    statfs(d, &s2);
    if (s0.f_blocks) {
        CHECK(s1.f_bfree < s0.f_bfree, "blocks in use while open", s1.f_bfree);
        CHECK(s2.f_bfree == s0.f_bfree, "blocks freed at close (free before/after)", (long)s0.f_bfree - (long)s2.f_bfree);
    }
    return 0;
}

/* rename over an existing file: the name moves atomically, the old file lives on
 * through its open descriptor. */
static int t_renameover(const char *d) {
    char *a = P(0, d, "ra"), *b = P(1, d, "rb");
    put_file(a, "AAA"); put_file(b, "BBB");
    int fd = open(b, O_RDONLY, 0);
    CHECK(rename(a, b) == 0, "rename", 0);
    char buf[8] = {0};
    CHECK(get_file(b, buf, 8) == 3 && memeq(buf, "AAA", 3), "new contents", 0);
    struct stat st; CHECK(stat(a, &st) == -ENOENT, "old name gone", 0);
    CHECK(read(fd, buf, 8) == 3 && memeq(buf, "BBB", 3), "replaced file via fd", 0);
    close(fd); unlink(b);
    return 0;
}

static int t_renameat2(const char *d) {
    char *a = P(0, d, "xa"), *b = P(1, d, "xb");
    put_file(a, "one"); put_file(b, "two");
    CHECK(renameat2(a, b, RENAME_NOREPLACE) == -EEXIST, "NOREPLACE over existing", 0);
    CHECK(renameat2(a, b, RENAME_EXCHANGE) == 0, "EXCHANGE", 0);
    char buf[8];
    CHECK(get_file(a, buf, 8) == 3 && memeq(buf, "two", 3), "a after exchange", 0);
    CHECK(get_file(b, buf, 8) == 3 && memeq(buf, "one", 3), "b after exchange", 0);
    unlink(b);
    CHECK(renameat2(a, b, RENAME_NOREPLACE) == 0, "NOREPLACE to free name", 0);
    CHECK(renameat2(a, b, RENAME_EXCHANGE) == -ENOENT, "EXCHANGE with missing", 0);
    unlink(b);
    return 0;
}

static int t_symloop(const char *d) {
    char *l1 = P(0, d, "loop1"), *l2 = P(1, d, "loop2");
    unlink(l1); unlink(l2);
    CHECK(symlink(l2, l1) == 0 && symlink(l1, l2) == 0, "symlink", 0);
    int fd = open(l1, O_RDONLY, 0);
    CHECK(fd == -ELOOP, "open of a loop", fd);
    /* A chain of 40 links resolves; 41 does not. */
    char name[64], prev[64];
    put_file(P(2, d, "chain0"), "end");
    for (int i = 1; i <= 41; i++) {
        strcpy(name, "chain"); char n[8]; int k = 0, v = i; char t[8]; do t[k++] = '0' + v % 10; while (v /= 10); for (int j = 0; j < k; j++) n[j] = t[k - 1 - j]; n[k] = 0; strcat(name, n);
        strcpy(prev, "chain"); v = i - 1; k = 0; do t[k++] = '0' + v % 10; while (v /= 10); for (int j = 0; j < k; j++) n[j] = t[k - 1 - j]; n[k] = 0; strcat(prev, n);
        symlink(prev, P(3, d, name));
    }
    char buf[8];
    CHECK(get_file(P(0, d, "chain40"), buf, 8) == 3, "40 links", 0);
    CHECK(get_file(P(0, d, "chain41"), buf, 8) == -ELOOP, "41 links", get_file(P(0, d, "chain41"), buf, 8));
    return 0;
}

/* ".." at a mount root goes to the parent mount, and back down works. */
static int t_dotdot(const char *d) {
    struct stat root, disk, up, down;
    stat("/", &root); stat("/disk", &disk);
    CHECK(disk.st_dev != root.st_dev, "/disk is a mount", 0);
    CHECK(stat("/disk/..", &up) == 0 && up.st_ino == root.st_ino && up.st_dev == root.st_dev, "/disk/.. is /", up.st_ino);
    CHECK(stat("/disk/../disk/.", &down) == 0 && down.st_dev == disk.st_dev && down.st_ino == disk.st_ino, "back down", 0);
    CHECK(chdir("/disk") == 0 && chdir("..") == 0, "chdir", 0);
    char cwd[64]; getcwd(cwd, sizeof cwd);
    CHECK(streq(cwd, "/"), "cwd after /disk/..", 0);
    CHECK(stat("/..", &up) == 0 && up.st_ino == root.st_ino, "/.. is /", 0);
    stat("/proc", &disk);
    CHECK(stat("/proc/..", &up) == 0 && up.st_ino == root.st_ino && up.st_dev == root.st_dev, "/proc/..", 0);
    return 0;
}

static int t_cwdrename(const char *d) {
    char *a = P(0, d, "cwd1"), *b = P(1, d, "cwd2"), *sub = P(2, d, "cwd1/sub");
    mkdir(a, 0755); mkdir(sub, 0755);
    CHECK(chdir(sub) == 0, "chdir", 0);
    CHECK(rename(a, b) == 0, "rename parent", 0);
    char cwd[256], want[256];
    CHECK(getcwd(cwd, sizeof cwd) > 0, "getcwd", 0);
    strcpy(want, b); strcat(want, "/sub");
    if (!streq(cwd, want)) { print(cwd); print("\n"); return fail("cwd after rename", 0); }
    CHECK(put_file("here", "x") == 0, "create in cwd", 0);
    char buf[4]; CHECK(get_file(P(3, d, "cwd2/sub/here"), buf, 4) == 1, "file via new name", 0);
    unlink("here"); chdir("/"); rmdir(P(2, d, "cwd2/sub")); rmdir(b);
    return 0;
}

/* getdents64 while the directory changes: entries never seen twice, every entry
 * that exists throughout is seen. */
static int t_readdir(const char *d) {
    char *dir = P(0, d, "rd");
    mkdir(dir, 0755);
    char name[300];
    for (int i = 0; i < 200; i++) { strcpy(name, dir); strcat(name, "/f"); char n[8] = {'0' + i / 100, '0' + i / 10 % 10, '0' + i % 10, 0}; strcat(name, n); put_file(name, ""); }
    int fd = open(dir, O_RDONLY | O_DIRECTORY, 0);
    CHECK(fd >= 0, "opendir", fd);
    static unsigned char seen[200], extra_seen;
    char buf[512]; int round = 0;
    for (;;) {
        long n = getdents64(fd, buf, sizeof buf);
        CHECK(n >= 0, "getdents64", n);
        if (n == 0) break;
        for (long off = 0; off < n;) {
            struct dirent64 *e = (struct dirent64 *)(buf + off);
            if (e->d_name[0] == 'f' && e->d_name[4] == 0) {
                int i = (e->d_name[1] - '0') * 100 + (e->d_name[2] - '0') * 10 + (e->d_name[3] - '0');
                CHECK(seen[i] == 0, "entry seen twice", i);
                seen[i] = 1;
            } else if (e->d_name[0] == 'g') extra_seen++;
            off += e->d_reclen;
        }
        if (round++ == 1) {
            /* Change the directory mid-listing: delete the odd files >= 100, add 100 new. */
            for (int i = 101; i < 200; i += 2) { strcpy(name, dir); strcat(name, "/f"); char n[8] = {'0' + i / 100, '0' + i / 10 % 10, '0' + i % 10, 0}; strcat(name, n); unlink(name); }
            for (int i = 0; i < 100; i++) { strcpy(name, dir); strcat(name, "/g"); char n[8] = {'0' + i / 10, '0' + i % 10, 0}; strcat(name, n); put_file(name, ""); }
        }
    }
    for (int i = 0; i < 200; i++) {
        int survived = i < 100 || i % 2 == 0;
        if (survived && !seen[i]) return fail("surviving entry missed", i);
    }
    close(fd);
    return 0;
}

/* Two descriptions of one file see each other's writes at once. */
static int t_twofds(const char *d) {
    char *f = P(0, d, "twofds");
    int a = open(f, O_RDWR | O_CREAT | O_TRUNC, 0644), b = open(f, O_RDWR, 0);
    CHECK(a >= 0 && b >= 0, "open", a);
    write(a, "hello", 5);
    char buf[8];
    CHECK(read(b, buf, 8) == 5 && memeq(buf, "hello", 5), "b sees a's write", 0);
    CHECK(write(b, "XY", 2) == 2, "write b", 0);
    CHECK(pread(a, buf, 8, 0) == 7 && memeq(buf, "helloXY", 7), "a sees b's write", 0);
    struct stat sa, sb; fstat(a, &sa); fstat(b, &sb);
    CHECK(sa.st_size == 7 && sa.st_ino == sb.st_ino, "same inode", 0);
    close(a); close(b); unlink(f);
    return 0;
}

static int t_fifo(const char *d) {
    char *f = P(0, d, "fifo");
    unlink(f);
    CHECK(mknod(f, S_IFIFO | 0644, 0) == 0, "mkfifo", 0);
    struct stat st; stat(f, &st);
    CHECK((st.st_mode & 0170000) == S_IFIFO, "mode", st.st_mode);
    long pid = fork();
    if (pid == 0) {
        int w = open(f, O_WRONLY, 0); /* blocks until the reader opens */
        if (w < 0) exit(2);
        for (int i = 0; i < 100; i++) write(w, "0123456789", 10);
        close(w); exit(0);
    }
    int r = open(f, O_RDONLY, 0);
    CHECK(r >= 0, "open reader", r);
    static char buf[2000]; long total = 0, n;
    while ((n = read(r, buf + total, sizeof buf - total)) > 0) total += n;
    CHECK(total == 1000, "bytes through fifo", total);
    CHECK(memeq(buf + 990, "0123456789", 10), "contents", 0);
    close(r);
    CHECK(waitchild(pid) == 0, "writer", 0);
    unlink(f);
    return 0;
}

/* umount /disk, mount the same device elsewhere, find the data, put it back. */
static int t_mount(const char *d) {
    static char m[4096];
    long n = get_file("/proc/mounts", m, sizeof m - 1);
    CHECK(n > 0, "read /proc/mounts", n);
    m[n] = 0;
    char dev[64] = {0};
    for (char *l = m; *l;) {
        char *e = l; while (*e && *e != '\n') e++;
        char *sp = l; while (sp < e && *sp != ' ') sp++;
        if (e - sp > 7 && memeq(sp, " /disk ", 7)) { long k = sp - l; for (long j = 0; j < k; j++) dev[j] = l[j]; dev[k] = 0; }
        l = *e ? e + 1 : e;
    }
    CHECK(dev[0] == '/', "find /disk in /proc/mounts", 0);
    CHECK(put_file("/disk/persist.txt", "survives remount") == 0, "write", 0);
    int busy = open("/disk/persist.txt", O_RDONLY, 0);
    CHECK(umount("/disk") == -EBUSY, "umount while a file is open", 0);
    close(busy);
    CHECK(umount("/disk") == 0, "umount", 0);
    struct stat st;
    CHECK(stat("/disk/persist.txt", &st) == -ENOENT, "gone after umount", 0);
    mkdir("/tmp/mnt", 0755);
    CHECK(mount(dev, "/tmp/mnt", "ext2") == 0, "mount elsewhere", 0);
    char buf[32] = {0};
    CHECK(get_file("/tmp/mnt/persist.txt", buf, 32) == 16 && memeq(buf, "survives remount", 16), "data after remount", 0);
    /* Mounted twice, it is one filesystem: each place sees at once what the other wrote. */
    mkdir("/tmp/mnt2", 0755);
    CHECK(syscall6(SYS_mount, (long)dev, (long)"/tmp/mnt2", (long)"ext2", 1 /* MS_RDONLY */, 0, 0) == -EBUSY, "read-only beside read-write", 0);
    CHECK(mount(dev, "/tmp/mnt2", "ext2") == 0, "mount twice", 0);
    CHECK(put_file("/tmp/mnt2/twice.txt", "one filesystem") == 0, "write in the second", 0);
    CHECK(get_file("/tmp/mnt/twice.txt", buf, 32) == 14 && memeq(buf, "one filesystem", 14), "read in the first", 0);
    CHECK(unlink("/tmp/mnt/twice.txt") == 0 && stat("/tmp/mnt2/twice.txt", &st) == -ENOENT, "removed in both", 0);
    CHECK(umount("/tmp/mnt2") == 0, "umount the second", 0);
    unlink("/tmp/mnt/persist.txt");
    CHECK(umount("/tmp/mnt") == 0, "umount 2", 0);
    CHECK(mount(dev, "/disk", "ext2") == 0, "mount back", 0);
    CHECK(stat("/disk/persist.txt", &st) == -ENOENT, "unlink persisted", 0);
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) { print("usage: vfstest <test> [dir]\n"); return 2; }
    test = argv[1];
    const char *d = argc > 2 ? argv[2] : "/tmp";
    static const struct { const char *n; int (*f)(const char *); } T[] = {
        {"dupfork", t_dupfork}, {"append", t_append}, {"unlinkopen", t_unlinkopen},
        {"renameover", t_renameover}, {"renameat2", t_renameat2}, {"symloop", t_symloop},
        {"dotdot", t_dotdot}, {"cwdrename", t_cwdrename}, {"readdir", t_readdir},
        {"twofds", t_twofds}, {"fifo", t_fifo}, {"mount", t_mount},
    };
    for (unsigned i = 0; i < sizeof T / sizeof T[0]; i++) {
        if (streq(T[i].n, test)) {
            int r = T[i].f(d);
            if (r == 0) { print("ok "); print(test); print(" "); print(d); print("\n"); }
            return r;
        }
    }
    print("unknown test\n");
    return 2;
}
