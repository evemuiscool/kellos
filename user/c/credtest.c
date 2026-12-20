/* Credentials, capabilities and signal permissions (what Trinity's children rely on when
 * they drop to nobody): set*id rules, supplementary groups, capget/capset, personality,
 * and an unprivileged process not being able to signal root's processes. */
#include "sys.h"

#define SYS_setuid 105
#define SYS_setgroups 116
#define SYS_getgroups 115
#define SYS_setresuid 117
#define SYS_getresuid 118
#define SYS_setresgid 119
#define SYS_getresgid 120
#define SYS_setreuid 113
#define SYS_setfsuid 122
#define SYS_capget 125
#define SYS_capset 126
#define SYS_personality 135
#define EPERM 1
#define ESRCH 3
#define EINVAL 22
#define NOBODY 65534

struct cap_hdr { unsigned int version; int pid; };
struct cap_data { unsigned int effective, permitted, inheritable; };

static int fails;
static void check(const char *what, long got, long want) {
    if (got == want) return;
    print("FAIL "); print(what); print(": got "); print_num(got); print(", want "); print_num(want); print("\n");
    fails++;
}

/* The child: drop to nobody and check what that allows. */
static int child(long parent) {
    /* Capabilities follow the effective uid: off when it leaves 0, back when it returns. */
    struct cap_hdr h0 = {0x20080522, 0};
    struct cap_data c0[2];
    check("seteuid nobody", syscall3(SYS_setresuid, -1, NOBODY, -1), 0);
    check("capget", syscall3(SYS_capget, &h0, c0, 0), 0);
    check("effective caps off with euid nobody", c0[0].effective, 0);
    check("permitted caps kept (real uid 0)", c0[0].permitted, 0xffffffffu);
    check("seteuid 0 again", syscall3(SYS_setresuid, -1, 0, -1), 0);
    check("capget", syscall3(SYS_capget, &h0, c0, 0), 0);
    check("effective caps back with euid 0", c0[0].effective, 0xffffffffu);
    unsigned int g[3] = {7, 5, 9}, back[8] = {0};
    check("setgroups", syscall3(SYS_setgroups, 3, g, 0), 0);
    check("getgroups count", syscall3(SYS_getgroups, 0, 0, 0), 3);
    check("getgroups too small", syscall3(SYS_getgroups, 2, back, 0), -EINVAL);
    check("getgroups", syscall3(SYS_getgroups, 8, back, 0), 3);
    check("groups sorted", back[0] * 100 + back[1] * 10 + back[2], 579);
    check("setresgid nobody", syscall3(SYS_setresgid, NOBODY, NOBODY, NOBODY), 0);
    /* Real and saved stay root for now: the effective id can come back. */
    check("setresuid -1 nobody -1", syscall3(SYS_setresuid, -1, NOBODY, -1), 0);
    check("getuid (real still 0)", getuid(), 0);
    check("setreuid back to root", syscall3(SYS_setreuid, -1, 0, 0), 0);
    check("setresuid nobody x3", syscall3(SYS_setresuid, NOBODY, NOBODY, NOBODY), 0);
    unsigned int r = 1, e = 1, s = 1;
    check("getresuid", syscall3(SYS_getresuid, &r, &e, &s), 0);
    check("ruid", r, NOBODY); check("euid", e, NOBODY); check("suid", s, NOBODY);
    check("getuid", getuid(), NOBODY);
    check("setuid(0) now refused", syscall3(SYS_setuid, 0, 0, 0), -EPERM);
    check("setresuid(0) refused", syscall3(SYS_setresuid, 0, -1, -1), -EPERM);
    check("setgroups refused", syscall3(SYS_setgroups, 0, 0, 0), -EPERM);
    check("setfsuid(0) ignored, returns old", syscall3(SYS_setfsuid, 0, 0, 0), NOBODY);
    check("setfsuid(-1) query", syscall3(SYS_setfsuid, -1, 0, 0), NOBODY);
    /* Signals: root's processes are out of reach, our own are not. */
    check("kill(root parent, 0)", kill(parent, 0), -EPERM);
    check("kill(root parent, SIGKILL)", kill(parent, SIGKILL), -EPERM);
    check("kill(self, 0)", kill(getpid(), 0), 0);
    check("kill(-1, SIGKILL) (nothing to hit; Linux returns 0)", kill(-1, SIGKILL), 0);
    check("kill(no such pid)", kill(999999, 0), -ESRCH);
    /* A process of our own uid can be signalled. */
    long g2 = fork();
    if (g2 == 0) { struct timespec t = {1, 0}; for (;;) nanosleep(&t); }
    check("kill(own child, SIGKILL)", kill(g2, SIGKILL), 0);
    int st = 0;
    check("wait own child", wait4(g2, &st, 0, 0), g2);
    check("own child killed", WTERMSIG(st), SIGKILL);
    /* Capabilities: leaving uid 0 entirely took them all away (Linux's rule without
     * PR_SET_KEEPCAPS); capset lowers, never raises. */
    struct cap_hdr h = {0x20080522, 0};
    struct cap_data d[2];
    check("capget", syscall3(SYS_capget, &h, d, 0), 0);
    check("caps gone after setresuid(nobody)", d[0].effective | d[0].permitted, 0);
    struct cap_data none[2] = {{0, 0, 0}, {0, 0, 0}};
    check("capset empty", syscall3(SYS_capset, &h, none, 0), 0);
    check("capget again", syscall3(SYS_capget, &h, d, 0), 0);
    check("caps now empty", d[0].effective | d[0].permitted | d[1].effective | d[1].permitted, 0);
    struct cap_data one[2] = {{1, 1, 0}, {0, 0, 0}};
    check("capset raise refused", syscall3(SYS_capset, &h, one, 0), -EPERM);
    struct cap_hdr bad = {0x12345678, 0};
    check("capget bad version", syscall3(SYS_capget, &bad, d, 0), -EINVAL);
    check("bad version rewritten", bad.version, 0x20080522);
    check("personality query", syscall3(SYS_personality, 0xffffffff, 0, 0), 0);
    return fails ? 1 : 0;
}

int main(void) {
    check("getuid", getuid(), 0);
    long parent = getpid(), pid = fork();
    if (pid == 0) exit(child(parent));
    int st = 0;
    check("wait", wait4(pid, &st, 0, 0), pid);
    check("child exit status", WIFEXITED(st) ? WEXITSTATUS(st) : 100 + WTERMSIG(st), 0);
    /* Root, again in the parent: the child's ids were its own. */
    check("parent still root", getuid(), 0);
    print(fails ? "credtest: FAILED\n" : "credtest: ok\n");
    return fails ? 1 : 0;
}
