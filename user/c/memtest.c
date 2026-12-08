/* Exercises brk() and anonymous mmap()/munmap(). */
#include "sys.h"

int main(void) {
    char *start = (char *)sys_brk(0);
    print("brk start "); print_hex((unsigned long)start); print("\n");

    size_t n = 64 * 1024;
    char *end = (char *)sys_brk(start + n);
    if (end != start + n) { print("brk grow failed\n"); return 1; }
    for (size_t i = 0; i < n; i++) start[i] = (char)i;
    long sum = 0;
    for (size_t i = 0; i < n; i++) sum += (unsigned char)start[i];
    print("brk: grew by 64 KiB, checksum "); print_num(sum); print("\n");

    size_t len = 1024 * 1024;
    unsigned long *m = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if ((long)m < 0) { print("mmap failed\n"); return 2; }
    for (size_t i = 0; i < len / 8; i++) m[i] = i * 3;
    for (size_t i = 0; i < len / 8; i++) if (m[i] != i * 3) { print("mmap verify failed\n"); return 3; }
    print("mmap: 1 MiB at "); print_hex((unsigned long)m); print(" written and verified\n");
    if (munmap(m, len) != 0) { print("munmap failed\n"); return 4; }
    print("munmap ok\n");
    return 0;
}
