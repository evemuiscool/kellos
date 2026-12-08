/* ps: print the kernel's process table from /proc/ps */
#include "sys.h"
int main(void) {
    int fd = open("/proc/ps", O_RDONLY, 0);
    if (fd < 0) { print("ps: /proc/ps: "); print(strerror(fd)); print("\n"); return 1; }
    char b[1024]; long n;
    while ((n = read(fd, b, sizeof b)) > 0) write(1, b, n);
    return 0;
}
