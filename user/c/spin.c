/* Infinite loop in user mode: press Ctrl+C to kill it. */
#include "sys.h"

int main(void) {
    print("Spinning forever in ring 3. Press Ctrl+C to kill me.\n");
    for (;;) __asm__ volatile("");
}
