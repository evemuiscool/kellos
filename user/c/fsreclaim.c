/* Random reads and writes of two files that together are bigger than RAM, by several
 * processes at once:  fsreclaim <dir> <MiB per file> <operations per process>
 * Reclaim then runs in the middle of file I/O, with a file's I/O lock held, and finds
 * dirty pages of that same file (it deadlocked on the lock), or of the other file, whose
 * lock another process holds while it reclaims pages of this one.
 * Every 4 KiB block carries its file and number, checked by every read. */
#include "sys.h"

#define SYS_pread64 17
#define SYS_pwrite64 18
#define BS 4096
#define PROCS 4

static long buf[BS / 8];
static void die(const char *what, long r) {
    print("fsreclaim: FAILED: "); print(what); print(" "); print_num(r); print("\n"); exit(1);
}
static void stamp(long file, long blk) { for (int i = 0; i < BS / 8; i++) buf[i] = (file << 56) ^ (blk * 512 + i); }
static void check(long file, long blk) {
    for (int i = 0; i < BS / 8; i++) if (buf[i] != ((file << 56) ^ (blk * 512 + i))) die("wrong contents in block", blk);
}
static unsigned long seed;
static unsigned long rnd(void) { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; return seed; }

int main(int argc, char **argv) {
    if (argc < 4) die("usage", argc);
    long blocks = parse_num(argv[2]) * 256, ops = parse_num(argv[3]), r;
    char name[2][64];
    int fd[2];
    for (int f = 0; f < 2; f++) {
        strcpy(name[f], argv[1]); strcat(name[f], f ? "/reclaim1" : "/reclaim0");
        fd[f] = open(name[f], O_RDWR | O_CREAT | O_TRUNC, 0644);
        if (fd[f] < 0) die("open", fd[f]);
        for (long b = 0; b < blocks; b++) {
            stamp(f, b);
            if ((r = write(fd[f], buf, BS)) != BS) die("write", r);
        }
    }
    print("fsreclaim: files written\n");
    for (int p = 0; p < PROCS; p++) {
        if (fork() != 0) continue;
        seed = 88172645463325252UL + p * 7919;
        for (long i = 0; i < ops; i++) {
            unsigned long x = rnd();
            long f = x & 1, b = (long)((x >> 8) % (unsigned long)blocks);
            if (x & 2) {
                stamp(f, b);
                if ((r = syscall6(SYS_pwrite64, fd[f], (long)buf, BS, b * BS, 0, 0)) != BS) die("pwrite", r);
            } else {
                if ((r = syscall6(SYS_pread64, fd[f], (long)buf, BS, b * BS, 0, 0)) != BS) die("pread", r);
                check(f, b);
            }
        }
        exit(0);
    }
    int bad = 0;
    for (int p = 0; p < PROCS; p++) { int st = 0; wait4(-1, &st, 0, 0); if (st) bad = 1; }
    if (bad) die("a child failed", 0);
    for (int f = 0; f < 2; f++) {
        for (long b = 0; b < blocks; b++) {
            if ((r = syscall6(SYS_pread64, fd[f], (long)buf, BS, b * BS, 0, 0)) != BS) die("read back", r);
            check(f, b);
        }
        close(fd[f]);
        unlink(name[f]);
    }
    print("fsreclaim: done\n");
    return 0;
}
