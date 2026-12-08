/* head [-n N] [file] */
#include "sys.h"
int main(int argc, char **argv) {
    long lines = 10; int i = 1;
    if (argc > 2 && streq(argv[1], "-n")) { lines = parse_num(argv[2]); i = 3; }
    int fd = i < argc ? open(argv[i], O_RDONLY, 0) : 0;
    if (fd < 0) { print("head: "); print(argv[i]); print(": "); print(strerror(fd)); print("\n"); return 1; }
    static char b[4096]; long n;
    while (lines > 0 && (n = read(fd, b, sizeof b)) > 0) {
        long k = 0;
        while (k < n && lines > 0) if (b[k++] == '\n') lines--;
        write(1, b, k);
    }
    return 0;
}
