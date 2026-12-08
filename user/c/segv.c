/* Tries to touch kernel memory. Page protections should stop it and the kernel
 * should kill just this process (exit status 139 = 128 + SIGSEGV). */
#include "sys.h"

int main(int argc, char **argv) {
    volatile unsigned short *vga = (unsigned short *)0xb8000; /* mapped, but kernel-only */
    print("Attempting to write to the kernel's VGA buffer at 0xb8000...\n");
    *vga = 0x4f21;
    print("...it worked?! (this should never print)\n");
    return 0;
}
