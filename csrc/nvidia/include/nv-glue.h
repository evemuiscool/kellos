/* Shared by the rust-os NVIDIA glue (the .c files in csrc/nvidia): our kernel C API and NVIDIA's
 * kernel-interface headers (third_party/nvidia-open/kernel-open/common/inc). */
#ifndef RUSTOS_NV_GLUE_H
#define RUSTOS_NV_GLUE_H

#include <rustos/kernel.h>
#include <rustos/io.h>
#include <rustos/pci.h>
#include "os-interface.h"
#include "nv.h"

/* Linux's NV_MAY_SLEEP() is !irqs_disabled() && !in_interrupt() && !in_atomic(). Our
 * kernel runs kernel code with interrupts off and tracks sleepability in the preempt
 * count instead, so only the last two apply. */
static inline bool nv_may_sleep(void) { return !in_atomic() && !in_interrupt(); }

/* RM's log output (nv.c): line-buffered, since RM builds lines out of several calls. */
int nv_vlog(NvU32 debuglevel, const char *fmt, va_list ap);
void nv_log_str(NvU32 debuglevel, const char *s);

#endif
