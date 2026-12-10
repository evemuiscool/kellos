/* rust-os glue for NVIDIA's resource manager: the interface nvidia-modeset uses
 * (Linux's kernel-open/nvidia/nv-modeset-interface.c plus nvidia_dev_get/put).
 *
 * nvidia-modeset (csrc/nvidia-modeset) gets this table with nvidia_get_rm_ops(): the
 * GPU list, opening a GPU on behalf of an in-kernel client (as opening /dev/nvidiaN
 * would: the first open brings the GPU up), and rm_kernel_rmapi_op for its RM calls.
 *
 * The suspend/resume/remove/probe callbacks it registers are kept but never called:
 * we have no power management or GPU hot-plug, and probe only matters to nvidia-drm. */
#include "nv-glue.h"
#include <rustos/fs.h>
#include "nv-modeset-interface.h"
#include "nv-chardev-numbers.h"

static const nvidia_modeset_callbacks_t *nv_modeset_callbacks;

/* gcc builds don't use RM's alternate stacks (rm_is_altstack_in_use): sp stays NULL. */
static int nvidia_modeset_rm_ops_alloc_stack(nvidia_stack_t **sp) {
    *sp = NULL;
    return 0;
}

static void nvidia_modeset_rm_ops_free_stack(nvidia_stack_t *sp) { }

static int nvidia_modeset_set_callbacks(const nvidia_modeset_callbacks_t *cb) {
    if ((nv_modeset_callbacks != NULL && cb != NULL) || (nv_modeset_callbacks == NULL && cb == NULL))
        return -EINVAL;
    nv_modeset_callbacks = cb;
    return 0;
}

static void nvidia_modeset_get_gpu_info(nv_gpu_info_t *gpu_info, nv_dev_t *d) {
    nv_state_t *nv = &d->nv_state;
    memset(gpu_info, 0, sizeof *gpu_info);
    gpu_info->gpu_id = nv->gpu_id;
    gpu_info->pci_info.domain = nv->pci_info.domain;
    gpu_info->pci_info.bus = nv->pci_info.bus;
    gpu_info->pci_info.slot = nv->pci_info.slot;
    gpu_info->pci_info.function = nv->pci_info.function;
    gpu_info->needs_numa_setup = NV_FALSE; /* no NUMA-onlined GPU memory */
    gpu_info->is_soc_disp = NV_FALSE;
    gpu_info->os_device_ptr = d->pci_dev; /* Linux: the struct device; only nvidia-drm uses it */
}

/* gpu_info has NV_MAX_GPUS entries. */
static NvU32 nvidia_modeset_enumerate_gpus(nv_gpu_info_t *gpu_info) {
    unsigned int count = 0;
    mutex_lock(&nv_devices_lock);
    for (nv_dev_t *d = nv_devices; d; d = d->next) {
        if (count >= NV_MAX_GPUS) {
            nv_printf(NV_DBG_WARNINGS, "NVRM: More than %d GPUs found.", NV_MAX_GPUS);
            count = 0;
            break;
        }
        nvidia_modeset_get_gpu_info(&gpu_info[count++], d);
    }
    mutex_unlock(&nv_devices_lock);
    return count;
}

/* Linux's nvidia_dev_get: the in-kernel equivalent of opening /dev/nvidiaN. A client
 * that is not reset-aware is counted, so RM refuses GPU resets while it is attached. */
static int nvidia_dev_get(NvU32 gpu_id, nvidia_stack_t *sp, NvBool reset_aware) {
    nv_dev_t *d = nv_find_gpu_id(gpu_id);
    if (!d) return -ENODEV;
    down(&d->ldata_lock);
    int rc = nv_open_gpu(d);
    if (rc == 0 && !reset_aware)
        WARN_ON(rm_set_external_kernel_client_count(sp, &d->nv_state, NV_TRUE) != NV_OK);
    up(&d->ldata_lock);
    return rc;
}

/* Linux's nvidia_dev_put. The count is dropped before the close (Linux does it after),
 * so RM is never asked to change it on a GPU the close just shut down. */
static void nvidia_dev_put(NvU32 gpu_id, nvidia_stack_t *sp, NvBool reset_aware) {
    nv_dev_t *d = nv_find_gpu_id(gpu_id);
    if (!d) return;
    down(&d->ldata_lock);
    if (!reset_aware)
        WARN_ON(rm_set_external_kernel_client_count(sp, &d->nv_state, NV_FALSE) != NV_OK);
    nv_close_gpu(d);
    up(&d->ldata_lock);
}

NV_STATUS nvidia_get_rm_ops(nvidia_modeset_rm_ops_t *rm_ops) {
    const nvidia_modeset_rm_ops_t local_rm_ops = {
        .version_string = NV_VERSION_STRING,
        /* Video memory may be mapped write-combining: we program PAT (pat.rs). */
        .system_info = { .allow_write_combining = NV_TRUE },
        .alloc_stack = nvidia_modeset_rm_ops_alloc_stack,
        .free_stack = nvidia_modeset_rm_ops_free_stack,
        .enumerate_gpus = nvidia_modeset_enumerate_gpus,
        .open_gpu = nvidia_dev_get,
        .close_gpu = nvidia_dev_put,
        .op = rm_kernel_rmapi_op, /* nv-kernel.o */
        .set_callbacks = nvidia_modeset_set_callbacks,
    };

    if (strcmp(rm_ops->version_string, NV_VERSION_STRING) != 0) {
        rm_ops->version_string = NV_VERSION_STRING;
        return NV_ERR_GENERIC;
    }
    *rm_ops = local_rm_ops;
    return NV_OK;
}

/* ---------------- other minors of major 195 ---------------- */

static const struct file_operations *nv_modeset_fops;

int nv_register_modeset_fops(const struct file_operations *fops) {
    if (fops && nv_modeset_fops) return -EBUSY;
    WRITE_ONCE(nv_modeset_fops, fops);
    return 0;
}

const struct file_operations *nv_minor_fops(const struct file *f) {
    return iminor(f) == NV_MINOR_DEVICE_NUMBER_MODESET_DEVICE ? READ_ONCE(nv_modeset_fops) : NULL;
}
