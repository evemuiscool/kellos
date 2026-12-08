/* A small Unix shell: fork + execve + wait4, job control for Ctrl+C, redirection,
 * background jobs. Runs as init (the first process). */
#include "sys.h"

extern char **environ;

static void report(int st) {
    if (WIFEXITED(st)) {
        if (WEXITSTATUS(st)) { print("[exit "); print_num(WEXITSTATUS(st)); print("]\n"); }
        return;
    }
    switch (WTERMSIG(st)) {
    case 2: print("\n"); break;
    case 4: print("Illegal instruction\n"); break;
    case 8: print("Floating point exception\n"); break;
    case 9: print("Killed\n"); break;
    case 11: print("Segmentation fault\n"); break;
    case 15: print("Terminated\n"); break;
    default: print("Killed by signal "); print_num(WTERMSIG(st)); print("\n");
    }
}

static int split(char *s, char **argv, int max) {
    int n = 0;
    while (*s && n < max) {
        while (*s == ' ' || *s == '\t') *s++ = 0;
        if (!*s) break;
        argv[n++] = s;
        while (*s && *s != ' ' && *s != '\t') s++;
    }
    argv[n] = 0;
    return n;
}

static void cat_file(const char *path) {
    int fd = open(path, O_RDONLY, 0);
    if (fd < 0) return;
    char b[512]; long n;
    while ((n = read(fd, b, sizeof b)) > 0) write(1, b, n);
    close(fd);
}

/* Buffered line reader: a tty returns one line per read(), but a pipe or file may
 * return many at once. Returns length, or -1 on EOF. */
static char ibuf[1024];
static long ilen, ipos;
static long read_line(char *out, long max) {
    long n = 0;
    for (;;) {
        if (ipos == ilen) {
            ilen = read(0, ibuf, sizeof ibuf);
            ipos = 0;
            if (ilen <= 0) { ilen = 0; return n ? n : -1; }
        }
        char c = ibuf[ipos++];
        if (c == '\n') { out[n] = 0; return n; }
        if (n < max - 1) out[n++] = c;
    }
}

static void reap_background(void) {
    /* Pipeline stages other than the first are reported quietly. */
    int st; long pid;
    while ((pid = wait4(-1, &st, WNOHANG, 0)) > 0) {
        print("["); print_num(pid); print("] done");
        if (!WIFEXITED(st) || WEXITSTATUS(st)) { print(": "); report(st); } else print("\n");
    }
}

int main(int argc, char **argv) {
    signal_set(SIGINT, 1);   /* Ctrl+C shouldn't kill the shell */
    setpgid(0, 0);
    tcsetpgrp(0, getpgrp());
    cat_file("/etc/motd");

    char line[512], cwd[256];
    for (;;) {
        reap_background();
        if (getcwd(cwd, sizeof cwd) < 0) strcpy(cwd, "?");
        print(cwd); print(" $ ");
        long n = read_line(line, sizeof line);
        if (n < 0) { print("exit\n"); return 0; }
        line[n] = 0;

        /* Split into pipeline stages at "|". */
        char *words[65];
        int nw = split(line, words, 64);
        if (!nw || words[0][0] == '#') continue;
        int bg = 0;
        if (streq(words[nw - 1], "&")) { bg = 1; words[--nw] = 0; }
        if (!nw) continue;

        struct stage { char *av[33]; char *in, *out; int append; } st[8];
        int ns = 0, bad = 0, j = 0;
        st[0].in = st[0].out = 0; st[0].append = 0;
        for (int i = 0; i < nw && !bad; i++) {
            struct stage *s = &st[ns];
            if (streq(words[i], "|")) {
                s->av[j] = 0;
                if (!j || ns == 7) { bad = 1; break; }
                ns++; j = 0;
                st[ns].in = st[ns].out = 0; st[ns].append = 0;
            } else if (streq(words[i], ">") || streq(words[i], ">>")) {
                s->append = words[i][1] == '>';
                if (!(s->out = words[++i])) bad = 1;
            } else if (streq(words[i], "<")) {
                if (!(s->in = words[++i])) bad = 1;
            } else if (j < 32) s->av[j++] = words[i];
        }
        st[ns].av[j] = 0;
        if (!j) bad = 1;
        ns++;
        if (bad) { print("sh: syntax error\n"); continue; }
        char **av = st[0].av;

        if (ns == 1) {
            if (streq(av[0], "exit")) return av[1] ? (int)parse_num(av[1]) : 0;
            if (streq(av[0], "cd")) {
                long r = chdir(av[1] ? av[1] : "/");
                if (r < 0) { print("cd: "); print(av[1]); print(": "); print(strerror(r)); print("\n"); }
                continue;
            }
            if (streq(av[0], "pwd")) { print(cwd); print("\n"); continue; }
            if (streq(av[0], "help")) { cat_file("/etc/motd"); print("Programs: "); char *ls[] = {"ls", "/usr/bin", 0}; long p = fork(); if (!p) { execve("/usr/bin/ls", ls, environ); exit(1); } int s; wait4(p, &s, 0, 0); continue; }
        }

        /* Start every stage, connected by pipes, all in one process group. */
        long pids[8], pgid = 0;
        int prev_read = -1, started = 0;
        for (int k = 0; k < ns; k++) {
            int fds[2] = {-1, -1};
            if (k + 1 < ns && pipe(fds) < 0) { print("sh: pipe failed\n"); break; }
            long pid = fork();
            if (pid == 0) {
                setpgid(0, pgid);
                signal_set(SIGINT, 0);
                if (prev_read >= 0) { dup2(prev_read, 0); close(prev_read); }
                if (fds[1] >= 0) { dup2(fds[1], 1); close(fds[1]); close(fds[0]); }
                if (st[k].in) {
                    int fd = open(st[k].in, O_RDONLY, 0);
                    if (fd < 0) { eprint("sh: "); eprint(st[k].in); eprint(": "); eprint(strerror(fd)); eprint("\n"); exit(1); }
                    dup2(fd, 0); close(fd);
                }
                if (st[k].out) {
                    int fd = open(st[k].out, O_WRONLY | O_CREAT | (st[k].append ? O_APPEND : O_TRUNC), 0644);
                    if (fd < 0) { eprint("sh: "); eprint(st[k].out); eprint(": "); eprint(strerror(fd)); eprint("\n"); exit(1); }
                    dup2(fd, 1); close(fd);
                }
                char path[256];
                char **a = st[k].av;
                long r;
                if (has_char(a[0], '/')) r = execve(a[0], a, environ);
                else {
                    /* rust-os's own programs first, then BusyBox's */
                    strcpy(path, "/usr/bin/"); strcat(path, a[0]);
                    r = execve(path, a, environ);
                    if (r == -ENOENT) { strcpy(path, "/bin/"); strcat(path, a[0]); r = execve(path, a, environ); }
                }
                eprint("sh: "); eprint(a[0]);
                eprint(r == -ENOENT ? ": command not found\n" : ": cannot execute\n");
                exit(127);
            }
            if (prev_read >= 0) close(prev_read);
            if (fds[1] >= 0) close(fds[1]);
            prev_read = fds[0];
            if (pid < 0) { print("sh: fork: "); print(strerror(pid)); print("\n"); break; }
            if (!pgid) pgid = pid;
            setpgid(pid, pgid);
            pids[started++] = pid;
        }
        if (prev_read >= 0) close(prev_read);
        if (!started) continue;
        if (bg) { print("["); print_num(pgid); print("]\n"); continue; }
        tcsetpgrp(0, pgid);
        int status = 0;
        for (int k = 0; k < started; k++) {
            int s;
            wait4(pids[k], &s, 0, 0);
            if (k == started - 1) status = s; /* a pipeline's status is its last command's */
        }
        tcsetpgrp(0, getpgrp());
        report(status);
    }
}
