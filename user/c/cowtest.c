/* Copy-on-write fork: parent and child must see private copies of every writable
 * page (data, bss, heap via mmap, stack), the kernel writing into a COW page on the
 * process's behalf (read() into a buffer) must also copy it, and right after fork the
 * pages must really be shared (/proc/meminfo "Shared:" goes up). */
#include "sys.h"

#define BIG (256 * 1024)
static char bss[BIG];
static int data_word = 1234;

static long shared_kb(void) {
    char buf[1024];
    int fd = open("/proc/meminfo", O_RDONLY, 0);
    if (fd < 0) return -1;
    long n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0) return -1;
    buf[n] = 0;
    for (char *p = buf; *p; p++) {
        if (p[0] == 'S' && p[1] == 'h' && p[2] == 'a' && p[3] == 'r' && p[4] == 'e' && p[5] == 'd' && p[6] == ':') {
            p += 7;
            while (*p == ' ') p++;
            long v = 0;
            while (*p >= '0' && *p <= '9') v = v * 10 + (*p++ - '0');
            return v;
        }
    }
    return -1;
}

static int check(const char *what, int ok) {
    if (!ok) { print("FAIL: "); print(what); print("\n"); }
    return ok;
}

int main(void) {
    char stack_buf[64];
    for (int i = 0; i < 64; i++) stack_buf[i] = 'p';
    for (int i = 0; i < BIG; i++) bss[i] = (char)i;
    char *heap = mmap(0, BIG, 3 /* RW */, 0x22 /* PRIVATE|ANON */, -1, 0);
    if ((long)heap < 0) { print("mmap failed\n"); return 1; }
    for (int i = 0; i < BIG; i++) heap[i] = 'h';

    int fds[2];
    if (pipe(fds) < 0) { print("pipe failed\n"); return 1; }
    long before = shared_kb();
    long pid = fork();
    if (pid < 0) { print("fork failed\n"); return 1; }
    if (pid == 0) {
        long during = shared_kb();
        int ok = check("pages shared after fork", during >= before + BIG / 1024);
        data_word = 9999;
        for (int i = 0; i < BIG; i += 4096) bss[i] = 'c';
        heap[100] = 'c';
        stack_buf[0] = 'c';
        /* kernel writes into a still-shared page through read() */
        long n = read(fds[0], heap + 8192, 5);
        ok &= check("read into COW page", n == 5 && heap[8192] == 'k' && heap[8196] == 'k');
        ok &= check("child sees own writes", data_word == 9999 && bss[4096] == 'c' && heap[100] == 'c');
        exit(ok ? 0 : 1);
    }
    write(fds[1], "kkkkk", 5);
    int st;
    if (wait4(pid, &st, 0, 0) != pid) { print("wait4 failed\n"); return 1; }
    int ok = check("child passed", WEXITSTATUS(st) == 0);
    ok &= check("parent data intact", data_word == 1234);
    ok &= check("parent stack intact", stack_buf[0] == 'p');
    int bss_ok = 1;
    for (int i = 0; i < BIG; i++) if (bss[i] != (char)i) bss_ok = 0;
    ok &= check("parent bss intact", bss_ok);
    ok &= check("parent heap intact", heap[100] == 'h' && heap[8192] == 'h');
    /* the child is gone: these pages are ours alone again and writes just work */
    data_word = 5;
    heap[0] = 'x';
    ok &= check("write after child exit", data_word == 5 && heap[0] == 'x');
    ok &= check("nothing left shared", shared_kb() <= before);
    print(ok ? "cow ok\n" : "cow FAILED\n");
    return ok ? 0 : 1;
}
