/* cat [file...]  (no args: copy stdin to stdout) */
#include "sys.h"

static int copy(int fd) {
    char b[1024]; long n;
    while ((n = read(fd, b, sizeof b)) > 0) write(1, b, n);
    return n < 0;
}

int main(int argc, char **argv) {
    if (argc < 2) return copy(0);
    int rc = 0;
    for (int i = 1; i < argc; i++) {
        int fd = open(argv[i], O_RDONLY, 0);
        if (fd < 0) { print("cat: "); print(argv[i]); print(": "); print(strerror(fd)); print("\n"); rc = 1; continue; }
        if (copy(fd)) { print("cat: "); print(argv[i]); print(": read error\n"); rc = 1; }
        close(fd);
    }
    return rc;
}
