/* rust-os glue for NVIDIA's resource manager: bringing a GPU up and down.
 *
 * Linux's nv_open_device / nv_start_device / nv_stop_device / nv_shutdown_adapter
 * (kernel-open/nvidia/nv.c), run on the first open of /dev/nvidiaN and the last close:
 * interrupt (MSI, else INTx), the bottom-half queues and the GPU's work queue, then
 * rm_init_adapter, which boots GSP-RM on Turing and later (firmware from nv-vm.c's
 * nv_get_firmware) and initialises the GPU's memory and engines.
 *
 * Left out: MSI-X (RM allows it only on newer chips), the deferred-open kthread, ACPI
 * notifiers, NUMA, persistence mode, dynamic power management beyond RM's own
 * reference counting, and FLR on failure.
 *
 * Interrupts: our IRQ handlers run in hard-IRQ context on CPU 0, as Linux's top half
 * does. rm_isr decides whether the GPU-locked bottom half (rm_isr_bh; Linux: the
 * threaded handler) or the unlocked one for MMU faults (rm_isr_bh_unlocked; Linux:
 * bottom_half_q) must run, and each has its own kernel thread here.
 *
 * Every step is logged at KERN_INFO with its duration, since on bare metal the USB
 * stick's log is the only record of how far bring-up got. */
#include "nv-glue.h"
#include <rustos/fs.h>
#include "nv-chardev-numbers.h"

static void nv_log_step(nv_state_t *nv, const char *what, u64 t0, int rc) {
    printk(KERN_INFO "NVRM: %04x:%02x:%02x.0: %s: %s (%llu ms)\n", nv->pci_info.domain, nv->pci_info.bus,
           nv->pci_info.slot, what, rc == 0 ? "ok" : "FAILED", (ktime_get_ns() - t0) / NSEC_PER_MSEC);
}

/* ---------------- interrupts ---------------- */

static irqreturn_t nvidia_isr(int irq, void *arg) {
    nv_dev_t *d = arg;
    nv_state_t *nv = &d->nv_state;
    NvU32 need_bh = 0, faults = 0;

    rm_gpu_handle_mmu_faults(NULL, nv, &faults);
    NvBool handled = rm_isr(NULL, nv, &need_bh);

    if (need_bh)
        nvq_schedule(&d->bh_queue, &d->bh_item);
    else if (faults)
        nvq_schedule(&d->bh_unlocked_queue, &d->bh_unlocked_item);

    /* An MSI is never someone else's (Linux counts unhandled ones and claims them). */
    if (nv->flags & NV_FLAG_USES_MSI) return IRQ_HANDLED;
    return (handled || faults || need_bh) ? IRQ_HANDLED : IRQ_NONE;
}

static void nvidia_isr_bh(void *arg) {
    nv_state_t *nv = arg;
    if (nv_check_gpu_state(nv) == NV_ERR_GPU_IS_LOST) {
        nv_printf(NV_DBG_INFO, "NVRM: GPU is lost, skipping ISR bottom half\n");
        return;
    }
    rm_isr_bh(NULL, nv);
}

static void nvidia_isr_bh_unlocked(void *arg) {
    nv_state_t *nv = arg;
    nv_dev_t *d = nv_dev_of(nv);
    if (os_acquire_mutex(d->isr_bh_unlocked_mutex) != NV_OK) {
        nv_printf(NV_DBG_ERRORS, "NVRM: %s: Unable to take bottom_half mutex!\n", __func__);
        return;
    }
    if (nv_check_gpu_state(nv) == NV_ERR_GPU_IS_LOST)
        nv_printf(NV_DBG_INFO, "NVRM: GPU is lost, skipping unlocked ISR bottom half\n");
    else
        rm_isr_bh_unlocked(NULL, nv);
    os_release_mutex(d->isr_bh_unlocked_mutex);
}

static int nv_setup_irq(nv_dev_t *d) {
    nv_state_t *nv = &d->nv_state;
    struct pci_dev *p = d->pci_dev;
    NvU32 msi_config = 1;

    rm_read_registry_dword(NULL, nv, "EnableMSI", &msi_config); /* nv-reg.h NV_REG_ENABLE_MSI */
    int n = -ENODEV;
    if (msi_config == 1 && pci_find_capability(p, PCI_CAP_ID_MSI)) {
        n = pci_alloc_irq_vectors(p, 1, 1, PCI_IRQ_MSI);
        if (n == 1) nv->flags |= NV_FLAG_USES_MSI;
        else nv_printf(NV_DBG_ERRORS, "NVRM: %s: failed to enable MSI (%d), using legacy interrupts\n", pci_name(p), n);
    }
    if (n != 1) {
        n = pci_alloc_irq_vectors(p, 1, 1, PCI_IRQ_INTX);
        if (n != 1) {
            NV_DEV_PRINTF(NV_DBG_ERRORS, nv, "No interrupts of any type are available. Cannot use this GPU.\n");
            return -EIO;
        }
    }
    d->irq = pci_irq_vector(p, 0);
    nv->interrupt_line = d->irq;

    int rc = request_irq(d->irq, nvidia_isr, (nv->flags & NV_FLAG_USES_MSI) ? 0 : IRQF_SHARED, "nvidia", d);
    if (rc != 0) {
        NV_DEV_PRINTF(NV_DBG_ERRORS, nv, "request_irq() failed (%d)\n", rc);
        pci_free_irq_vectors(p);
        nv->flags &= ~NV_FLAG_USES_MSI;
        d->irq = -1;
        return rc;
    }
    printk(KERN_INFO "NVRM: %s: interrupt: %s, vector %d\n", pci_name(p),
           (nv->flags & NV_FLAG_USES_MSI) ? "MSI" : "INTx", d->irq);
    return 0;
}

static void nv_free_irq(nv_dev_t *d) {
    if (d->irq < 0) return;
    free_irq(d->irq, d);
    pci_free_irq_vectors(d->pci_dev);
    d->nv_state.flags &= ~NV_FLAG_USES_MSI;
    d->irq = -1;
}

/* ---------------- queues ---------------- */

static int nv_start_queues(nv_dev_t *d) {
    nv_state_t *nv = &d->nv_state;
    int rc = os_alloc_mutex(&d->isr_bh_unlocked_mutex);
    if (rc != 0) return -ENOMEM;
    nvq_item_init(&d->bh_item, nvidia_isr_bh, nv);
    nvq_item_init(&d->bh_unlocked_item, nvidia_isr_bh_unlocked, nv);
    if ((rc = nvq_init(&d->bh_queue, "nv_irq_bh")) != 0) return rc;
    if ((rc = nvq_init(&d->bh_unlocked_queue, "nv_bh_unlocked")) != 0) return rc;
    if ((rc = nvq_init(&d->queue, "nv_queue")) != 0) return rc;
    nv->queue = &d->queue;
    return 0;
}

/* Safe on partly started state. */
static void nv_stop_queues(nv_dev_t *d) {
    nv_state_t *nv = &d->nv_state;
    nvq_stop(&d->bh_queue);
    nvq_stop(&d->bh_unlocked_queue);
    if (nv->queue) {
        nv->queue = NULL;
        nvq_stop(&d->queue);
    }
    if (d->isr_bh_unlocked_mutex) {
        os_free_mutex(d->isr_bh_unlocked_mutex);
        d->isr_bh_unlocked_mutex = NULL;
    }
}

/* ---------------- start / stop ---------------- */

static int nv_start_device(nv_dev_t *d) {
    nv_state_t *nv = &d->nv_state;
    int rc;
    u64 t0;

    if (nv->pci_info.device_id == 0) {
        nv_printf(NV_DBG_ERRORS, "NVRM: open of non-existent GPU with minor number %d\n", d->minor_num);
        return -ENXIO;
    }
    if (rm_ref_dynamic_power(NULL, nv, NV_DYNAMIC_PM_COARSE) != NV_OK) return -EINVAL;

    if ((rc = nv_setup_irq(d)) != 0) goto failed;
    if ((rc = nv_start_queues(d)) != 0) goto failed_irq;

    printk(KERN_INFO "NVRM: %s: rm_init_adapter (GPU bring-up%s)...\n", pci_name(d->pci_dev),
           nv->request_firmware ? ", GSP firmware" : "");
    t0 = ktime_get_ns();
    if (!rm_init_adapter(NULL, nv)) {
        nv_log_step(nv, "rm_init_adapter", t0, -1);
        NV_DEV_PRINTF(NV_DBG_ERRORS, nv, "rm_init_adapter failed, device minor number %d\n", d->minor_num);
        rc = -EIO;
        goto failed_irq;
    }
    nv_log_step(nv, "rm_init_adapter", t0, 0);

    (void)rm_get_gpu_uuid_raw(NULL, nv);
    nv->flags |= NV_FLAG_INITIALIZED;
    rm_request_dnotifier_state(NULL, nv);
    rm_unref_dynamic_power(NULL, nv, NV_DYNAMIC_PM_FINE);
    return 0;

failed_irq:
    /* The IRQ first (free_irq waits for a running handler), so nothing queues a
     * bottom half once the queues are flushed and stopped. */
    nv_free_irq(d);
    nv_stop_queues(d);
failed:
    rm_unref_dynamic_power(NULL, nv, NV_DYNAMIC_PM_COARSE);
    return rc;
}

static void nv_stop_device(nv_dev_t *d) {
    nv_state_t *nv = &d->nv_state;
    u64 t0 = ktime_get_ns();

    rm_ref_dynamic_power(NULL, nv, NV_DYNAMIC_PM_FINE);
    /* Linux's nv_shutdown_adapter. */
    rm_disable_adapter(NULL, nv);
    nv_free_irq(d);
    nv_stop_queues(d);
    rm_shutdown_adapter(NULL, nv);
    nv->flags &= ~NV_FLAG_INITIALIZED;
    rm_unref_dynamic_power(NULL, nv, NV_DYNAMIC_PM_COARSE);
    nv_log_step(nv, "GPU shut down", t0, 0);
}

int nv_open_gpu(nv_dev_t *d) {
    nv_state_t *nv = &d->nv_state;

    if (nv->flags & NV_FLAG_EXCLUDE) {
        NV_DEV_PRINTF(NV_DBG_ERRORS, nv, "open() not permitted for excluded GPU\n");
        return -EPERM;
    }
    if (nv_check_gpu_state(nv) == NV_ERR_GPU_IS_LOST) {
        NV_DEV_PRINTF(NV_DBG_INFO, nv, "Device in removal process\n");
        return -ENODEV;
    }
    if (!(nv->flags & NV_FLAG_INITIALIZED)) {
        if (atomic64_read(&d->usage_count) != 0) {
            NV_DEV_PRINTF(NV_DBG_ERRORS, nv, "Minor device %u is referenced without being open!\n", d->minor_num);
            return -EBUSY;
        }
        int rc = nv_start_device(d);
        if (rc != 0) return rc;
    } else if (rm_is_device_sequestered(NULL, nv)) {
        NV_DEV_PRINTF(NV_DBG_ERRORS, nv, "Device is currently unavailable\n");
        return -EBUSY;
    }
    atomic64_inc(&d->usage_count);
    return 0;
}

void nv_close_gpu(nv_dev_t *d) {
    if (atomic64_read(&d->usage_count) == 0) {
        nv_printf(NV_DBG_ERRORS, "NVRM: Attempting to close unopened minor device %u!\n", d->minor_num);
        return;
    }
    if (atomic64_dec_and_test(&d->usage_count)) nv_stop_device(d);
}

/* ---------------- user-mapping revocation ---------------- */

/* RM revokes user mappings of GPU memory around power transitions and resets, under
 * this lock. Nothing maps GPU memory yet, so there is nothing to revoke; the state is
 * kept so RM's checks see what Linux would report. */
void NV_API_CALL nv_acquire_mmap_lock(nv_state_t *nv) { down(&nv_dev_of(nv)->mmap_lock); }
void NV_API_CALL nv_release_mmap_lock(nv_state_t *nv) { up(&nv_dev_of(nv)->mmap_lock); }

NvBool NV_API_CALL nv_get_all_mappings_revoked_locked(nv_state_t *nv) { return nv_dev_of(nv)->all_mappings_revoked; }

void NV_API_CALL nv_set_safe_to_mmap_locked(nv_state_t *nv, NvBool safe_to_mmap) {
    nv_dev_t *d = nv_dev_of(nv);
    d->safe_to_mmap = safe_to_mmap;
    if (safe_to_mmap) d->all_mappings_revoked = NV_FALSE;
}

NV_STATUS NV_API_CALL nv_revoke_gpu_mappings(nv_state_t *nv) {
    nv_dev_t *d = nv_dev_of(nv);
    nv_acquire_mmap_lock(nv);
    d->all_mappings_revoked = NV_TRUE;
    nv_release_mmap_lock(nv);
    return NV_OK;
}

/* Does `os_info` (a struct file RM got from nv_get_file_private) belong to this GPU? */
NvBool NV_API_CALL nv_match_gpu_os_info(nv_state_t *nv, void *os_info) {
    struct file *f = os_info;
    if (!f || imajor(f) != NV_MAJOR_DEVICE_NUMBER) return NV_FALSE;
    nv_file_t *nvf = f->private_data;
    return nvf && nvf->dev == nv_dev_of(nv);
}
