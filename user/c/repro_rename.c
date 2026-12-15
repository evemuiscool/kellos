/* Syzkaller regression: rename of something onto a directory that contains it locked that
 * directory twice (as the source's parent and as the target) and panicked the kernel.
 * Linux: ENOTEMPTY. And a hang found next to it: rename locked its two directories by
 * address, unlink and rmdir lock the parent first, so the two could deadlock.
 * Passes if every call returns Linux's answer and the race finishes. */
#include "sys.h"

#define SYS_rename 82
#define SYS_renameat2 316
#define AT_FDCWD -100
#define NOREPLACE 1
#define EXCHANGE 2
#define EEXIST 17
#define EINVAL 22
#define ENOTEMPTY 39
#define T "/tmp/repro_rename"

static int fails;
static void check(const char *what, long r, long want) {
    if (r == want) return;
    print("repro_rename: FAIL "); print(what); print(": "); print_num(r); print(", want "); print_num(want); print("\n"); fails++;
}
static long ren(const char *a, const char *b, long flags) { return syscall6(SYS_renameat2, AT_FDCWD, (long)a, AT_FDCWD, (long)b, flags, 0); }

static void path(char *p, const char *dir, long n, const char *rest) {
    strcpy(p, dir);
    char d[3] = { '/', (char)('a' + n), 0 };
    strcat(p, d); strcat(p, rest);
}

int main(void) {
    mkdir(T, 0755); mkdir(T "/a", 0755); mkdir(T "/a/a", 0755); mkdir(T "/a/a/c", 0755);
    close(open(T "/a/f", O_RDWR | O_CREAT, 0644));
    check("dir onto its parent", ren(T "/a/a", T "/a", 0), -ENOTEMPTY);
    check("file onto its parent", ren(T "/a/f", T "/a", 0), -ENOTEMPTY);
    check("dir onto its grandparent", ren(T "/a/a/c", T "/a", 0), -ENOTEMPTY);
    check("no replace", ren(T "/a/a", T "/a", NOREPLACE), -EEXIST);
    check("exchange with its parent", ren(T "/a/a", T "/a", EXCHANGE), -EINVAL);
    check("dir into itself", ren(T "/a", T "/a/new", 0), -EINVAL);
    check("dir onto its child", ren(T "/a", T "/a/a", 0), -EINVAL);
    check("onto an empty dir", (mkdir(T "/e", 0755), ren(T "/a/a/c", T "/e", 0)), 0);

    /* Move files between a directory and its children both ways, while another process
       removes and makes the children. Several, so that both address orders occur. */
    char p[128], q[128];
    mkdir(T "/r", 0755);
    for (long n = 0; n < 8; n++) { path(p, T "/r", n, ""); mkdir(p, 0755); }
    for (int who = 0; who < 3; who++) {
        if (fork() != 0) continue;
        for (long i = 0; i < 20000; i++) {
            long n = i % 8;
            if (who == 0) { path(p, T "/r", n, ""); rmdir(p); mkdir(p, 0755); continue; }
            path(p, T "/r", n, who == 1 ? "x" : "y"); path(q, T "/r", n, who == 1 ? "/x" : "/y");
            if (i % 16 < 8) { close(open(p, O_RDWR | O_CREAT, 0644)); ren(p, q, 0); }
            else if (ren(q, p, 0) == 0) unlink(p);
        }
        exit(0);
    }
    for (int i = 0; i < 3; i++) { int st = 0; wait4(-1, &st, 0, 0); check("race child", st, 0); }
    if (fails) return 1;
    print("repro_rename: ok\n");
    return 0;
}
