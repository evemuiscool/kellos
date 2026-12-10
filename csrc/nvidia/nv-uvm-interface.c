/* The nvidia side of nvidia-uvm (RUSTOS_NVIDIA_UVM=1): NVIDIA's own
 * kernel-open/nvidia/nv_uvm_interface.c, unchanged (the nvUvmInterface* calls UVM makes
 * into RM, and the callbacks RM makes into UVM), and what it needs from Linux's nv.c
 * and nv-pci.c: finding and holding a GPU by UUID. Without UVM, the RM hooks UVM
 * would get are no-ops. */
#include "nv-glue.h"

#if RUSTOS_NVIDIA_UVM

#define NV_UVM_ENABLE 1
#include "nv-linux.h" /* ours (csrc/nvidia/include), before NVIDIA's */
#include "../../third_party/nvidia-open/kernel-open/nvidia/nv_uvm_interface.c"

/* Linux's find_uuid_candidate (missing_ok) and find_uuid: the GPU whose cached UUID
 * is `uuid`, or (missing_ok) failing that one whose UUID RM hasn't read yet. Returns
 * it with ldata_lock held. */
static nv_dev_t *find_uuid_locked(const NvU8 *uuid, bool missing_ok) {
    nv_dev_t *d = NULL;
    mutex_lock(&nv_devices_lock);
    for (int use_missing = 0; use_missing <= (int)missing_ok; use_missing++) {
        bool has_missing = false;
        for (d = nv_devices; d; d = d->next) {
            down(&d->ldata_lock);
            const NvU8 *u = nv_get_cached_uuid(&d->nv_state);
            if (u ? memcmp(u, uuid, GPU_UUID_LEN) == 0 : use_missing) goto out;
            if (!u) has_missing = true;
            up(&d->ldata_lock);
        }
        if (!has_missing) break;
    }
    d = NULL;
out:
    mutex_unlock(&nv_devices_lock);
    return d;
}

/* Like nvidia_dev_get (nv-modeset-interface.c), by UUID: opens the GPU (bringing it
 * up if nobody has it open), and counts the external kernel client. */
int nvidia_dev_get_uuid(const NvU8 *uuid, nvidia_stack_t *sp) {
    nv_dev_t *d = find_uuid_locked(uuid, true);
    int rc = 0;
    while (d) {
        /* A GPU missing its UUID is opened so RM reads it (nv_start_device). */
        rc = nv_open_gpu(d);
        if (rc != 0) goto out;
        const NvU8 *u = nv_get_cached_uuid(&d->nv_state);
        WARN_ON(!u);
        if (u && memcmp(u, uuid, GPU_UUID_LEN) == 0) break;
        nv_close_gpu(d);
        up(&d->ldata_lock);
        d = find_uuid_locked(uuid, true);
    }
    if (d) WARN_ON(rm_set_external_kernel_client_count(sp, &d->nv_state, NV_TRUE) != NV_OK);
    else rc = -ENODEV;
out:
    if (d) up(&d->ldata_lock);
    return rc;
}

/* As nvidia_dev_put (nv-modeset-interface.c): the count goes before the close. */
void nvidia_dev_put_uuid(const NvU8 *uuid, nvidia_stack_t *sp) {
    nv_dev_t *d = find_uuid_locked(uuid, false);
    if (!d) return;
    WARN_ON(rm_set_external_kernel_client_count(sp, &d->nv_state, NV_FALSE) != NV_OK);
    nv_close_gpu(d);
    up(&d->ldata_lock);
}

int nvidia_dev_block_gc6(const NvU8 *uuid, nvidia_stack_t *sp) {
    nv_dev_t *d = find_uuid_locked(uuid, false);
    if (!d) return -ENODEV;
    int rc = rm_ref_dynamic_power(sp, &d->nv_state, NV_DYNAMIC_PM_FINE) == NV_OK ? 0 : -EINVAL;
    up(&d->ldata_lock);
    return rc;
}

int nvidia_dev_unblock_gc6(const NvU8 *uuid, nvidia_stack_t *sp) {
    nv_dev_t *d = find_uuid_locked(uuid, false);
    if (!d) return -ENODEV;
    rm_unref_dynamic_power(sp, &d->nv_state, NV_DYNAMIC_PM_FINE);
    up(&d->ldata_lock);
    return 0;
}

/* The GPU's PCI device and the DMA addresses it can reach (nv_set_dma_address_size). */
int nvidia_dev_get_pci_info(const NvU8 *uuid, struct pci_dev **pci_dev_out, NvU64 *dma_start, NvU64 *dma_limit) {
    nv_dev_t *d = find_uuid_locked(uuid, false);
    if (!d) return -ENODEV;
    *pci_dev_out = d->pci_dev;
    *dma_start = 0;
    *dma_limit = d->dma_dev.addressable_limit;
    up(&d->ldata_lock);
    return 0;
}

/* RM's hooks into UVM (Linux's nv.c). */
void NV_API_CALL nv_schedule_uvm_isr(nv_state_t *nv) { nv_uvm_event_interrupt(nv_get_cached_uuid(nv)); }
NV_STATUS NV_API_CALL nv_schedule_uvm_drain_p2p(NvU8 *uuid) { return nv_uvm_drain_P2P(uuid); }
void NV_API_CALL nv_schedule_uvm_resume_p2p(NvU8 *uuid) { nv_uvm_resume_P2P(uuid); }

#else

int nv_uvm_init(void) { return 0; }
void nv_uvm_exit(void) { }
NV_STATUS nv_uvm_event_interrupt(const NvU8 *uuid) { return NV_ERR_NO_INTR_PENDING; }
void NV_API_CALL nv_schedule_uvm_isr(nv_state_t *nv) {}
NV_STATUS NV_API_CALL nv_schedule_uvm_drain_p2p(NvU8 *uuid) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_schedule_uvm_resume_p2p(NvU8 *uuid) {}

#endif
