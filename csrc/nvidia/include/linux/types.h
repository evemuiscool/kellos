/* rust-os shim: NVIDIA headers include <linux/types.h> for fixed-width types. */
#include <rustos/types.h>
#ifndef __aligned
#define __aligned(n) __attribute__((aligned(n)))
#endif
