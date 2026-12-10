/*
 * rust-os: the part of NVIDIA's nv-linux.h (and nv-mm.h) that nvidia-uvm uses. The
 * real header pulls in the whole Linux kernel; UVM needs only these few helpers.
 */
#ifndef _NV_LINUX_H_
#define _NV_LINUX_H_

#include "nvstatus.h"
#include "nv.h"
#include "conftest.h"
#include "nv-time.h"
#include <uvm-os.h>

#define NV_MAY_SLEEP() (!irqs_disabled() && !in_interrupt() && !rk_in_atomic())

static inline struct kmem_cache *nv_kmem_cache_create(const char *name, unsigned int size, unsigned int align) {
    return kmem_cache_create(name, size, align, 0, NULL);
}
#define NV_KMEM_CACHE_CREATE(name, type) nv_kmem_cache_create(name, sizeof(type), 0)
static inline void *nv_kmem_cache_zalloc(struct kmem_cache *k, gfp_t flags) { return kmem_cache_zalloc(k, flags); }

static inline void *nv_ioremap_cache(NvU64 phys, NvU64 size) { return ioremap_cache(phys, size); }
static inline void nv_iounmap(void *ptr, NvU64 size) { iounmap(ptr); }

static inline NvU8 nv_bar_index_to_os_bar_index(struct pci_dev *dev, NvU8 nv_bar_index) {
    NvU8 bar_index = 0, i;
    BUG_ON(nv_bar_index >= NV_GPU_NUM_BARS);
    for (i = 0; i < nv_bar_index; i++)
        bar_index += (pci_resource_flags(dev, bar_index) & PCI_BASE_ADDRESS_MEM_TYPE_64) ? 2 : 1;
    return bar_index;
}

/* nv-mm.h */
static inline void nv_mmap_read_lock(struct mm_struct *mm) { mmap_read_lock(mm); }
static inline void nv_mmap_read_unlock(struct mm_struct *mm) { mmap_read_unlock(mm); }
static inline void nv_mmap_write_lock(struct mm_struct *mm) { mmap_write_lock(mm); }
static inline void nv_mmap_write_unlock(struct mm_struct *mm) { mmap_write_unlock(mm); }
static inline int nv_mm_rwsem_is_locked(struct mm_struct *mm) { return rk_mmap_locked(mm); }
/* A key for UVM's lock-order tracking only. */
static inline struct rw_semaphore *nv_mmap_get_lock(struct mm_struct *mm) { return &mm->mmap_lock; }

/* nv-lock.h */
static inline int nv_down_read_interruptible(struct rw_semaphore *lock) {
    while (!down_read_trylock(lock)) {
        if (signal_pending(current)) return -EINTR;
        cond_resched();
    }
    return 0;
}

#define NV_PCI_DOMAIN_NUMBER(dev) ((NvU32)pci_domain_nr((dev)->bus))
#define NV_PCI_BUS_NUMBER(dev) ((dev)->bus->number)
#define NV_PCI_DEVFN(dev) ((dev)->devfn)
#define NV_GET_DOMAIN_BUS_AND_SLOT(domain, bus, devfn) pci_get_domain_bus_and_slot(domain, bus, devfn)

static inline NvBool nv_numa_node_has_memory(int node_id) { return node_id == 0; }

#define NV_GET_DEV_PAGEMAP(pfn) get_dev_pagemap(pfn, NULL)

#define NV_PIN_USER_PAGES(start, nr_pages, gup_flags, pages) \
    pin_user_pages(start, nr_pages, gup_flags, pages)
#define NV_PIN_USER_PAGES_REMOTE(mm, start, nr_pages, flags, pages, locked) \
    pin_user_pages_remote(mm, start, nr_pages, flags, pages, locked)
#define NV_GET_USER_PAGES_REMOTE(mm, start, nr_pages, flags, pages, locked) \
    get_user_pages_remote(mm, start, nr_pages, flags, pages, locked)
#define NV_UNPIN_USER_PAGE(page) unpin_user_page(page)

#endif
