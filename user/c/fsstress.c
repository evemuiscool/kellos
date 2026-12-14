/* Filesystem stress for the integrity tests: fsstress <dir> <big-file-MiB>
 *
 * Many creates, writes, appends, renames, unlinks, truncates and directories with
 * thousands of entries, plus one big file (written, then read back twice and checked:
 * with a big file larger than half of RAM, that is more than RAM read through the page
 * cache). Leaves a known set of files behind. Prints progress, then "fsstress done". */
#include "sys.h"

#define SYS_lseek 8
#define SYS_pread64 17
#define SYS_pwrite64 18
#define SYS_ftruncate 77
#define SYS_rename 82
#define SYS_symlink 88
#define SYS_link 86
static long pwrite(int fd, const void *b, long n, long off) { return syscall6(SYS_pwrite64, fd, (long)b, n, off, 0, 0); }
static long pread(int fd, void *b, long n, long off) { return syscall6(SYS_pread64, fd, (long)b, n, off, 0, 0); }
static int ftruncate(int fd, long n) { return syscall3(SYS_ftruncate, fd, n, 0); }
static int rename(const char *a, const char *b) { return syscall3(SYS_rename, a, b, 0); }

static unsigned long seed = 12345;
static unsigned rnd(void) { seed = seed * 6364136223846793005UL + 1442695040888963407UL; return (unsigned)(seed >> 33); }

static char *num(char *d, long v) { char t[24]; int k = 0; do t[k++] = '0' + v % 10; while (v /= 10); while (k) *d++ = t[--k]; *d = 0; return d; }
static char *path(char *buf, const char *dir, const char *pre, long n) {
    strcpy(buf, dir); strcat(buf, "/"); strcat(buf, pre); num(buf + strlen(buf), n); return buf;
}
static int die(const char *what, const char *p, long e) {
    print("fsstress FAILED: "); print(what); print(" "); print(p); print(": "); print(strerror(-e)); print("\n");
    exit(1);
}

static char block[65536];

int main(int argc, char **argv) {
    if (argc < 3) { print("usage: fsstress <dir> <big-MiB>\n"); return 2; }
    const char *top = argv[1];
    long big_mib = parse_num(argv[2]);
    char p[256], q[256], d[256];
    for (unsigned i = 0; i < sizeof block; i++) block[i] = (char)(i * 31 + 7);

    /* 1. A directory with thousands of entries (several directory blocks, 1 KiB blocks). */
    strcpy(d, top); strcat(d, "/many");
    long r = mkdir(d, 0755); if (r < 0) die("mkdir", d, r);
    for (long i = 0; i < 3000; i++) {
        int fd = open(path(p, d, "entry-with-a-longish-name-", i), O_WRONLY | O_CREAT | O_TRUNC, 0644);
        if (fd < 0) die("create", p, fd);
        if (i % 3 == 0) write(fd, block, 100 + i % 900);
        close(fd);
    }
    for (long i = 0; i < 3000; i += 4) { path(p, d, "entry-with-a-longish-name-", i); if ((r = unlink(p)) < 0) die("unlink", p, r); }
    print("fsstress: 3000 entries made, 750 removed\n");

    /* 2. Churn: random files of random sizes in a few directories. */
    for (int k = 0; k < 4; k++) { path(p, top, "dir", k); mkdir(p, 0755); }
    static unsigned char exists[400];
    for (long op = 0; op < 4000; op++) {
        unsigned f = rnd() % 400;
        path(d, top, "dir", f % 4);
        path(p, d, "f", f);
        switch (rnd() % 6) {
        case 0: case 1: { /* write at a random offset */
            int fd = open(p, O_RDWR | O_CREAT, 0644); if (fd < 0) die("open", p, fd);
            long off = rnd() % (300 * 1024), n = 1 + rnd() % 20000;
            if ((r = pwrite(fd, block + (off % 1000), n, off)) != n) die("pwrite", p, r);
            close(fd); exists[f] = 1; break;
        }
        case 2: { /* append */
            int fd = open(p, O_WRONLY | O_CREAT | O_APPEND, 0644); if (fd < 0) die("open", p, fd);
            write(fd, block, 1 + rnd() % 5000); close(fd); exists[f] = 1; break;
        }
        case 3: /* truncate (shrink or grow) */
            if (exists[f]) { int fd = open(p, O_RDWR, 0); if (fd >= 0) { ftruncate(fd, rnd() % (200 * 1024)); close(fd); } }
            break;
        case 4: /* rename over another (maybe existing) file, maybe across directories */
            if (exists[f]) {
                unsigned g = rnd() % 400;
                path(q, top, "dir", g % 4); strcat(q, "/f"); num(q + strlen(q), g);
                if ((r = rename(p, q)) < 0) die("rename", p, r);
                exists[f] = 0; exists[g] = 1;
            }
            break;
        case 5: /* unlink */
            if (exists[f]) { if ((r = unlink(p)) < 0) die("unlink", p, r); exists[f] = 0; }
            break;
        }
    }
    /* Hard links and symlinks too. */
    for (long i = 0; i < 50; i++) {
        path(p, top, "dir0/f", 1000 + i);
        int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644); write(fd, block, 3000); close(fd);
        path(q, top, "dir1/hl", i); syscall3(SYS_link, p, q, 0);
        path(q, top, "dir2/sl", i); syscall3(SYS_symlink, p, q, 0);
        if (i % 2) unlink(p);
        /* And deleted again: every third fast symlink (target in the inode itself),
           and a slow one (target in a block) each time. */
        if (i % 3 == 0) { if ((r = unlink(q)) < 0) die("unlink symlink", q, r); }
        static char longt[200];
        if (!longt[0]) { for (int k = 0; k < 199; k++) longt[k] = 'a' + k % 26; }
        path(q, top, "dir2/slow", i);
        if ((r = syscall3(SYS_symlink, (long)longt, (long)q, 0)) < 0) die("symlink slow", q, r);
        if ((r = unlink(q)) < 0) die("unlink slow symlink", q, r);
    }
    print("fsstress: 4000 random operations done\n");

    /* 3. The big file: written sequentially, then read back twice and checked. */
    strcpy(p, top); strcat(p, "/big");
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0644); if (fd < 0) die("open", p, fd);
    long blocks = big_mib * 16;
    for (long i = 0; i < blocks; i++) {
        *(long *)block = i;
        if ((r = write(fd, block, sizeof block)) != sizeof block) die("write big", p, r);
    }
    print("fsstress: big file written ("); print_num(big_mib); print(" MiB)\n");
    static char back[65536];
    for (int pass = 0; pass < 2; pass++) {
        for (long i = 0; i < blocks; i++) {
            if ((r = pread(fd, back, sizeof back, i * (long)sizeof back)) != sizeof back) die("read big", p, r);
            if (*(long *)back != i || back[100] != block[100] || back[65535] != block[65535]) die("big file contents", p, -5);
        }
    }
    close(fd);
    print("fsstress: big file read back twice\n");
    print("fsstress done\n");
    return 0;
}
