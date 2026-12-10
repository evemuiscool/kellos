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

/* ---------------- device and file state (nv-chrdev.c) ---------------- */

/* What RM's nv_dma_device_t points at (opaque to RM): the device DMA is done for. */
struct nv_dma_device {
    struct device *dev;
    NvU64 addressable_limit;      /* nv_set_dma_address_size */
};

/* ---------------- kernel-thread queues (nv-queue.c) ---------------- */

/* Linux's nv_kthread_q: one kernel thread running queued items in order. Items may
 * sleep; scheduling works from any context, IRQ handlers included. */
typedef struct nvq_item {
    struct nvq_item *next;
    void (*fn)(void *arg);
    void *arg;
    NvBool queued;               /* on the list (a queued item isn't queued twice) */
} nvq_item_t;

/* RM's opaque struct os_work_queue is one of these (nv->queue). */
struct os_work_queue {
    spinlock_t lock;
    nvq_item_t *head, *tail;
    wait_queue_head_t wq;        /* the thread waits here for items */
    wait_queue_head_t done_wq;   /* flushers wait here */
    u64 queued, done;            /* items queued / finished so far */
    struct task_struct *thread;
    NvBool unload_flush;         /* os_is_queue_flush_ongoing */
};

static inline void nvq_item_init(nvq_item_t *it, void (*fn)(void *), void *arg) {
    it->next = NULL;
    it->fn = fn;
    it->arg = arg;
    it->queued = NV_FALSE;
}
int nvq_init(struct os_work_queue *q, const char *name);  /* starts the thread */
void nvq_stop(struct os_work_queue *q);                   /* flush, then stop; no-op if not started */
NvBool nvq_schedule(struct os_work_queue *q, nvq_item_t *it);
void nvq_flush(struct os_work_queue *q);                  /* everything queued so far has run */

/* The driver-wide queue (Linux's nv_kthread_q), for os_queue_work_item(NULL, ...). */
extern struct os_work_queue nv_global_queue;

/* Linux's nv_linux_state_t, cut down to what the glue uses: one per device node
 * (the control device, and each GPU probed in nv-pci.c). nv_state.os_state points
 * back here. */
typedef struct nv_dev {
    nv_state_t nv_state;
    struct semaphore ldata_lock;  /* open/close and per-device data */
    atomic64_t usage_count;       /* open files */
    NvU32 minor_num;
    NvU64 numa_memblock_size;     /* NV_ESC_SYS_PARAMS (control device) */
    /* GPUs only: */
    struct pci_dev *pci_dev;
    nv_dma_device_t dma_dev;
    struct nv_dev *next;          /* nv_devices list (nv-pci.c) */
    /* GPU bring-up (nv-gpu.c), set up by nv_start_device: */
    int irq;                      /* vector from pci_irq_vector, or -1 */
    struct os_work_queue bh_queue;          /* rm_isr_bh (Linux: the threaded IRQ handler) */
    struct os_work_queue bh_unlocked_queue; /* rm_isr_bh_unlocked (Linux: bottom_half_q) */
    struct os_work_queue queue;             /* nv->queue: os_queue_work_item for this GPU */
    nvq_item_t bh_item, bh_unlocked_item;
    void *isr_bh_unlocked_mutex;
    struct timer_list rc_timer;   /* nv_start_rc_timer: rm_run_rc_callback every second */
    /* User mappings of the GPU's BARs (nv-mmap.c). RM revokes them around power
     * transitions under mmap_lock; faults then wait for safe_to_mmap. */
    struct semaphore mmap_lock;
    NvBool all_mappings_revoked, safe_to_mmap;
    NvBool gpu_wakeup_callback_needed;
} nv_dev_t;

static inline nv_dev_t *nv_dev_of(nv_state_t *nv) { return (nv_dev_t *)nv->os_state; }

/* One event RM posted to a file, waiting for NV_ESC_RM_GET_EVENT_DATA. */
typedef struct nv_event_node {
    struct nv_event_node *next;
    nv_event_t event;
} nv_event_node_t;

/* Linux's nv_linux_file_private_t, cut down: the per-open state of a device file.
 * RM sees only nvfp. */
typedef struct nv_file {
    nv_file_private_t nvfp;
    nv_dev_t *dev;
    struct file *file;
    spinlock_t fp_lock;                    /* the event queue */
    wait_queue_head_t waitqueue;           /* poll() for events */
    nv_event_node_t *event_head, *event_tail;
    NvBool dataless_event_pending;
    NvU32 *attached_gpus;                  /* NV_ESC_ATTACH_GPUS_TO_FD */
    size_t num_attached_gpus;
    /* What mmap() of this file maps (nv-mmap.c): RM sets it in NV_ESC_RM_MAP_MEMORY
     * (nv_add_mapping_context_to_file), once per file, as on Linux. */
    struct rw_semaphore va_lock;
    struct nv_mmap_ctx *mmap_ctx;
} nv_file_t;

static inline nv_file_t *nv_file_of(nv_file_private_t *nvfp) { return container_of(nvfp, nv_file_t, nvfp); }

int nv_module_state_init(nvidia_stack_t *sp);
/* The nvUvmInterface layer's state (nv-uvm-interface.c; nv-proto.h on Linux), and
 * UVM's interrupt top half: NV_OK if the interrupt was UVM's. */
int nv_uvm_init(void);
void nv_uvm_exit(void);
NV_STATUS nv_uvm_event_interrupt(const NvU8 *uuid);
/* nvidia's module_init result (nv.c): 1 loaded, <0 the error, 0 not run. */
extern int rk_nv_rm_state;

/* ---------------- memory RM tracks (nv-vm.c), Linux's nv_alloc_t ---------------- */

/* One allocation's pages, as RM's pAllocPrivate: system memory nv_alloc_pages
 * allocated (owned), or pages registered with RM (user pages, physical addresses,
 * aliased guest/carveout pages) that belong to someone else. */
typedef struct nv_sysmem {
    NvU64 num_pages;       /* 4 KiB pages */
    NvU32 cache_type;      /* NV_MEMORY_* */
    NvU32 chunk_pages;     /* pages per physically contiguous chunk (contig: num_pages) */
    NvBool contig;
    NvBool owned;          /* nv_alloc_pages's frames: freed with the allocation */
    NvBool uncached_alias; /* the physical-map alias was switched away from WB */
    NvBool user;           /* nv_register_user_pages: user_pages goes back to RM */
    NvBool physical;       /* nv_register_phys_pages / nv_alias_pages: maybe not RAM */
    void *user_pages;
    void *import_priv;
    atomic64_t usage_count; /* RM's reference + user mappings (+ files set up to map it) */
    NvU64 phys[];          /* each 4 KiB page */
} nv_sysmem_t;

/* Drop a reference; the last one frees it (and owned frames). May sleep. */
void nv_sysmem_put(nv_sysmem_t *m);

/* ---------------- user mappings (nv-mmap.c) ---------------- */

struct file;
struct vm_area_struct;
int nvidia_mmap(struct file *f, struct vm_area_struct *vma);
/* The file is closing: drop its mapping context. */
void nv_file_free_mmap(nv_file_t *nvf);
int nv_register_chrdev(void);

/* ---------------- GPUs (nv-pci.c) ---------------- */

/* Probed GPUs, in probe order; the list only grows (no hot-unplug). Readers take
 * nv_devices_lock (a mutex: lookups happen in process context). */
extern nv_dev_t *nv_devices;
extern struct mutex nv_devices_lock;
extern NvU32 num_nv_devices;
int nv_pci_register_driver(void);
nv_dev_t *nv_find_minor(NvU32 minor);
nv_dev_t *nv_find_gpu_id(NvU32 gpu_id);   /* RM's GPU ID (nv_state_t.gpu_id) */

/* GPU bring-up and teardown (nv-gpu.c): Linux's nv_open_device/nv_close_device, with
 * the device's ldata_lock held. */
int nv_open_gpu(nv_dev_t *d);
void nv_close_gpu(nv_dev_t *d);

/* ---------------- other minors of major 195 (nv-modeset-interface.c) ---------------- */

/* Our char devices are registered per major, so /dev/nvidia-modeset (minor 254) goes
 * through nvidia_fops, which hands its files to these ops (nvidia-modeset's). Its
 * files are not nv_file_t: RM never gets them. */
struct file_operations;
int nv_register_modeset_fops(const struct file_operations *fops);  /* NULL unregisters */
const struct file_operations *nv_minor_fops(const struct file *f); /* NULL: an RM file */

/* Linux's nv_check_gpu_state: BOOT_0 reads all-ones once the GPU fell off the bus.
 * The control device has no BAR0 (nv->regs is NULL): always OK. */
static inline NV_STATUS nv_check_gpu_state(nv_state_t *nv) {
    if (!nv->regs) return NV_OK;
    volatile NvU32 *regs = (volatile NvU32 *)nv->regs->map;
    if (regs && *regs == 0xffffffffu) return NV_ERR_GPU_IS_LOST;
    return NV_OK;
}

/* RM's log output (nv.c): line-buffered, since RM builds lines out of several calls. */
int nv_vlog(NvU32 debuglevel, const char *fmt, va_list ap);
void nv_log_str(NvU32 debuglevel, const char *s);

#endif
