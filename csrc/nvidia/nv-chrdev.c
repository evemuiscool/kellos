/* rust-os glue for NVIDIA's resource manager: the character devices, major 195.
 *
 * /dev/nvidiactl (minor 255) is the control device: user space opens it first,
 * checks the driver version, and allocates its RM client on it. It needs no GPU.
 * /dev/nvidia0.. (minors 0..254) are the GPUs nv-pci.c probed. The first open of one
 * (or attaching it to a control file) brings the GPU up through nv-gpu.c, the last
 * close shuts it down.
 *
 * The ioctl path follows Linux's nvidia_ioctl (kernel-open/nvidia/nv.c): copy the
 * argument in (directly, or through NV_ESC_IOCTL_XFER_CMD for ones larger than an
 * ioctl number can describe), answer the few escapes that are about the OS side
 * (version check, GPU list, attaching GPUs), hand everything else to rm_ioctl(), and
 * copy the argument back out. Errors are reported the same way too: -EINVAL for an
 * escape RM rejected, with RM's status inside the argument where it has one.
 *
 * Linux's open path also defers opens of a GPU to a kthread and takes a system-wide
 * power-management lock around each ioctl; neither applies until GPUs are probed and
 * suspend exists. */
#include "nv-glue.h"
#include <rustos/fs.h>
#include "nv-ioctl.h"
#include "nv-chardev-numbers.h"

#define ENOIOCTLCMD 515 /* internal: "not an OS-side escape" */

static nv_dev_t nv_ctl_device;

static bool nv_is_control_device(const struct file *f) { return iminor(f) == NV_MINOR_DEVICE_NUMBER_CONTROL_DEVICE; }

nv_state_t *NV_API_CALL nv_get_ctl_state(void) { return &nv_ctl_device.nv_state; }

NvU32 NV_API_CALL nv_get_dev_minor(nv_state_t *nv) { return nv_dev_of(nv)->minor_num; }

/* Linux's nv_lock_init_locks + nv_module_state_init, for the control device. */
int nv_module_state_init(nvidia_stack_t *sp) {
    nv_state_t *nv = &nv_ctl_device.nv_state;
    nv->os_state = &nv_ctl_device;
    nv_ctl_device.minor_num = NV_MINOR_DEVICE_NUMBER_CONTROL_DEVICE;
    sema_init(&nv_ctl_device.ldata_lock, 1);
    atomic64_set(&nv_ctl_device.usage_count, 0);
    if (!rm_init_event_locks(sp, nv)) return -ENOMEM;
    return 0;
}

/* ---------------- per-open state ---------------- */

static nv_file_t *nv_alloc_file(struct file *f) {
    nv_file_t *nvf = kzalloc(sizeof *nvf, GFP_KERNEL);
    if (!nvf) return NULL;
    nvf->file = f;
    spin_lock_init(&nvf->fp_lock);
    init_waitqueue_head(&nvf->waitqueue);
    init_rwsem(&nvf->va_lock);
    return nvf;
}

static void nv_free_file(nv_file_t *nvf) {
    nv_event_node_t *e;
    while ((e = nvf->event_head)) {
        nvf->event_head = e->next;
        kfree(e);
    }
    kfree(nvf->attached_gpus);
    nv_file_free_mmap(nvf);
    rwsem_destroy(&nvf->va_lock);
    destroy_waitqueue_head(&nvf->waitqueue);
    kfree(nvf);
}

/* GPUs attached to a control file (NV_ESC_ATTACH_GPUS_TO_FD) are held open until it
 * closes, as on Linux. Zero IDs are padding. */
static void nv_detach_gpus(nv_file_t *nvf) {
    for (size_t i = 0; i < nvf->num_attached_gpus; i++) {
        NvU32 id = nvf->attached_gpus[i];
        nv_dev_t *gpu = id ? nv_find_gpu_id(id) : NULL;
        if (!gpu) continue;
        down(&gpu->ldata_lock);
        nv_close_gpu(gpu);
        up(&gpu->ldata_lock);
    }
}

static int nvidia_open(struct file *f) {
    const struct file_operations *other = nv_minor_fops(f);
    if (other) return other->open ? other->open(f) : 0;
    nv_dev_t *dev;
    if (nv_is_control_device(f)) {
        dev = &nv_ctl_device;
    } else if (!(dev = nv_find_minor(iminor(f)))) {
        return -ENODEV;
    }

    nv_file_t *nvf = nv_alloc_file(f);
    if (!nvf) return -ENOMEM;
    nv_state_t *nv = &dev->nv_state;
    int rc = 0;

    down(&dev->ldata_lock);
    nvf->dev = dev;
    if (dev == &nv_ctl_device) {
        if (atomic64_read(&dev->usage_count) == 0) nv->flags |= NV_FLAG_INITIALIZED | NV_FLAG_CONTROL;
        atomic64_inc(&dev->usage_count);
    } else {
        /* The first open of a GPU brings it up (nv-gpu.c): rm_init_adapter. */
        rc = nv_open_gpu(dev);
    }
    up(&dev->ldata_lock);

    if (rc != 0) {
        nv_free_file(nvf);
        return rc;
    }
    f->private_data = nvf;
    return 0;
}

static int nvidia_release(struct file *f) {
    const struct file_operations *other = nv_minor_fops(f);
    if (other) return other->release ? other->release(f) : 0;
    nv_file_t *nvf = f->private_data;
    nv_dev_t *dev = nvf->dev;
    nv_state_t *nv = &dev->nv_state;
    nvidia_stack_t *sp = NULL;

    /* Frees the RM clients and events this file allocated. */
    rm_cleanup_file_private(sp, nv, &nvf->nvfp);

    nv_detach_gpus(nvf);

    down(&dev->ldata_lock);
    if (dev == &nv_ctl_device) {
        if (atomic64_dec_and_test(&dev->usage_count)) nv->flags &= ~NV_FLAG_INITIALIZED;
    } else {
        /* The last close shuts the GPU down. */
        nv_close_gpu(dev);
    }
    up(&dev->ldata_lock);

    /* The file's mapping context (and its reference to system memory) goes with it
     * (nv_free_file). Mappings made from it held the file open, so none are left. */
    f->private_data = NULL;
    nv_free_file(nvf);
    return 0;
}

static __poll_t nvidia_poll(struct file *f, poll_table *pt) {
    const struct file_operations *other = nv_minor_fops(f);
    if (other) return other->poll ? other->poll(f, pt) : 0;
    nv_file_t *nvf = f->private_data;
    __poll_t mask = 0;
    unsigned long flags;

    if (!(f->f_flags & O_NONBLOCK)) poll_wait(f, &nvf->waitqueue, pt);

    spin_lock_irqsave(&nvf->fp_lock, flags);
    if (nvf->event_head || nvf->dataless_event_pending) {
        mask = POLLPRI | POLLIN;
        /* Only when actually polling, not when the kernel just registers the queue. */
        if (pt == NULL) nvf->dataless_event_pending = NV_FALSE;
    }
    spin_unlock_irqrestore(&nvf->fp_lock, flags);
    return mask;
}

/* ---------------- events (RM -> file) ---------------- */

void NV_API_CALL nv_post_event(nv_event_t *event, NvHandle handle, NvU32 index, NvU32 info32, NvU16 info16, NvBool data_valid) {
    nv_file_t *nvf = nv_file_of(event->nvfp);
    unsigned long flags;

    spin_lock_irqsave(&nvf->fp_lock, flags);
    if (data_valid) {
        nv_event_node_t *e = kmalloc(sizeof *e, GFP_ATOMIC);
        if (!e) {
            spin_unlock_irqrestore(&nvf->fp_lock, flags);
            return;
        }
        e->event = *event;
        e->event.hObject = handle;
        e->event.index = index;
        e->event.info32 = info32;
        e->event.info16 = info16;
        e->next = NULL;
        if (nvf->event_tail) nvf->event_tail->next = e;
        else nvf->event_head = e;
        nvf->event_tail = e;
    } else {
        /* Read by poll() and nv_get_event() as "an event without data is pending". */
        nvf->dataless_event_pending = NV_TRUE;
    }
    spin_unlock_irqrestore(&nvf->fp_lock, flags);

    wake_up_interruptible(&nvf->waitqueue);
}

NvS32 NV_API_CALL nv_get_event(nv_file_private_t *nvfp, nv_event_t *event, NvU32 *pending) {
    nv_file_t *nvf = nv_file_of(nvfp);
    unsigned long flags;

    spin_lock_irqsave(&nvf->fp_lock, flags);
    nv_event_node_t *e = nvf->event_head;
    if (!e) {
        spin_unlock_irqrestore(&nvf->fp_lock, flags);
        return NV_ERR_GENERIC;
    }
    *event = e->event;
    nvf->event_head = e->next;
    if (!nvf->event_head) nvf->event_tail = NULL;
    *pending = nvf->event_head != NULL;
    spin_unlock_irqrestore(&nvf->fp_lock, flags);

    kfree(e);
    return NV_OK;
}

/* RM resolves fds user space passes in ioctls (NV_ESC_REGISTER_FD, events, object
 * export) to their per-file state. Only our own device files qualify. */
nv_file_private_t *NV_API_CALL nv_get_file_private(NvS32 fd, NvBool ctl, void **os_private) {
    if (fd < 0) return NULL;
    struct file *f = fget((unsigned int)fd);
    if (!f) return NULL;
    bool ok = imajor(f) == NV_MAJOR_DEVICE_NUMBER && !nv_minor_fops(f) && f->private_data != NULL &&
              (ctl ? nv_is_control_device(f) : !nv_is_control_device(f));
    if (!ok) {
        fput(f);
        return NULL;
    }
    *os_private = f;
    return &((nv_file_t *)f->private_data)->nvfp;
}

/* RM may call this holding its API lock. If another thread closed the fd meanwhile,
 * this drops the last reference and nvidia_release's RM cleanup would wait for that
 * lock; Linux defers the final release instead. We have no threads sharing fds yet. */
void NV_API_CALL nv_put_file_private(void *os_private) { fput(os_private); }

/* ---------------- ioctl ---------------- */

/* NV_ESC_CARD_INFO: one entry per GPU, invalid entries after them. */
static int nvidia_read_card_info(nv_ioctl_card_info_t *ci, size_t num_entries) {
    size_t i = 0;
    int rc = 0;
    memset(ci, 0, num_entries * sizeof ci[0]);
    mutex_lock(&nv_devices_lock);
    if (num_entries < num_nv_devices) {
        rc = -EINVAL;
        goto out;
    }
    for (nv_dev_t *d = nv_devices; d && i < num_entries; d = d->next) {
        nv_state_t *nv = &d->nv_state;
        if (nv->flags & NV_FLAG_EXCLUDE) continue;
        ci[i].valid = NV_TRUE;
        ci[i].pci_info.domain = nv->pci_info.domain;
        ci[i].pci_info.bus = nv->pci_info.bus;
        ci[i].pci_info.slot = nv->pci_info.slot;
        ci[i].pci_info.vendor_id = nv->pci_info.vendor_id;
        ci[i].pci_info.device_id = nv->pci_info.device_id;
        ci[i].gpu_id = nv->gpu_id;
        ci[i].interrupt_line = nv->interrupt_line;
        ci[i].reg_address = nv->regs->cpu_address;
        ci[i].reg_size = nv->regs->size;
        ci[i].minor_number = d->minor_num;
        ci[i].fb_address = nv->fb->cpu_address;
        ci[i].fb_size = nv->fb->size;
        i++;
    }
out:
    mutex_unlock(&nv_devices_lock);
    return rc;
}

/* The OS-side escapes and their argument sizes (Linux's nv_validate_ioctls); RM
 * checks its own first. */
static NV_STATUS nv_validate_ioctls(unsigned int cmd) {
    size_t arg_size = _IOC_SIZE(cmd);
    unsigned int arg_cmd = _IOC_NR(cmd);
    static const struct { unsigned int nr; size_t size; bool array; } table[] = {
        { NV_ESC_CHECK_VERSION_STR & 0xff, sizeof(nv_ioctl_rm_api_version_t), false },
        { NV_ESC_IOCTL_XFER_CMD & 0xff, sizeof(nv_ioctl_xfer_t), false },
        { NV_ESC_ATTACH_GPUS_TO_FD & 0xff, sizeof(NvU32), true },
        { NV_ESC_CARD_INFO & 0xff, sizeof(nv_ioctl_card_info_t), true },
        { NV_ESC_QUERY_DEVICE_INTR & 0xff, sizeof(nv_ioctl_query_device_intr_t), false },
        { NV_ESC_SYS_PARAMS & 0xff, sizeof(nv_ioctl_sys_params_t), false },
        { NV_ESC_EXPORT_TO_DMABUF_FD & 0xff, sizeof(nv_ioctl_export_to_dma_buf_fd_t), false },
        { NV_ESC_WAIT_OPEN_COMPLETE & 0xff, sizeof(nv_ioctl_wait_open_complete_t), false },
        { NV_ESC_NUMA_INFO & 0xff, sizeof(nv_ioctl_numa_info_t), false },
        { NV_ESC_SET_NUMA_STATUS & 0xff, sizeof(nv_ioctl_set_numa_status_t), false },
    };

    NV_STATUS status = rm_validate_ioctls(cmd, arg_size);
    if (status != NV_ERR_INVALID_COMMAND) return status;

    for (size_t i = 0; i < ARRAY_SIZE(table); i++) {
        if (table[i].nr != arg_cmd) continue;
        bool ok = table[i].array ? arg_size != 0 && arg_size % table[i].size == 0 : arg_size == table[i].size;
        if (ok) return NV_OK;
        nv_printf(NV_DBG_ERRORS, "NVRM: invalid %u structure size, expected %zu, got %zu!\n", arg_cmd, table[i].size, arg_size);
        return NV_ERR_INVALID_ARGUMENT;
    }
    nv_printf(NV_DBG_ERRORS, "NVRM: unknown NVRM ioctl command: 0x%x\n", arg_cmd);
    return NV_ERR_INVALID_ARGUMENT;
}

/* The escapes the glue answers itself, with the argument already copied in.
 * Returns 0 or -errno; -ENOIOCTLCMD means "RM's". */
static int nv_os_escape(nv_file_t *nvf, nv_state_t *nv, unsigned int arg_cmd, void *arg, size_t arg_size, nvidia_stack_t *sp) {
    nv_dev_t *dev = nvf->dev;
    bool ctl = nv->flags & NV_FLAG_CONTROL;

    switch (arg_cmd) {
    case NV_ESC_CARD_INFO:
        if (!ctl) return -EINVAL;
        return nvidia_read_card_info(arg, arg_size / sizeof(nv_ioctl_card_info_t));

    case NV_ESC_CHECK_VERSION_STR:
        if (!ctl) return -EINVAL;
        return rm_perform_version_check(sp, arg, arg_size) == NV_OK ? 0 : -EINVAL;

    case NV_ESC_ATTACH_GPUS_TO_FD: {
        /* Linux's nvidia_dev_get for each GPU ID: opens it (bringing it up if this is
         * the first user) and keeps it open until this file closes. */
        size_t n = arg_size / sizeof(NvU32);
        const NvU32 *ids = arg;
        if (!ctl || n == 0) return -EINVAL;
        down(&dev->ldata_lock);
        bool busy = nvf->num_attached_gpus != 0;
        up(&dev->ldata_lock);
        if (busy) return -EINVAL;
        for (size_t i = 0; i < n; i++)
            if (ids[i] != 0 && !nv_find_gpu_id(ids[i])) return -EINVAL;
        NvU32 *copy = kmemdup(arg, arg_size, GFP_KERNEL);
        if (!copy) return -ENOMEM;
        for (size_t i = 0; i < n; i++) {
            if (ids[i] == 0) continue;
            nv_dev_t *gpu = nv_find_gpu_id(ids[i]);
            down(&gpu->ldata_lock);
            int rc = nv_open_gpu(gpu);
            up(&gpu->ldata_lock);
            if (rc != 0) {
                /* Undo the ones opened so far. */
                nv_file_t partial = { .attached_gpus = copy, .num_attached_gpus = i };
                nv_detach_gpus(&partial);
                kfree(copy);
                return rc;
            }
        }
        down(&dev->ldata_lock);
        nvf->attached_gpus = copy;
        nvf->num_attached_gpus = n;
        up(&dev->ldata_lock);
        return 0;
    }

    case NV_ESC_SYS_PARAMS: {
        nv_ioctl_sys_params_t *p = arg;
        if (!ctl) return -EINVAL;
        /* The NUMA memory block size: set once. */
        if (dev->numa_memblock_size == 0) {
            dev->numa_memblock_size = p->memblock_size;
            return 0;
        }
        return dev->numa_memblock_size == p->memblock_size ? 0 : -EBUSY;
    }

    /* GPU-only escapes, not ported yet. */
    case NV_ESC_QUERY_DEVICE_INTR:
    case NV_ESC_NUMA_INFO:
    case NV_ESC_SET_NUMA_STATUS:
    case NV_ESC_EXPORT_TO_DMABUF_FD:
        return -EINVAL;

    default:
        return -ENOIOCTLCMD;
    }
}

static long nvidia_ioctl(struct file *f, unsigned int cmd, unsigned long i_arg) {
    const struct file_operations *other = nv_minor_fops(f);
    if (other) return other->unlocked_ioctl ? other->unlocked_ioctl(f, cmd, i_arg) : -ENOTTY;
    nv_file_t *nvf = f->private_data;
    nv_state_t *nv = &nvf->dev->nv_state;
    nvidia_stack_t *sp = NULL;
    void __user *arg_ptr = (void __user *)i_arg;
    size_t arg_size = _IOC_SIZE(cmd);
    unsigned int arg_cmd = _IOC_NR(cmd);
    int status;

    if (_IOC_TYPE(cmd) != NV_IOCTL_MAGIC || nv_validate_ioctls(cmd) != NV_OK) return -EINVAL;

    if (arg_cmd == NV_ESC_IOCTL_XFER_CMD) {
        nv_ioctl_xfer_t xfer;
        if (copy_from_user(&xfer, arg_ptr, sizeof xfer)) return -EFAULT;
        if (xfer.size > NV_ABSOLUTE_MAX_IOCTL_SIZE) {
            nv_printf(NV_DBG_ERRORS, "NVRM: invalid ioctl XFER size!\n");
            return -EINVAL;
        }
        arg_cmd = xfer.cmd;
        arg_size = xfer.size;
        arg_ptr = NvP64_VALUE(xfer.ptr);
    }

    void *arg = kmalloc(arg_size ? arg_size : 1, GFP_KERNEL);
    if (!arg) return -ENOMEM;
    if (copy_from_user(arg, arg_ptr, arg_size)) {
        kfree(arg);
        return -EFAULT;
    }

    if (arg_cmd == NV_ESC_WAIT_OPEN_COMPLETE) {
        /* Control-device opens complete synchronously and always succeed. */
        nv_ioctl_wait_open_complete_t *p = arg;
        p->rc = 0;
        p->adapterStatus = NV_OK;
        status = 0;
    } else {
        status = nv_os_escape(nvf, nv, arg_cmd, arg, arg_size, sp);
        if (status == -ENOIOCTLCMD) {
            NV_STATUS rm = rm_ioctl(sp, nv, &nvf->nvfp, arg_cmd, arg, (NvU32)arg_size);
            status = rm == NV_OK ? 0 : -EINVAL;
        }
    }

    /* Copied back even on failure: RM reports its status inside the argument. */
    if (copy_to_user(arg_ptr, arg, arg_size)) {
        nv_printf(NV_DBG_ERRORS, "NVRM: failed to copy out ioctl data\n");
        status = -EFAULT;
    }
    kfree(arg);
    return status;
}

static int nvidia_mmap_any(struct file *f, struct vm_area_struct *vma) {
    const struct file_operations *other = nv_minor_fops(f);
    if (other) return other->mmap ? other->mmap(f, vma) : -ENODEV;
    return nvidia_mmap(f, vma);
}

static const struct file_operations nvidia_fops = {
    .open = nvidia_open,
    .release = nvidia_release,
    .unlocked_ioctl = nvidia_ioctl,
    .mmap = nvidia_mmap_any,
    .poll = nvidia_poll,
};

/* Major 195 and /dev/nvidiactl. Last step of loading, as on Linux. */
int nv_register_chrdev(void) {
    int rc = register_chrdev(NV_MAJOR_DEVICE_NUMBER, "nvidia", &nvidia_fops);
    if (rc < 0) return rc;
    rc = rk_devfs_create("nvidiactl", NV_MAJOR_DEVICE_NUMBER, NV_MINOR_DEVICE_NUMBER_CONTROL_DEVICE, 0666);
    if (rc < 0) {
        unregister_chrdev(NV_MAJOR_DEVICE_NUMBER, "nvidia");
        return rc;
    }
    /* One node per probed GPU (Linux leaves these to nvidia-modprobe/udev). */
    mutex_lock(&nv_devices_lock);
    for (nv_dev_t *d = nv_devices; d; d = d->next) {
        char name[16];
        snprintf(name, sizeof name, "nvidia%u", d->minor_num);
        if (rk_devfs_create(name, NV_MAJOR_DEVICE_NUMBER, d->minor_num, 0666) < 0)
            printk(KERN_WARNING "NVRM: could not create /dev/%s\n", name);
    }
    mutex_unlock(&nv_devices_lock);
    return 0;
}
