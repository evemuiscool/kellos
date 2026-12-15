/* Syzkaller regression: read_cstr added a page to the string's address before checking
 * it, so a pointer into the last page of the address space panicked the kernel ("attempt
 * to add with overflow"). Passes if every call returns EFAULT. */
#include "sys.h"

#define SYS_access 21
#define SYS_rename 82
#define SYS_mount 165
#define EFAULT 14

static int fails;
static void check(const char *what, long r) {
    if (r != -EFAULT) { print("repro_badstr: FAIL "); print(what); print(" "); print_num(r); print("\n"); fails++; }
}

int main(void) {
    static const unsigned long bad[4] = { -1UL, -4095UL, -4096UL, 0x8000000000000000UL };
    for (int i = 0; i < 4; i++) {
        check("open", syscall3(SYS_open, bad[i], 0, 0));
        check("access", syscall3(SYS_access, bad[i], 0, 0));
        check("chdir", syscall3(SYS_chdir, bad[i], 0, 0));
        check("rename", syscall3(SYS_rename, "/tmp", bad[i], 0));
        check("execve", syscall3(SYS_execve, bad[i], 0, 0));
        check("mount", syscall6(SYS_mount, (long)"none", (long)"/tmp", bad[i], 0, 0, 0));
        check("mount source", syscall6(SYS_mount, bad[i], (long)"/tmp", (long)"tmpfs", 0, 0, 0));
    }
    if (fails) return 1;
    print("repro_badstr: ok\n");
    return 0;
}
