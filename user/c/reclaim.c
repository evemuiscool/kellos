/* Memory reclaim stress (tests/reclaim.rs checks the kernel's free-frame count
 * returns to its baseline afterwards).
 *   reclaim forkexec N   N x (fork, child execs "reclaim exit", parent waits)
 *   reclaim cow N        2 MiB of dirty memory; N x (fork, both sides write every page)
 *   reclaim mmap N       N x (mmap 4 MiB at a fresh address, touch, munmap)
 *   reclaim exit         exit(0) at once (the exec target)
 * Prints the lowest MemFree it saw, in kB. */
#include "sys.h"

static long min_free = -1;

static long meminfo(const char *key) {
    char buf[1024];
    int fd = open("/proc/meminfo", O_RDONLY, 0);
    if (fd < 0) return -1;
    long n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0) return -1;
    buf[n] = 0;
    size_t k = strlen(key);
    for (char *p = buf; *p; p++) {
        size_t i = 0;
        while (i < k && p[i] == key[i]) i++;
        if (i == k) {
            p += k;
            while (*p == ' ') p++;
            return parse_num(p);
        }
    }
    return -1;
}

static void sample(void) {
    long f = meminfo("MemFree:");
    if (min_free < 0 || f < min_free) min_free = f;
}

int main(int argc, char **argv) {
    if (argc < 2) { print("usage: reclaim forkexec|cow|mmap N\n"); return 2; }
    if (streq(argv[1], "exit")) return 0;
    long n = argc > 2 ? parse_num(argv[2]) : 100;
    int st;

    if (streq(argv[1], "forkexec")) {
        for (long i = 0; i < n; i++) {
            long pid = fork();
            if (pid < 0) { print("fork failed\n"); return 1; }
            if (pid == 0) {
                char *args[] = { "reclaim", "exit", 0 };
                char *env[] = { 0 };
                execve("/usr/bin/reclaim", args, env);
                exit(99);
            }
            if (i % 50 == 0) sample();
            if (wait4(pid, &st, 0, 0) != pid || st != 0) { print("child failed\n"); return 1; }
        }
    } else if (streq(argv[1], "cow")) {
        size_t len = 2 * 1024 * 1024;
        char *m = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if ((long)m < 0) { print("mmap failed\n"); return 1; }
        for (size_t i = 0; i < len; i += 4096) m[i] = 1;
        for (long i = 0; i < n; i++) {
            long pid = fork();
            if (pid < 0) { print("fork failed\n"); return 1; }
            if (pid == 0) {
                for (size_t j = 0; j < len; j += 4096) m[j] = 2; /* break COW on every page */
                sample();
                exit(m[len - 4096] == 2 && m[0] == 2 ? 0 : 1);
            }
            for (size_t j = 0; j < len; j += 8192) m[j]++; /* parent breaks half of them too */
            sample();
            if (wait4(pid, &st, 0, 0) != pid || st != 0) { print("cow child failed\n"); return 1; }
        }
    } else if (streq(argv[1], "mmap")) {
        size_t len = 4 * 1024 * 1024;
        for (long i = 0; i < n; i++) {
            char *m = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if ((long)m < 0) { print("mmap failed\n"); return 1; }
            for (size_t j = 0; j < len; j += 4096) m[j] = (char)j;
            if (i % 20 == 0) sample();
            if (munmap(m, len) != 0) { print("munmap failed\n"); return 1; }
        }
    } else {
        print("unknown mode\n");
        return 2;
    }
    print("min MemFree kB "); print_num(min_free); print("\n");
    return 0;
}
