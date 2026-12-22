/* cp SRC DST */
#include "sys.h"
int main(int argc, char **argv) {
    if (argc != 3) { print("usage: cp src dst\n"); return 1; }
    int in = open(argv[1], O_RDONLY, 0);
    if (in < 0) { print("cp: "); print(argv[1]); print(": "); print(strerror(in)); print("\n"); return 1; }
    /* A new file gets the source's permissions (a copied program still runs), less the umask. */
    struct stat st;
    int mode = syscall3(SYS_fstat, in, &st, 0) == 0 ? st.st_mode & 0777 : 0644;
    int out = open(argv[2], O_WRONLY | O_CREAT | O_TRUNC, mode);
    if (out < 0) { print("cp: "); print(argv[2]); print(": "); print(strerror(out)); print("\n"); return 1; }
    static char buf[4096];
    long n;
    while ((n = read(in, buf, sizeof buf)) > 0) {
        if (write(out, buf, n) != n) { print("cp: write error\n"); return 1; }
    }
    return n < 0;
}
