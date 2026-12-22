/* ABI personality test (tests/abi.rs). Built twice by build.sh from this source:
 * `abitest` (unbranded: Linux) and `kabitest` (with user/kellos/note.S: Kellos).
 *   abitest                 print our personality, make a few syscalls
 *   abitest fork            ... and a forked child's personality
 *   abitest exec PROG ARGS  print our personality, then become PROG
 *   abitest forkexec PROG   a child execs PROG; then print ours again
 *   abitest sleep           sleep a second first (to be looked at in /proc)
 *   abitest sys1024         print what Kellos-only syscalls 1024, 1025 return (always checked)
 * Personality comes from the "Abi:" line of /proc/self/status. */
#include "sys.h"

static const char *name;
static int show_sys1024;


/* The value of the "Abi:" line of /proc/self/status, in buf. */
static const char *abi(char *buf, int len) {
    int fd = open("/proc/self/status", O_RDONLY, 0);
    if (fd < 0) return "<no /proc/self/status>";
    int n = 0, r;
    while (n < len - 1 && (r = read(fd, buf + n, len - 1 - n)) > 0) n += r;
    close(fd);
    buf[n] = 0;
    for (char *p = buf; *p; p++) {
        if ((p == buf || p[-1] == '\n') && p[0] == 'A' && p[1] == 'b' && p[2] == 'i' && p[3] == ':') {
            p += 4;
            while (*p == '\t' || *p == ' ') p++;
            char *e = p;
            while (*e && *e != '\n') e++;
            *e = 0;
            return p;
        }
    }
    return "<no Abi line>";
}

static void report(const char *who) {
    char buf[2048];
    print(name); print(" "); print(who); print(" abi="); print(abi(buf, sizeof buf)); print("\n");
}

/* A few ordinary syscalls through whichever table we are on. */
static int syscalls(void) {
    struct { char f[6][65]; } u;
    if (syscall3(SYS_uname, &u, 0, 0) != 0 || !streq(u.f[0], "kellos")) { print("uname failed\n"); return 1; }
    /* Linux programs are told a Linux release, and /proc agrees with uname. */
    char ab[2048], rel[65] = {0};
    int linux_abi = streq(abi(ab, sizeof ab), "linux");
    int rfd = open("/proc/sys/kernel/osrelease", O_RDONLY, 0);
    long rn = rfd < 0 ? -1 : read(rfd, rel, 64);
    if (rn > 0) rel[rn - 1] = 0;
    close(rfd);
    if (!streq(u.f[2], linux_abi ? "6.12.0-kellos" : "0.3.0") || !streq(rel, u.f[2])) { print("release failed\n"); return 1; }
    long pid = getpid();
    if (pid <= 0 || getppid() <= 0) { print("getpid failed\n"); return 1; }
    char *m = mmap(0, 8192, 3, 0x22, -1, 0); /* PROT_READ|WRITE, MAP_PRIVATE|ANONYMOUS */
    if ((long)m < 0) { print("mmap failed\n"); return 1; }
    m[0] = 'k'; m[8191] = 's';
    if (munmap(m, 8192) != 0) { print("munmap failed\n"); return 1; }
    int fd = open("/tmp/abitest.txt", O_CREAT | O_TRUNC | O_RDWR, 0644);
    if (fd < 0 || write(fd, "kellos", 6) != 6) { print("write failed\n"); return 1; }
    close(fd);
    char b[8] = {0};
    fd = open("/tmp/abitest.txt", O_RDONLY, 0);
    if (fd < 0 || read(fd, b, 8) != 6 || !streq(b, "kellos")) { print("read failed\n"); return 1; }
    close(fd);
    unlink("/tmp/abitest.txt");
    if (syscall3(100000, 0, 0, 0) != -38) { print("bad syscall not ENOSYS\n"); return 1; }
    /* The Kellos-only range (1024..): kellos_abi_info (1024) fills 128 bytes for a
     * Kellos process; a Linux process has no such call (ENOSYS), nor 1025. */
    char info[128], buf[2048];
    long r1024 = syscall3(1024, info, sizeof info, 0), r1025 = syscall3(1025, 0, 0, 0);
    int kellos = streq(abi(buf, sizeof buf), "kellos");
    if (r1024 != (kellos ? 128 : -38) || r1025 != -38) { print("Kellos-only syscalls wrong\n"); return 1; }
    if (show_sys1024) {
        print(name); print(" sys1024="); if (r1024 < 0) { print("-"); print_num(-r1024); } else print_num(r1024);
        print(" sys1025="); if (r1025 < 0) { print("-"); print_num(-r1025); } else print_num(r1025); print("\n");
    }
    print(name); print(" syscalls ok\n");
    return 0;
}

int main(int argc, char **argv, char **envp) {
    name = argv[0];
    for (const char *p = argv[0]; *p; p++) if (*p == '/') name = p + 1;
    report("self");
    if (argc >= 2 && streq(argv[1], "sys1024")) show_sys1024 = 1;
    if (argc >= 3 && streq(argv[1], "exec")) {
        long r = execve(argv[2], argv + 2, envp);
        print(name); print(" execve failed: "); print_num(-r); print("\n");
        return 1;
    }
    if (argc >= 2 && streq(argv[1], "sleep")) {
        long ts[2] = {1, 0};
        syscall3(SYS_nanosleep, ts, 0, 0);
    }
    if (argc >= 2 && (streq(argv[1], "fork") || streq(argv[1], "forkexec"))) {
        long pid = fork();
        if (pid < 0) { print("fork failed\n"); return 1; }
        if (pid == 0) {
            if (argc >= 3) { execve(argv[2], argv + 2, envp); print("child execve failed\n"); exit(1); }
            report("child");
            exit(syscalls());
        }
        int st;
        if (wait4(pid, &st, 0, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0) { print("child failed\n"); return 1; }
        report("parent");
    }
    return syscalls();
}
