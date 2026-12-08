#include "sys.h"

int main(int argc, char **argv) {
    print("Hello from user space! (a static Linux x86_64 ELF built with gcc)\n");

    unsigned short cs;
    __asm__ volatile("mov %%cs, %0" : "=r"(cs));
    print("  running in ring "); print_num(cs & 3); print("\n");

    print("  pid "); print_num(getpid()); print(", uid "); print_num(getuid()); print("\n");

    struct utsname u;
    uname(&u);
    print("  uname: "); print(u.sysname); print(" "); print(u.release); print(" "); print(u.machine); print("\n");

    print("  argc = "); print_num(argc); print(":");
    for (int i = 0; i < argc; i++) { print(" ["); print(argv[i]); print("]"); }
    print("\n");
    return 0;
}
