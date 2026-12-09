/* The few libgcc helpers GCC emits calls to for -mgeneral-regs-only code that Rust's
 * compiler_builtins doesn't provide (it has the division and shift ones). Weak, so a
 * real libgcc (or compiler_builtins) copy wins if one is ever linked. */
#include <rustos/types.h>

#define WEAK __attribute__((weak))

WEAK int __popcountsi2(unsigned int x) {
    x = x - ((x >> 1) & 0x55555555u);
    x = (x & 0x33333333u) + ((x >> 2) & 0x33333333u);
    return (int)((((x + (x >> 4)) & 0x0f0f0f0fu) * 0x01010101u) >> 24);
}

WEAK int __popcountdi2(unsigned long x) {
    return __popcountsi2((unsigned int)x) + __popcountsi2((unsigned int)(x >> 32));
}

WEAK int __paritysi2(unsigned int x) { return __popcountsi2(x) & 1; }
WEAK int __paritydi2(unsigned long x) { return __popcountdi2(x) & 1; }
