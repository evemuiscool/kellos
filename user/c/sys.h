/* Tiny freestanding "libc" for kellos user programs.
 * Uses raw Linux x86_64 system calls, so binaries built with it also run on Linux. */
#pragma once
typedef unsigned long size_t;
typedef long ssize_t;

#ifdef __i386__ /* sndtest32 and mousetest32: only the calls they make */
#define SYS_read 3
#define SYS_write 4
#define SYS_open 5
#define SYS_close 6
#define SYS_mmap 192 /* mmap2 */
#define SYS_munmap 91
#define SYS_brk 45
#define SYS_rt_sigaction 174
#define SYS_ioctl 54
#define SYS_dup2 63
#define SYS_pipe 42
#define SYS_nanosleep 162
#define SYS_getpid 20
#define SYS_fork 2
#define SYS_execve 11
#define SYS_exit 1
#define SYS_wait4 114
#define SYS_kill 37
#define SYS_uname 122
#define SYS_getcwd 183
#define SYS_chdir 12
#define SYS_mkdir 39
#define SYS_rmdir 40
#define SYS_unlink 10
#define SYS_getuid 199
#define SYS_setpgid 57
#define SYS_getppid 64
#define SYS_getpgrp 65
#define SYS_getdents64 220
#define SYS_clock_gettime 265
#define SYS_getrandom 355
#define SYS_poll 168
#define SYS_select 142

static inline long syscall6(long n, long a, long b, long c, long d, long e, long f) {
    long ret;
    /* ebp can't be an operand: push the sixth argument and swap it in. */
    __asm__ volatile("pushl %[f]\n\tpushl %%ebp\n\tmovl 4(%%esp), %%ebp\n\tint $0x80\n\tpopl %%ebp\n\taddl $4, %%esp"
                     : "=a"(ret) : "a"(n), "b"(a), "c"(b), "d"(c), "S"(d), "D"(e), [f] "m"(f) : "memory", "cc");
    return ret;
}
#else
#define SYS_read 0
#define SYS_write 1
#define SYS_open 2
#define SYS_close 3
#define SYS_stat 4
#define SYS_fstat 5
#define SYS_mmap 9
#define SYS_munmap 11
#define SYS_brk 12
#define SYS_rt_sigaction 13
#define SYS_ioctl 16
#define SYS_dup2 33
#define SYS_pipe 22
#define SYS_nanosleep 35
#define SYS_getpid 39
#define SYS_fork 57
#define SYS_execve 59
#define SYS_exit 60
#define SYS_wait4 61
#define SYS_kill 62
#define SYS_uname 63
#define SYS_getcwd 79
#define SYS_chdir 80
#define SYS_mkdir 83
#define SYS_rmdir 84
#define SYS_unlink 87
#define SYS_getuid 102
#define SYS_setpgid 109
#define SYS_getppid 110
#define SYS_getpgrp 111
#define SYS_getdents64 217
#define SYS_clock_gettime 228
#define SYS_getrandom 318

static inline long syscall6(long n, long a, long b, long c, long d, long e, long f) {
    long ret;
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    register long r9 __asm__("r9") = f;
    __asm__ volatile("syscall"
                     : "=a"(ret)
                     : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9)
                     : "rcx", "r11", "memory");
    return ret;
}
#endif
#define syscall3(n, a, b, c) syscall6(n, (long)(a), (long)(b), (long)(c), 0, 0, 0)

static inline ssize_t write(int fd, const void *buf, size_t n) { return syscall3(SYS_write, fd, buf, n); }
static inline ssize_t read(int fd, void *buf, size_t n) { return syscall3(SYS_read, fd, buf, n); }
static inline long getpid(void) { return syscall3(SYS_getpid, 0, 0, 0); }
static inline long getuid(void) { return syscall3(SYS_getuid, 0, 0, 0); }
static inline long sys_brk(void *addr) { return syscall3(SYS_brk, addr, 0, 0); }
static inline __attribute__((noreturn)) void exit(int code) {
    syscall3(SYS_exit, code, 0, 0);
    __builtin_unreachable();
}
static inline void *mmap(void *addr, size_t len, int prot, int flags, int fd, long off) {
#ifdef __i386__
    off = (unsigned long)off >> 12;
#endif
    return (void *)syscall6(SYS_mmap, (long)addr, len, prot, flags, fd, off);
}
static inline int munmap(void *addr, size_t len) { return syscall3(SYS_munmap, addr, len, 0); }

static inline int open(const char *p, int flags, int mode) { return syscall3(SYS_open, p, flags, mode); }
static inline int close(int fd) { return syscall3(SYS_close, fd, 0, 0); }
static inline int dup2(int a, int b) { return syscall3(SYS_dup2, a, b, 0); }
static inline int pipe(int fds[2]) { return syscall3(SYS_pipe, fds, 0, 0); }
static inline long fork(void) { return syscall3(SYS_fork, 0, 0, 0); }
static inline long execve(const char *p, char *const *argv, char *const *envp) { return syscall3(SYS_execve, p, argv, envp); }
static inline long wait4(long pid, int *st, int opt, void *ru) { return syscall6(SYS_wait4, pid, (long)st, opt, (long)ru, 0, 0); }
static inline int kill(long pid, int sig) { return syscall3(SYS_kill, pid, sig, 0); }
static inline long getcwd(char *buf, size_t n) { return syscall3(SYS_getcwd, buf, n, 0); }
static inline int chdir(const char *p) { return syscall3(SYS_chdir, p, 0, 0); }
static inline int mkdir(const char *p, int mode) { return syscall3(SYS_mkdir, p, mode, 0); }
static inline int rmdir(const char *p) { return syscall3(SYS_rmdir, p, 0, 0); }
static inline int unlink(const char *p) { return syscall3(SYS_unlink, p, 0, 0); }
static inline int setpgid(long pid, long pgid) { return syscall3(SYS_setpgid, pid, pgid, 0); }
static inline long getppid(void) { return syscall3(SYS_getppid, 0, 0, 0); }
static inline long getpgrp(void) { return syscall3(SYS_getpgrp, 0, 0, 0); }
static inline long getdents64(int fd, void *buf, size_t n) { return syscall3(SYS_getdents64, fd, buf, n); }
static inline int isatty(int fd) { char t[60]; return syscall3(SYS_ioctl, fd, 0x5401, t) == 0; }
static inline int tcsetpgrp(int fd, long pgid) { int p = (int)pgid; return syscall3(SYS_ioctl, fd, 0x5410, &p); }
/* SIG_DFL (0) or SIG_IGN (1) only. */
static inline int signal_set(int sig, int ignore) {
    long act[4] = {ignore ? 1 : 0, 0, 0, 0};
    return syscall6(SYS_rt_sigaction, sig, (long)act, 0, 8, 0, 0);
}

#define O_RDONLY 0
#define O_WRONLY 1
#define O_RDWR 2
#define O_CREAT 0100
#define O_TRUNC 01000
#define O_APPEND 02000
#define O_DIRECTORY 0200000
#define WNOHANG 1
#define WIFEXITED(s) (((s) & 0x7f) == 0)
#define WEXITSTATUS(s) (((s) >> 8) & 0xff)
#define WTERMSIG(s) ((s) & 0x7f)
#define SIGINT 2
#define SIGKILL 9
#define SIGTERM 15
#define ENOENT 2
#define ENOEXEC 8
#define EISDIR 21

struct stat {
    unsigned long st_dev, st_ino, st_nlink;
    unsigned int st_mode, st_uid, st_gid, __pad0;
    unsigned long st_rdev;
    long st_size, st_blksize, st_blocks;
    long st_atime, st_atime_ns, st_mtime, st_mtime_ns, st_ctime, st_ctime_ns;
    long __unused[3];
};
#define S_ISDIR(m) (((m) & 0170000) == 0040000)
#ifndef __i386__ /* (struct stat is the 64-bit one) */
static inline int stat(const char *p, struct stat *s) { return syscall3(SYS_stat, p, s, 0); }
#endif

struct dirent64 { unsigned long d_ino; long d_off; unsigned short d_reclen; unsigned char d_type; char d_name[]; };

struct timespec { long tv_sec, tv_nsec; };
static inline int nanosleep(const struct timespec *req) { return syscall3(SYS_nanosleep, req, 0, 0); }
static inline int clock_gettime(int clk, struct timespec *ts) { return syscall3(SYS_clock_gettime, clk, ts, 0); }

struct utsname { char sysname[65], nodename[65], release[65], version[65], machine[65], domainname[65]; };
static inline int uname(struct utsname *u) { return syscall3(SYS_uname, u, 0, 0); }

#define PROT_READ 1
#define PROT_WRITE 2
#define MAP_PRIVATE 2
#define MAP_ANONYMOUS 0x20

static inline size_t strlen(const char *s) { size_t n = 0; while (s[n]) n++; return n; }
static inline int streq(const char *a, const char *b) { while (*a && *a == *b) a++, b++; return *a == *b; }
static inline void print(const char *s) { write(1, s, strlen(s)); }
static inline void eprint(const char *s) { write(2, s, strlen(s)); }
static inline char *strcpy(char *d, const char *s) { char *r = d; while ((*d++ = *s++)); return r; }
static inline char *strcat(char *d, const char *s) { strcpy(d + strlen(d), s); return d; }
static inline int has_char(const char *s, char c) { for (; *s; s++) if (*s == c) return 1; return 0; }
static inline long parse_num(const char *s) { long v = 0; int neg = *s == '-'; if (neg) s++; while (*s >= '0' && *s <= '9') v = v * 10 + (*s++ - '0'); return neg ? -v : v; }
static inline const char *strerror(long e) {
    switch (-e) {
    case 1: return "Operation not permitted"; case 2: return "No such file or directory";
    case 3: return "No such process"; case 8: return "Exec format error"; case 9: return "Bad file descriptor";
    case 12: return "Out of memory"; case 13: return "Permission denied"; case 17: return "File exists";
    case 20: return "Not a directory"; case 21: return "Is a directory"; case 22: return "Invalid argument";
    case 38: return "Function not implemented"; case 39: return "Directory not empty";
    case 4: return "Interrupted system call"; case 11: return "Resource temporarily unavailable";
    case 16: return "Device or resource busy"; case 28: return "No space left on device";
    case 32: return "Broken pipe"; case 93: return "Protocol not supported";
    case 101: return "Network is unreachable"; case 104: return "Connection reset by peer";
    case 110: return "Connection timed out"; case 111: return "Connection refused";
    case 113: return "No route to host";
    default: return "Error";
    }
}
static inline void print_num(long v) {
    char buf[24]; int i = 23; buf[i] = 0;
    int neg = v < 0; unsigned long u = neg ? -(unsigned long)v : (unsigned long)v;
    do { buf[--i] = '0' + u % 10; u /= 10; } while (u);
    if (neg) buf[--i] = '-';
    print(buf + i);
}
static inline void print_hex(unsigned long v) {
    char buf[19] = "0x"; int i;
    for (i = 0; i < 16; i++) buf[2 + i] = "0123456789abcdef"[((unsigned long long)v >> (60 - 4 * i)) & 15];
    buf[18] = 0;
    print(buf);
}
