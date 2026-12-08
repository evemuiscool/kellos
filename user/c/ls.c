/* ls [-l] [path...] */
#include "sys.h"

static int lflag;

static void mode_str(unsigned m, char *o) {
    o[0] = S_ISDIR(m) ? 'd' : ((m & 0170000) == 0020000 ? 'c' : '-');
    const char *r = "rwxrwxrwx";
    for (int i = 0; i < 9; i++) o[1 + i] = (m & (0400 >> i)) ? r[i] : '-';
    o[10] = 0;
}

static int col;
static void show(const char *dir, const char *name, int is_dir) {
    if (lflag) {
        char full[512]; struct stat s; char m[11];
        strcpy(full, dir); strcat(full, "/"); strcat(full, name);
        if (stat(full, &s) < 0) s.st_size = 0, s.st_mode = 0;
        mode_str(s.st_mode, m);
        print(m); print("  ");
        char num[24]; int i = 23; num[i] = 0; long v = s.st_size;
        do num[--i] = '0' + v % 10; while (v /= 10);
        while (i > 15) num[--i] = ' ';
        print(num + i); print("  "); print(name); if (is_dir) print("/"); print("\n");
        return;
    }
    if (!isatty(1)) { print(name); if (is_dir) print("/"); print("\n"); return; }
    int len = strlen(name) + is_dir;
    if (col + 16 > 80) { print("\n"); col = 0; }
    print(name); if (is_dir) print("/");
    for (int i = len; i < 16; i++) print(" ");
    col += len < 16 ? 16 : len + 1;
}

static int list(const char *path) {
    struct stat s;
    long r = stat(path, &s);
    if (r < 0) { print("ls: "); print(path); print(": "); print(strerror(r)); print("\n"); return 1; }
    if (!S_ISDIR(s.st_mode)) { show(".", path, 0); return 0; }
    int fd = open(path, O_RDONLY | O_DIRECTORY, 0);
    if (fd < 0) { print("ls: "); print(path); print(": "); print(strerror(fd)); print("\n"); return 1; }
    char buf[2048]; long n;
    while ((n = getdents64(fd, buf, sizeof buf)) > 0) {
        for (long off = 0; off < n;) {
            struct dirent64 *d = (struct dirent64 *)(buf + off);
            if (d->d_name[0] != '.') show(path, d->d_name, d->d_type == 4);
            off += d->d_reclen;
        }
    }
    close(fd);
    if (col) { print("\n"); col = 0; }
    return 0;
}

int main(int argc, char **argv) {
    int rc = 0, npaths = 0;
    for (int i = 1; i < argc; i++) { if (streq(argv[i], "-l")) lflag = 1; else npaths++; }
    if (!npaths) return list(".");
    for (int i = 1; i < argc; i++) {
        if (streq(argv[i], "-l")) continue;
        if (npaths > 1) { print(argv[i]); print(":\n"); }
        rc |= list(argv[i]);
    }
    return rc;
}
