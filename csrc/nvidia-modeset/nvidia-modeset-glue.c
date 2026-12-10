/* rust-os glue for nvidia-modeset (NVKMS, NVIDIA's display driver core): a port of
 * kernel-open/nvidia-modeset/nvidia-modeset-linux.c (MIT, Copyright NVIDIA). Core
 * NVKMS is target/nvidia/nv-modeset-kernel.o; this file is the OS interface it calls
 * (nvidia-modeset-os-interface.h) and /dev/nvidia-modeset.
 *
 * Differences from Linux:
 * - Loaded by late_initcall, after nvidia's module_init (csrc/nvidia/nv.c); never
 *   unloaded, so there is no exit path (and no list of pending timers to drain).
 * - Major 195 belongs to nvidia_fops; it forwards minor 254 here
 *   (nv_register_modeset_fops).
 * - No procfs files, configuration file, backlight devices or Tegra sync points.
 * - The PM lock is kept (we have no suspend, so it's never write-locked); its
 *   freezer handling is gone.
 * - Timer callbacks run in softirq context and hand the work to a kthread queue, as
 *   on Linux; the queues are our nvq (csrc/nvidia/nv-queue.c). */
#include <rustos/fs.h>
#include "nv-glue.h"
#include "nv-modeset-interface.h"
#include "nv-chardev-numbers.h"
#include "nvidia-modeset-os-interface.h"
#include "nvkms.h"
#include "nvkms-ioctl.h"

#define NVKMS_LOG_PREFIX "nvidia-modeset: "

/* ---------------- module parameters (Linux's defaults) ---------------- */

NvBool nvkms_test_fail_alloc_core_channel(enum NvKmsFailAllocCoreChannelMethod method) { return NV_FALSE; }
enum NvKmsFrlRateForce nvkms_force_frl_rate(void) { return NVKMS_FRL_RATE_FORCE_NONE; }
NvBool nvkms_conceal_vrr_caps(void) { return NV_FALSE; }
NvBool nvkms_enhanced_pcon_support(void) { return NV_FALSE; }
NvBool nvkms_output_rounding_fix(void) { return NV_TRUE; }
NvBool nvkms_disable_hdmi_frl(void) { return NV_FALSE; }
NvBool nvkms_disable_vrr_memclk_switch(void) { return NV_FALSE; }
NvBool nvkms_hdmi_deepcolor(void) { return NV_TRUE; }
NvBool nvkms_opportunistic_display_sync(void) { return NV_TRUE; }
enum NvKmsDebugForceColorSpace nvkms_debug_force_color_space(void) { return NVKMS_DEBUG_FORCE_COLOR_SPACE_NONE; }
NvBool nvkms_enable_overlay_layers(void) { return NV_TRUE; }
NvBool nvkms_debug_logging(void) { return NV_FALSE; }

/* Tegra host1x sync points: not on a PCIe GPU. */
NvBool nvkms_kernel_supports_syncpts(void) { return NV_FALSE; }
NvBool nvkms_syncpt_op(enum NvKmsSyncPtOp op, NvKmsSyncPtOpParams *params) { return NV_FALSE; }

/* ---------------- locks and queues ---------------- */

/* NVKMS's global lock, taken around every call into core NVKMS. */
static struct semaphore nvkms_lock;
/* Readers: everything that calls into NVKMS; a writer would be suspend. */
static struct rw_semaphore nvkms_pm_lock;

/* Almost all deferred work runs on one queue; closes, which can block for long,
 * get their own. */
static struct os_work_queue nvkms_kthread_q;
static struct os_work_queue nvkms_deferred_close_kthread_q;

struct nvkms_per_open {
    void *data; /* core NVKMS's per-open state; NULL once closed */
    enum NvKmsClientType type;
    union {
        struct {
            struct {
                atomic_t available;
                wait_queue_head_t wait_queue;
            } events;
        } user;
        struct {
            struct {
                nvq_item_t q_item;
            } events;
        } kernel;
    } u;
    nvq_item_t deferred_close_q_item;
};

static void nvkms_queue_work(struct os_work_queue *q, nvq_item_t *it) {
    /* Fails only if already queued, which NVKMS never does. */
    WARN_ON(!nvq_schedule(q, it));
}

/* ---------------- nvidia-modeset-os-interface.h ---------------- */

/* Like Linux: kmalloc up to a page, vmalloc above (the size comes back in free). */
void *nvkms_alloc(size_t size, NvBool zero) {
    void *p = size <= PAGE_SIZE ? kmalloc(size, GFP_KERNEL) : vmalloc(size);
    if (zero && p) memset(p, 0, size);
    return p;
}

void nvkms_free(void *ptr, size_t size) {
    if (size <= PAGE_SIZE) kfree(ptr);
    else vfree(ptr);
}

void *nvkms_memset(void *ptr, NvU8 c, size_t size) { return memset(ptr, c, size); }
void *nvkms_memcpy(void *dest, const void *src, size_t n) { return memcpy(dest, src, n); }
void *nvkms_memmove(void *dest, const void *src, size_t n) { return memmove(dest, src, n); }
int nvkms_memcmp(const void *s1, const void *s2, size_t n) { return memcmp(s1, s2, n); }
size_t nvkms_strlen(const char *s) { return strlen(s); }
int nvkms_strcmp(const char *s1, const char *s2) { return strcmp(s1, s2); }
char *nvkms_strncpy(char *dest, const char *src, size_t n) { return strncpy(dest, src, n); }

/* Under a millisecond: busy-wait. Otherwise sleep, clamped to ~4 s as on Linux. */
void nvkms_usleep(NvU64 usec) {
    if (usec < 1000) {
        udelay(usec);
    } else {
        msleep((unsigned int)(((usec + 500) / 1000) & 0xFFF));
    }
}

NvU64 nvkms_get_usec(void) { return ktime_get_ns() / 1000; }

/* `uaddr` is a user address, or a kernel one for in-kernel clients: copy_*_user take both. */
int nvkms_copyin(void *kptr, NvU64 uaddr, size_t n) {
    if (!nvKmsNvU64AddressIsSafe(uaddr)) return -EINVAL;
    return copy_from_user(kptr, nvKmsNvU64ToPointer(uaddr), n) ? -EFAULT : 0;
}

int nvkms_copyout(NvU64 uaddr, const void *kptr, size_t n) {
    if (!nvKmsNvU64AddressIsSafe(uaddr)) return -EINVAL;
    return copy_to_user(nvKmsNvU64ToPointer(uaddr), kptr, n) ? -EFAULT : 0;
}

void nvkms_yield(void) { schedule(); }
void nvkms_dump_stack(void) { dump_stack(); }

int nvkms_snprintf(char *str, size_t size, const char *format, ...) {
    va_list ap;
    va_start(ap, format);
    int ret = vsnprintf(str, size, format, ap);
    va_end(ap);
    return ret;
}

int nvkms_vsnprintf(char *str, size_t size, const char *format, va_list ap) {
    return vsnprintf(str, size, format, ap);
}

void nvkms_log(const int level, const char *gpuPrefix, const char *msg) {
    switch (level) {
    case NVKMS_LOG_LEVEL_WARN:
        printk(KERN_WARNING NVKMS_LOG_PREFIX "WARNING: %s%s\n", gpuPrefix, msg);
        break;
    case NVKMS_LOG_LEVEL_ERROR:
        printk(KERN_ERR NVKMS_LOG_PREFIX "ERROR: %s%s\n", gpuPrefix, msg);
        break;
    default:
        printk(KERN_INFO NVKMS_LOG_PREFIX "%s%s\n", gpuPrefix, msg);
        break;
    }
}

void nvkms_event_queue_changed(nvkms_per_open_handle_t *pOpenKernel, NvBool eventsAvailable) {
    struct nvkms_per_open *popen = pOpenKernel;
    switch (popen->type) {
    case NVKMS_CLIENT_USER_SPACE:
        /* Atomic, so nvkms_poll() needs no lock. */
        atomic_set(&popen->u.user.events.available, eventsAvailable);
        wake_up_interruptible(&popen->u.user.events.wait_queue);
        break;
    case NVKMS_CLIENT_KERNEL_SPACE:
        if (eventsAvailable) nvq_schedule(&nvkms_kthread_q, &popen->u.kernel.events.q_item);
        break;
    }
}

/* ---------------- the resource manager (csrc/nvidia/nv-modeset-interface.c) ---------------- */

static void nvkms_suspend(NvU32 gpuId) {
    nvKmsKapiSuspendResume(NV_TRUE);
    if (gpuId == 0) down_write(&nvkms_pm_lock);
    down(&nvkms_lock);
    nvKmsSuspend(gpuId);
    up(&nvkms_lock);
}

static void nvkms_resume(NvU32 gpuId) {
    down(&nvkms_lock);
    nvKmsResume(gpuId);
    up(&nvkms_lock);
    if (gpuId == 0) up_write(&nvkms_pm_lock);
    nvKmsKapiSuspendResume(NV_FALSE);
}

static void nvkms_remove(NvU32 gpuId) { nvKmsKapiRemove(gpuId); }
static void nvkms_probe(const nv_gpu_info_t *gpu_info) { nvKmsKapiProbe(gpu_info); }

static nvidia_modeset_rm_ops_t __rm_ops;
static const nvidia_modeset_callbacks_t nvkms_rm_callbacks = {
    .suspend = nvkms_suspend,
    .resume = nvkms_resume,
    .remove = nvkms_remove,
    .probe = nvkms_probe,
};

static int nvkms_alloc_rm(void) {
    __rm_ops.version_string = NV_VERSION_STRING;
    if (nvidia_get_rm_ops(&__rm_ops) != NV_OK) {
        printk(KERN_ERR NVKMS_LOG_PREFIX "Version mismatch: nvidia(%s) nvidia-modeset(%s)\n",
               __rm_ops.version_string, NV_VERSION_STRING);
        return -EINVAL;
    }
    int ret = __rm_ops.set_callbacks(&nvkms_rm_callbacks);
    if (ret < 0) printk(KERN_ERR NVKMS_LOG_PREFIX "Failed to register callbacks\n");
    return ret;
}

void nvkms_call_rm(void *ops) {
    nvidia_modeset_stack_ptr stack = NULL;
    if (__rm_ops.alloc_stack(&stack) != 0) return;
    __rm_ops.op(stack, ops);
    __rm_ops.free_stack(stack);
}

NvBool nvkms_open_gpu(NvU32 gpuId, NvBool reset_aware) {
    nvidia_modeset_stack_ptr stack = NULL;
    if (__rm_ops.alloc_stack(&stack) != 0) return NV_FALSE;
    NvBool ret = __rm_ops.open_gpu(gpuId, stack, reset_aware) == 0;
    __rm_ops.free_stack(stack);
    return ret;
}

void nvkms_close_gpu(NvU32 gpuId, NvBool reset_aware) {
    nvidia_modeset_stack_ptr stack = NULL;
    if (__rm_ops.alloc_stack(&stack) != 0) return;
    __rm_ops.close_gpu(gpuId, stack, reset_aware);
    __rm_ops.free_stack(stack);
}

NvU32 nvkms_enumerate_gpus(nv_gpu_info_t *gpu_info) { return __rm_ops.enumerate_gpus(gpu_info); }
NvBool nvkms_allow_write_combining(void) { return __rm_ops.system_info.allow_write_combining; }

/* ---------------- ref_ptr: a weak pointer timers hold ---------------- */

struct nvkms_ref_ptr {
    atomic_t refcnt;
    void *ptr; /* guarded by nvkms_lock */
};

struct nvkms_ref_ptr *nvkms_alloc_ref_ptr(void *ptr) {
    struct nvkms_ref_ptr *ref_ptr = nvkms_alloc(sizeof(*ref_ptr), NV_FALSE);
    if (ref_ptr) {
        /* The owner's reference. */
        atomic_set(&ref_ptr->refcnt, 1);
        ref_ptr->ptr = ptr;
    }
    return ref_ptr;
}

void nvkms_free_ref_ptr(struct nvkms_ref_ptr *ref_ptr) {
    if (ref_ptr) {
        ref_ptr->ptr = NULL;
        nvkms_dec_ref(ref_ptr);
    }
}

void nvkms_inc_ref(struct nvkms_ref_ptr *ref_ptr) { atomic_inc(&ref_ptr->refcnt); }

void *nvkms_dec_ref(struct nvkms_ref_ptr *ref_ptr) {
    void *ptr = ref_ptr->ptr;
    if (atomic_dec_and_test(&ref_ptr->refcnt)) nvkms_free(ref_ptr, sizeof(*ref_ptr));
    return ptr;
}

/* ---------------- timers ----------------
 * A kernel timer fires in softirq context and queues nvkms_kthread_q_callback, which
 * runs the NVKMS callback in process context under nvkms_lock. A cancelled timer
 * still fires; the callback then just frees it. */

struct nvkms_timer_t {
    nvq_item_t q_item;
    struct timer_list kernel_timer;
    NvBool cancel;
    NvBool complete;
    NvBool isRefPtr;
    NvBool kernel_timer_created;
    nvkms_timer_proc_t *proc;
    void *dataPtr;
    NvU32 dataU32;
};

static void nvkms_kthread_q_callback(void *arg) {
    struct nvkms_timer_t *timer = arg;
    void *dataPtr;

    /* The timer callback has finished (it queued us); release the kernel timer. */
    if (timer->kernel_timer_created) {
        timer_destroy(&timer->kernel_timer);
        timer->kernel_timer_created = NV_FALSE;
    }

    down_read(&nvkms_pm_lock);
    down(&nvkms_lock);

    if (timer->isRefPtr) {
        /* The object it refers to is gone: treat the timer as cancelled. */
        dataPtr = nvkms_dec_ref(timer->dataPtr);
        if (!dataPtr) timer->cancel = NV_TRUE;
    } else {
        dataPtr = timer->dataPtr;
    }

    if (!timer->cancel) {
        timer->proc(dataPtr, timer->dataU32);
        timer->complete = NV_TRUE;
    }

    if (timer->isRefPtr) {
        kfree(timer); /* kmalloc'ed in nvkms_alloc_timer_with_ref_ptr */
    } else if (timer->cancel) {
        nvkms_free(timer, sizeof(*timer));
    }
    /* Otherwise its owner frees it with nvkms_free_timer. */

    up(&nvkms_lock);
    up_read(&nvkms_pm_lock);
}

static void nvkms_timer_callback(struct timer_list *t) {
    struct nvkms_timer_t *timer = container_of(t, struct nvkms_timer_t, kernel_timer);
    nvkms_queue_work(&nvkms_kthread_q, &timer->q_item);
}

static void nvkms_init_timer(struct nvkms_timer_t *timer, nvkms_timer_proc_t *proc, void *dataPtr,
                             NvU32 dataU32, NvBool isRefPtr, NvU64 usec) {
    memset(timer, 0, sizeof(*timer));
    timer->isRefPtr = isRefPtr;
    timer->proc = proc;
    timer->dataPtr = dataPtr;
    timer->dataU32 = dataU32;
    nvq_item_init(&timer->q_item, nvkms_kthread_q_callback, timer);

    if (usec == 0) {
        nvkms_queue_work(&nvkms_kthread_q, &timer->q_item);
    } else {
        timer_setup(&timer->kernel_timer, nvkms_timer_callback, 0);
        timer->kernel_timer_created = NV_TRUE;
        mod_timer_ns(&timer->kernel_timer, ktime_get_ns() + usec * 1000);
    }
}

nvkms_timer_handle_t *nvkms_alloc_timer(nvkms_timer_proc_t *proc, void *dataPtr, NvU32 dataU32, NvU64 usec) {
    struct nvkms_timer_t *timer = nvkms_alloc(sizeof(*timer), NV_FALSE);
    if (timer) nvkms_init_timer(timer, proc, dataPtr, dataU32, NV_FALSE, usec);
    return timer;
}

/* Called from RM event callbacks (Linux: a tasklet), so no sleeping. */
NvBool nvkms_alloc_timer_with_ref_ptr(nvkms_timer_proc_t *proc, struct nvkms_ref_ptr *ref_ptr,
                                      NvU32 dataU32, NvU64 usec) {
    struct nvkms_timer_t *timer = kmalloc(sizeof(*timer), GFP_ATOMIC);
    if (timer) {
        /* Keep the ref_ptr alive until the timer fires. */
        nvkms_inc_ref(ref_ptr);
        nvkms_init_timer(timer, proc, ref_ptr, dataU32, NV_TRUE, usec);
    }
    return timer != NULL;
}

/* Called with nvkms_lock held, so it can't race the callback's cancel check. */
void nvkms_free_timer(nvkms_timer_handle_t *handle) {
    struct nvkms_timer_t *timer = handle;
    if (!timer) return;
    if (timer->complete) {
        nvkms_free(timer, sizeof(*timer));
        return;
    }
    timer->cancel = NV_TRUE;
}

/* ---------------- semaphores ---------------- */

struct nvkms_sema_t {
    struct semaphore os_sema;
};

nvkms_sema_handle_t *nvkms_sema_alloc(void) {
    nvkms_sema_handle_t *sema = nvkms_alloc(sizeof(*sema), NV_TRUE);
    if (sema) sema_init(&sema->os_sema, 1);
    return sema;
}

void nvkms_sema_free(nvkms_sema_handle_t *sema) { nvkms_free(sema, sizeof(*sema)); }
void nvkms_sema_down(nvkms_sema_handle_t *sema) { down(&sema->os_sema); }
void nvkms_sema_up(nvkms_sema_handle_t *sema) { up(&sema->os_sema); }

/* ---------------- backlight: none (desktop GPU, no ACPI video) ---------------- */

struct nvkms_backlight_device *nvkms_register_backlight(NvU32 gpu_id, NvU32 display_id, void *drv_priv,
                                                        NvU32 current_brightness) {
    return NULL;
}

void nvkms_unregister_backlight(struct nvkms_backlight_device *nvkms_bd) { }

/* ---------------- opening NVKMS (user space and in-kernel clients) ---------------- */

static void nvkms_kapi_event_kthread_q_callback(void *arg) {
    nvKmsKapiHandleEventQueueChange(arg);
}

static struct nvkms_per_open *nvkms_open_common(enum NvKmsClientType type, struct NvKmsKapiDevice *device,
                                                NvBool interruptible, int *status) {
    struct nvkms_per_open *popen = nvkms_alloc(sizeof(*popen), NV_TRUE);
    if (!popen) {
        *status = -ENOMEM;
        return NULL;
    }
    popen->type = type;

    /* Set up before nvKmsOpen: NVKMS may queue events as soon as it knows the open. */
    switch (type) {
    case NVKMS_CLIENT_USER_SPACE:
        init_waitqueue_head(&popen->u.user.events.wait_queue);
        break;
    case NVKMS_CLIENT_KERNEL_SPACE:
        nvq_item_init(&popen->u.kernel.events.q_item, nvkms_kapi_event_kthread_q_callback, device);
        break;
    }

    if (interruptible) {
        *status = down_interruptible(&nvkms_lock);
        if (*status != 0) goto failed;
    } else {
        down(&nvkms_lock);
    }
    popen->data = nvKmsOpen(rk_current_pid(), type, popen);
    up(&nvkms_lock);

    if (!popen->data) {
        *status = -EPERM;
        goto failed;
    }
    *status = 0;
    return popen;

failed:
    nvkms_free(popen, sizeof(*popen));
    return NULL;
}

static void nvkms_close_pm_locked(struct nvkms_per_open *popen) {
    /* Not interruptible: close has to free its resources. */
    down(&nvkms_lock);
    nvKmsClose(popen->data);
    popen->data = NULL;
    up(&nvkms_lock);

    /* No more event work can be queued for it now; wait out what was. */
    if (popen->type == NVKMS_CLIENT_KERNEL_SPACE) nvq_flush(&nvkms_kthread_q);

    nvkms_free(popen, sizeof(*popen));
}

static void nvkms_close_pm_unlocked(void *data) {
    down_read(&nvkms_pm_lock);
    nvkms_close_pm_locked(data);
    up_read(&nvkms_pm_lock);
}

/* If a suspend holds the PM lock, close later rather than block release(). */
static void nvkms_close_popen(struct nvkms_per_open *popen) {
    if (down_read_trylock(&nvkms_pm_lock)) {
        nvkms_close_pm_locked(popen);
        up_read(&nvkms_pm_lock);
    } else {
        nvq_item_init(&popen->deferred_close_q_item, nvkms_close_pm_unlocked, popen);
        nvkms_queue_work(&nvkms_deferred_close_kthread_q, &popen->deferred_close_q_item);
    }
}

static int nvkms_ioctl_common(struct nvkms_per_open *popen, NvU32 cmd, NvU64 address, const size_t size,
                              NvBool interruptible) {
    if (interruptible) {
        int status = down_interruptible(&nvkms_lock);
        if (status != 0) return status;
    } else {
        down(&nvkms_lock);
    }
    NvBool ret = popen->data ? nvKmsIoctl(popen->data, cmd, address, size) : NV_FALSE;
    up(&nvkms_lock);
    return ret ? 0 : -EPERM;
}

/* In-kernel clients (nvidia-drm's KAPI layer; nothing uses it here yet). */

struct nvkms_per_open *nvkms_open_from_kapi(struct NvKmsKapiDevice *device) {
    int status = 0;
    down_read(&nvkms_pm_lock);
    struct nvkms_per_open *ret = nvkms_open_common(NVKMS_CLIENT_KERNEL_SPACE, device, NV_FALSE, &status);
    up_read(&nvkms_pm_lock);
    return ret;
}

void nvkms_close_from_kapi(struct nvkms_per_open *popen) { nvkms_close_pm_unlocked(popen); }

NvBool nvkms_ioctl_from_kapi_try_pmlock(struct nvkms_per_open *popen, NvU32 cmd, void *params_address,
                                        const size_t param_size) {
    if (!down_read_trylock(&nvkms_pm_lock)) return NV_FALSE;
    NvBool ret = nvkms_ioctl_common(popen, cmd, (NvU64)(NvUPtr)params_address, param_size, NV_FALSE) == 0;
    up_read(&nvkms_pm_lock);
    return ret;
}

NvBool nvkms_ioctl_from_kapi(struct nvkms_per_open *popen, NvU32 cmd, void *params_address,
                             const size_t param_size) {
    down_read(&nvkms_pm_lock);
    NvBool ret = nvkms_ioctl_common(popen, cmd, (NvU64)(NvUPtr)params_address, param_size, NV_FALSE) == 0;
    up_read(&nvkms_pm_lock);
    return ret;
}

/* ---------------- /dev/nvidia-modeset ---------------- */

static int nvkms_open(struct file *filp) {
    int status;
    down_read(&nvkms_pm_lock);
    filp->private_data = nvkms_open_common(NVKMS_CLIENT_USER_SPACE, NULL, NV_TRUE, &status);
    up_read(&nvkms_pm_lock);
    return status;
}

static int nvkms_close(struct file *filp) {
    struct nvkms_per_open *popen = filp->private_data;
    if (!popen) return -EINVAL;
    filp->private_data = NULL;
    nvkms_close_popen(popen);
    return 0;
}

static int nvkms_mmap(struct file *filp, struct vm_area_struct *vma) { return -EPERM; }

/* The only ioctl: NVKMS_IOCTL_CMD, whose argument names the real command, its
 * parameters' user address and their size. */
static long nvkms_unlocked_ioctl(struct file *filp, unsigned int cmd, unsigned long arg) {
    struct nvkms_per_open *popen = filp->private_data;
    struct NvKmsIoctlParams params;

    if (!popen || !popen->data) return -EINVAL;
    if (_IOC_NR(cmd) != NVKMS_IOCTL_CMD || _IOC_SIZE(cmd) != sizeof(params)) return -ENOTTY;
    if (copy_from_user(&params, (void __user *)arg, sizeof(params))) return -EFAULT;

    down_read(&nvkms_pm_lock);
    int status = nvkms_ioctl_common(popen, params.cmd, params.address, params.size, NV_TRUE);
    up_read(&nvkms_pm_lock);
    return status;
}

static __poll_t nvkms_poll(struct file *filp, poll_table *wait) {
    struct nvkms_per_open *popen = filp->private_data;
    if (!popen || !popen->data) return 0;
    BUG_ON(popen->type != NVKMS_CLIENT_USER_SPACE);
    if (!(filp->f_flags & O_NONBLOCK)) poll_wait(filp, &popen->u.user.events.wait_queue, wait);
    return atomic_read(&popen->u.user.events.available) ? POLLPRI | POLLIN : 0;
}

static const struct file_operations nvkms_fops = {
    .open = nvkms_open,
    .release = nvkms_close,
    .unlocked_ioctl = nvkms_unlocked_ioctl,
    .mmap = nvkms_mmap,
    .poll = nvkms_poll,
};

/* Core NVKMS resolving an fd user space passed it (holding nvkms_lock, so the file
 * can't be closed underneath). */
void *nvkms_get_per_open_data(int fd) {
    if (fd < 0) return NULL;
    struct file *filp = fget((unsigned int)fd);
    void *data = NULL;
    if (filp) {
        if (imajor(filp) == NV_MAJOR_DEVICE_NUMBER && iminor(filp) == NV_MINOR_DEVICE_NUMBER_MODESET_DEVICE &&
            filp->private_data) {
            struct nvkms_per_open *popen = filp->private_data;
            data = popen->data;
        }
        fput(filp);
    }
    return data;
}

NvBool nvkms_fd_is_nvidia_chardev(int fd) {
    if (fd < 0) return NV_FALSE;
    struct file *filp = fget((unsigned int)fd);
    if (!filp) return NV_FALSE;
    NvBool ret = imajor(filp) == NV_MAJOR_DEVICE_NUMBER;
    fput(filp);
    return ret;
}

/* ---------------- loading ---------------- */

int rk_nvkms_state; /* 0 not loaded, 1 loaded, <0 the error (tests read it) */

static int nvkms_init(void) {
    int ret;

    if (rk_nv_rm_state != 1) {
        /* nvidia didn't load (or there is none to load): nothing to drive. */
        rk_nvkms_state = -ENODEV;
        return 0;
    }

    ret = nvkms_alloc_rm();
    if (ret != 0) goto fail;

    sema_init(&nvkms_lock, 1);
    init_rwsem(&nvkms_pm_lock);

    ret = nvq_init(&nvkms_kthread_q, "nvidia-modeset/kthread_q");
    if (ret != 0) goto fail_rm;
    ret = nvq_init(&nvkms_deferred_close_kthread_q, "nvidia-modeset/deferred_close_kthread_q");
    if (ret != 0) goto fail_kthread;

    down(&nvkms_lock);
    NvBool loaded = nvKmsModuleLoad();
    up(&nvkms_lock);
    if (!loaded) {
        ret = -ENOMEM;
        goto fail_deferred;
    }

    /* Last: from here user space can open it. */
    ret = nv_register_modeset_fops(&nvkms_fops);
    if (ret == 0)
        ret = rk_devfs_create("nvidia-modeset", NV_MAJOR_DEVICE_NUMBER, NV_MINOR_DEVICE_NUMBER_MODESET_DEVICE, 0666);
    if (ret != 0) {
        nv_register_modeset_fops(NULL);
        down(&nvkms_lock);
        nvKmsModuleUnload();
        up(&nvkms_lock);
        goto fail_deferred;
    }

    printk(KERN_INFO NVKMS_LOG_PREFIX "loaded " NV_VERSION_STRING ", /dev/nvidia-modeset ready\n");
    rk_nvkms_state = 1;
    return 0;

fail_deferred:
    nvq_stop(&nvkms_deferred_close_kthread_q);
fail_kthread:
    nvq_stop(&nvkms_kthread_q);
fail_rm:
    __rm_ops.set_callbacks(NULL);
fail:
    printk(KERN_ERR NVKMS_LOG_PREFIX "failed to load (%d)\n", ret);
    rk_nvkms_state = ret;
    return ret;
}
/* After nvidia's module_init (a device_initcall). */
late_initcall(nvkms_init);
