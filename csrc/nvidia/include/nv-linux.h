/* What NVIDIA's kernel-open/nvidia/nv_uvm_interface.c (compiled by nv-uvm-interface.c)
 * takes from Linux's nv-linux.h. The rest of the glue doesn't include this. */
#ifndef KELLOS_NV_LINUX_H
#define KELLOS_NV_LINUX_H
/* NVIDIA's nv-linux.h (common/inc) is next to nv_uvm_interface.h, so its quoted
 * include finds that one first: this makes it empty. */
#define _NV_LINUX_H_

#include "nv-glue.h"

#define NV_MAY_SLEEP() nv_may_sleep()
#define NV_INIT_MUTEX(s) sema_init(s, 1)

/* RM runs on the caller's stack (no alternate stacks: Linux's x86_64 default, where
 * these hand out NULL too). */
static inline int nv_kmem_cache_alloc_stack(nvidia_stack_t **sp) { *sp = NULL; return 0; }
static inline void nv_kmem_cache_free_stack(nvidia_stack_t *sp) { }

/* No ATS (it is an IBM POWER / Arm SMMU feature; Linux's x86 builds have it false),
 * and EnableUserNUMAManagement at its default (1: so UVM's CDMM mode is off). */
#define nv_ats_supported NV_FALSE
#define NVreg_EnableUserNUMAManagement 1

typedef atomic64_t atomic_long_t;
#define atomic_long_read(a) atomic64_read(a)
#define atomic_long_set(a, v) atomic64_set(a, v)

/* The GPU with this UUID (nv-uvm-interface.c; Linux's nv.c and nv-pci.c). */
int nvidia_dev_get_uuid(const NvU8 *uuid, nvidia_stack_t *sp);
void nvidia_dev_put_uuid(const NvU8 *uuid, nvidia_stack_t *sp);
int nvidia_dev_block_gc6(const NvU8 *uuid, nvidia_stack_t *sp);
int nvidia_dev_unblock_gc6(const NvU8 *uuid, nvidia_stack_t *sp);
int nvidia_dev_get_pci_info(const NvU8 *uuid, struct pci_dev **pci_dev_out, NvU64 *dma_start, NvU64 *dma_limit);

#endif
