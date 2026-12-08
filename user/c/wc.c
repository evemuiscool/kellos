/* wc [-l] [file...] : lines, words, bytes */
#include "sys.h"
static void count(int fd, long *l, long *w, long *c) {
    static char b[4096]; long n; int inword = 0;
    while ((n = read(fd, b, sizeof b)) > 0) {
        *c += n;
        for (long i = 0; i < n; i++) {
            if (b[i] == '\n') (*l)++;
            int sp = b[i] == ' ' || b[i] == '\n' || b[i] == '\t';
            if (!sp && !inword) (*w)++;
            inword = !sp;
        }
    }
}
static void out(long v, int width) {
    char t[24]; int n = 0; long x = v; do { n++; x /= 10; } while (x);
    for (int i = n; i < width; i++) t[i - n] = ' ';
    t[width > n ? width - n : 0] = 0; print(t); print_num(v);
}
int main(int argc, char **argv) {
    int only_lines = 0, i = 1, rc = 0;
    if (argc > 1 && streq(argv[1], "-l")) { only_lines = 1; i++; }
    long L = 0, W = 0, C = 0;
    int files = argc - i;
    for (; i < argc || files == 0; i++) {
        int fd = files ? open(argv[i], O_RDONLY, 0) : 0;
        if (fd < 0) { print("wc: "); print(argv[i]); print(": "); print(strerror(fd)); print("\n"); rc = 1; continue; }
        long l = 0, w = 0, c = 0;
        count(fd, &l, &w, &c);
        if (only_lines) out(l, 0); else { out(l, 7); out(w, 8); out(c, 8); }
        if (files) { print(" "); print(argv[i]); close(fd); }
        print("\n");
        L += l; W += w; C += c;
        if (!files) break;
    }
    if (files > 1) { if (only_lines) out(L, 0); else { out(L, 7); out(W, 8); out(C, 8); } print(" total\n"); }
    return rc;
}
