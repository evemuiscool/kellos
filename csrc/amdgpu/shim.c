/* The kellos side of the amdgpu port: the kl_* functions (kl.h) the Linux side of the
 * glue (csrc/amdgpu/linux) is built on, over kellos's own C API. See csrc/amdgpu/README.md. */
#include <kellos/fs.h>
#include <kellos/kernel.h>
#include <kellos/pci.h>
#include "kl.h"

/* src/kc/linux.rs */
u64 rk_phys_offset(void);
unsigned long rk_max_pfn(void);
u64 rk_linux_vmemmap_base(void);
int rk_linux_vmemmap_populate(u64 va, u64 len);
u64 rk_total_ram_pages(void);
u64 rk_free_ram_pages(void);
void rk_local_bh_disable(void);
void rk_local_bh_enable(void);
void **rk_linux_task_slot(void);
void rk_linux_set_task_dtor(void (*dtor)(void *));
int rk_current_tgid(void);
bool rk_current_is_kthread(void);
void rk_fpu_save(void *area);
void rk_fpu_restore(const void *area);
bool rk_linux_test_drivers(void);
/* src/kc/mod.rs */
void rk_printk(int level, const char *msg, size_t len);
void rk_current_comm(char *buf, size_t len);
bool rk_signal_pending(void);
bool rk_fatal_signal_pending(void);
int rk_num_possible_cpus(void);
int smp_processor_id(void);

/* csrc/amdgpu/linux/lk_core.c */
int kellos_linux_start(void);

/* ---------------- memory ---------------- */

kl_u64 kl_alloc_contig(unsigned long pages, kl_u64 limit) { return rk_alloc_contig(pages, limit); }
void kl_free_contig(kl_u64 phys, unsigned long pages) { rk_free_contig(phys, pages); }
kl_u64 kl_phys_offset(void) { return rk_phys_offset(); }
kl_u64 kl_max_pfn(void) { return rk_max_pfn(); }
kl_u64 kl_total_ram_pages(void) { return rk_total_ram_pages(); }
kl_u64 kl_free_ram_pages(void) { return rk_free_ram_pages(); }
int kl_is_ram(kl_u64 phys, kl_u64 len) { return rk_is_ram(phys, len); }
kl_u64 kl_vmemmap_base(void) { return rk_linux_vmemmap_base(); }
int kl_vmemmap_populate(kl_u64 va, kl_u64 len) { return rk_linux_vmemmap_populate(va, len); }
void *kl_vmalloc(unsigned long size) { return vmalloc(size); }
void kl_vfree(const void *p) { vfree(p); }
int kl_is_vmalloc(const void *p) { return is_vmalloc_addr(p); }
kl_u64 kl_virt_to_phys(const void *p) { phys_addr_t a = virt_to_phys(p); return a ? a : ~0ULL; }

_Static_assert(KL_CACHE_WB == RK_CACHE_WB && KL_CACHE_WC == RK_CACHE_WC && KL_CACHE_UC == RK_CACHE_UC
               && KL_CACHE_UC_MINUS == RK_CACHE_UC_MINUS, "cache types");
void *kl_vmap(const kl_u64 *phys, unsigned long n, int cache) { return rk_vmap((const u64 *)phys, n, cache); }
void kl_vunmap(const void *p) { vunmap(p); }
void *kl_ioremap(kl_u64 phys, unsigned long size, int cache) { return rk_ioremap(phys, size, cache); }
void kl_iounmap(const void *p) { rk_iounmap((void *)p); }
int kl_set_memory_cache(kl_u64 phys, unsigned long pages, int cache) { return rk_set_memory_cache(phys, pages, cache); }
static void wbinvd_one(void *unused) { (void)unused; wbinvd(); }
void kl_wbinvd_all(void) { on_each_cpu(wbinvd_one, NULL, 1); }
unsigned long kl_copy_from_user(void *to, const void *from, unsigned long n) { return copy_from_user(to, from, n); }
unsigned long kl_copy_to_user(void *to, const void *from, unsigned long n) { return copy_to_user(to, from, n); }

/* ---------------- CPUs, tasks, sleeping ---------------- */

int kl_cpu_id(void) { return smp_processor_id(); }
int kl_num_cpus(void) { return rk_num_possible_cpus(); }
void kl_cpu_relax(void) { cpu_relax(); }
void kl_local_bh_disable(void) { rk_local_bh_disable(); }
void kl_local_bh_enable(void) { rk_local_bh_enable(); }
void **kl_task_slot(void) { return rk_linux_task_slot(); }
void kl_set_task_dtor(void (*dtor)(void *)) { rk_linux_set_task_dtor(dtor); }
int kl_task_pid(void) { return rk_current_pid(); }
int kl_task_tgid(void) { return rk_current_tgid(); }
int kl_task_is_kthread(void) { return rk_current_is_kthread(); }
void kl_task_comm(char *buf, unsigned long len) { rk_current_comm(buf, len); }
int kl_signal_pending(void) { return rk_signal_pending(); }
int kl_fatal_signal_pending(void) { return rk_fatal_signal_pending(); }
void kl_yield(void) { schedule(); }
void kl_on_each_cpu(void (*fn)(void *), void *arg) { on_each_cpu(fn, arg, 1); }

int kl_thread_create(int (*fn)(void *), void *arg, const char *name) {
    struct task_struct *t = kthread_run(fn, arg, "%s", name);
    return IS_ERR(t) ? PTR_ERR(t) : 0;
}

struct event { int signalled; wait_queue_head_t wq; };

void *kl_event_new(void) {
    struct event *e = kzalloc(sizeof *e, GFP_ATOMIC);
    if (!e) panic("amdgpu: no memory for an event");
    init_waitqueue_head(&e->wq);
    return e;
}

void kl_event_free(void *ev) {
    struct event *e = ev;
    destroy_waitqueue_head(&e->wq);
    kfree(e);
}

long kl_event_wait(void *ev, int interruptible, kl_u64 timeout_ns) {
    struct event *e = ev;
    long r = __rk_wait_event(e->wq, xchg(&e->signalled, 0), interruptible, timeout_ns);
    return r == -ERESTARTSYS ? -EINTR : r;
}

void kl_event_signal(void *ev) {
    struct event *e = ev;
    xchg(&e->signalled, 1);
    wake_up(&e->wq);
}

/* Between begin and end nothing sleeps or runs a softirq on this CPU, and interrupt
 * handlers don't use the FPU, so one save area per CPU is enough. */
static struct { u8 fx[512]; int busy; } __aligned(64) fpu_area[64];

void kl_kernel_fpu_begin(void) {
    rk_local_bh_disable();
    int cpu = smp_processor_id();
    BUG_ON(cpu >= (int)ARRAY_SIZE(fpu_area));
    BUG_ON(fpu_area[cpu].busy);
    fpu_area[cpu].busy = 1;
    rk_fpu_save(fpu_area[cpu].fx);
}

void kl_kernel_fpu_end(void) {
    int cpu = smp_processor_id();
    BUG_ON(!fpu_area[cpu].busy);
    rk_fpu_restore(fpu_area[cpu].fx);
    fpu_area[cpu].busy = 0;
    rk_local_bh_enable();
}

/* ---------------- time ---------------- */

kl_u64 kl_ktime_ns(void) { return ktime_get_ns(); }
kl_u64 kl_ktime_real_ns(void) { return ktime_get_real_ns(); }
void kl_ndelay(kl_u64 ns) { rk_ndelay(ns); }
void kl_msleep(unsigned int ms) { msleep(ms); }
void kl_usleep(kl_u64 min_us, kl_u64 max_us) { usleep_range(min_us, max_us); }

struct kl_timer { struct timer_list t; void (*fn)(void *); void *arg; };
static void timer_fire(struct timer_list *t) {
    struct kl_timer *k = from_timer(k, t, t);
    k->fn(k->arg);
}

void *kl_timer_new(void (*fn)(void *), void *arg) {
    struct kl_timer *k = kzalloc(sizeof *k, GFP_ATOMIC);
    if (!k) panic("amdgpu: no memory for a timer");
    k->fn = fn;
    k->arg = arg;
    timer_setup(&k->t, timer_fire, 0);
    return k;
}

void kl_timer_arm(void *t, kl_u64 delay_ns) { mod_timer_ns(&((struct kl_timer *)t)->t, ktime_get_ns() + delay_ns); }
int kl_timer_cancel(void *t) { return timer_delete(&((struct kl_timer *)t)->t); }
int kl_timer_cancel_sync(void *t) { return timer_delete_sync(&((struct kl_timer *)t)->t); }
void kl_timer_free(void *t) {
    struct kl_timer *k = t;
    timer_destroy(&k->t);
    kfree(k);
}

/* ---------------- logging ---------------- */

void kl_printk(int level, const char *msg, unsigned long len) { rk_printk(level, msg, len); }
void kl_dump_stack(void) { dump_stack(); }
void kl_get_random_bytes(void *buf, unsigned long len) { get_random_bytes(buf, len); }
void kl_panic(const char *msg) { panic("%s", msg); }

/* ---------------- PCI ---------------- */

int kl_driver_allowed(const char *name) { return !strcmp(name, "amdgpu") || rk_linux_test_drivers(); }

static struct pci_dev **pci_devs;
static int pci_ndevs = -1;

/* First called from kellos_linux_start, before anything else can be. */
int kl_pci_count(void) {
    if (pci_ndevs >= 0) return pci_ndevs;
    int n = 0;
    struct pci_dev *p = NULL;
    while ((p = pci_get_device(PCI_ANY_ID, PCI_ANY_ID, p))) n++;
    pci_devs = kcalloc(n ? n : 1, sizeof *pci_devs, GFP_KERNEL);
    if (!pci_devs) return 0;
    n = 0;
    while ((p = pci_get_device(PCI_ANY_ID, PCI_ANY_ID, p))) pci_devs[n++] = p;
    return pci_ndevs = n;
}

void *kl_pci_dev(int i) { return pci_devs[i]; }

void kl_pci_info(void *kdev, struct kl_pci_info *info) {
    struct pci_dev *p = kdev;
    memset(info, 0, sizeof *info);
    info->domain = p->domain;
    info->vendor = p->vendor;
    info->device = p->device;
    info->subvendor = p->subsystem_vendor;
    info->subdevice = p->subsystem_device;
    info->bus = p->bus_number;
    info->devfn = p->devfn;
    info->revision = p->revision;
    info->hdr_type = p->hdr_type;
    info->pin = p->pin;
    info->irq_line = p->irq_line;
    info->class = p->class;
    for (int b = 0; b < PCI_NUM_RESOURCES; b++) {
        info->bar_start[b] = pci_resource_start(p, b);
        info->bar_len[b] = pci_resource_len(p, b);
        info->bar_flags[b] = pci_resource_flags(p, b);
    }
    /* Kellos doesn't look at expansion ROMs; amdgpu may read its video BIOS there. Only
     * display controllers: sizing briefly changes the register. */
    if ((p->class >> 16) == 0x03 && (p->hdr_type & 0x7f) == 0) {
        u32 old, size;
        pci_read_config_dword(p, 0x30, &old);
        pci_write_config_dword(p, 0x30, ~0x7ffu);
        pci_read_config_dword(p, 0x30, &size);
        pci_write_config_dword(p, 0x30, old);
        size &= ~0x7ffu;
        if (size && (old & ~0x7ffu)) {
            info->bar_start[PCI_ROM_RESOURCE] = old & ~0x7ffu;
            info->bar_len[PCI_ROM_RESOURCE] = (u32)(~size + 1);
            info->bar_flags[PCI_ROM_RESOURCE] = IORESOURCE_MEM;
        }
    }
}

int kl_pci_read(void *kdev, int where, int size, unsigned int *val) {
    u8 b = 0xff; u16 w = 0xffff; u32 d = 0xffffffff;
    int r;
    switch (size) {
    case 1: r = pci_read_config_byte(kdev, where, &b); *val = b; return r;
    case 2: r = pci_read_config_word(kdev, where, &w); *val = w; return r;
    default: r = pci_read_config_dword(kdev, where, &d); *val = d; return r;
    }
}

int kl_pci_write(void *kdev, int where, int size, unsigned int val) {
    switch (size) {
    case 1: return pci_write_config_byte(kdev, where, val);
    case 2: return pci_write_config_word(kdev, where, val);
    default: return pci_write_config_dword(kdev, where, val);
    }
}

int kl_pci_enable(void *kdev) { return pci_enable_device(kdev); }
void kl_pci_disable(void *kdev) { pci_disable_device(kdev); }
void kl_pci_set_master(void *kdev, int on) { if (on) pci_set_master(kdev); else pci_clear_master(kdev); }

int kl_pci_alloc_irq_vectors(void *kdev, unsigned int min, unsigned int max, unsigned int flags) {
    return pci_alloc_irq_vectors(kdev, min, max, flags & PCI_IRQ_ALL_TYPES); /* Linux's values */
}
void kl_pci_free_irq_vectors(void *kdev) { pci_free_irq_vectors(kdev); }
int kl_pci_irq_vector(void *kdev, unsigned int nr) { return pci_irq_vector(kdev, nr); }
int kl_pci_msi_enabled(void *kdev) { return pci_dev_msi_enabled(kdev); }

struct irq_action { struct irq_action *next; unsigned int irq; int (*fn)(int, void *); void *arg; };
static struct irq_action *irq_actions;
static DEFINE_MUTEX(irq_mutex);
static irqreturn_t irq_entry(int irq, void *p) {
    struct irq_action *a = p;
    return a->fn(irq, a->arg) ? IRQ_HANDLED : IRQ_NONE;
}

int kl_request_irq(unsigned int irq, int (*fn)(int, void *), void *arg, const char *name) {
    struct irq_action *a = kzalloc(sizeof *a, GFP_KERNEL);
    if (!a) return -ENOMEM;
    a->irq = irq;
    a->fn = fn;
    a->arg = arg;
    int r = request_irq(irq, irq_entry, IRQF_SHARED, name, a);
    if (r) { kfree(a); return r; }
    mutex_lock(&irq_mutex);
    a->next = irq_actions;
    irq_actions = a;
    mutex_unlock(&irq_mutex);
    return 0;
}

void kl_free_irq(unsigned int irq, void *arg) {
    struct irq_action *a = NULL;
    mutex_lock(&irq_mutex);
    for (struct irq_action **pp = &irq_actions; *pp; pp = &(*pp)->next)
        if ((*pp)->irq == irq && (*pp)->arg == arg) { a = *pp; *pp = a->next; break; }
    mutex_unlock(&irq_mutex);
    if (WARN_ON(!a)) return;
    free_irq(irq, a);
    kfree(a);
}

void kl_disable_irq(unsigned int irq) { disable_irq(irq); }
void kl_enable_irq(unsigned int irq) { enable_irq(irq); }

int kl_dma_set_mask(void *kdev, kl_u64 mask, int coherent) {
    struct pci_dev *p = kdev;
    return coherent ? dma_set_coherent_mask(&p->dev, mask) : dma_set_mask(&p->dev, mask);
}
void *kl_dma_alloc_coherent(void *kdev, unsigned long size, kl_u64 *handle) {
    dma_addr_t h = 0;
    void *v = dma_alloc_coherent(&((struct pci_dev *)kdev)->dev, size, &h, GFP_KERNEL);
    *handle = h;
    return v;
}
void kl_dma_free_coherent(void *kdev, unsigned long size, void *virt, kl_u64 handle) {
    dma_free_coherent(&((struct pci_dev *)kdev)->dev, size, virt, handle);
}
kl_u64 kl_dma_map(void *kdev, kl_u64 phys, unsigned long size, int dir) {
    return dma_map_single(&((struct pci_dev *)kdev)->dev, phys_to_virt(phys), size, dir);
}
void kl_dma_unmap(void *kdev, kl_u64 handle, unsigned long size, int dir) {
    dma_unmap_single(&((struct pci_dev *)kdev)->dev, handle, size, dir);
}

/* ---------------- the console ---------------- */

/* src/fbcon.rs, through src/kc/linux.rs */
bool rk_fbcon_detach(u64 base, u64 len);
void rk_fbcon_restore(void);
int rk_fbcon_attach(u64 phys, u32 width, u32 height, u32 pitch);
bool rk_fbcon_present(void);
int kl_console_detach(kl_u64 base, kl_u64 len) { return rk_fbcon_detach(base, len); }
void kl_console_restore(void) { rk_fbcon_restore(); }
int kl_console_attach(kl_u64 phys, unsigned int width, unsigned int height, unsigned int pitch) { return rk_fbcon_attach(phys, width, height, pitch); }
int kl_console_present(void) { return rk_fbcon_present(); }

/* ---------------- firmware ---------------- */

const void *rk_acpi_table(const char *sig);
const void *kl_acpi_table(const char *sig) { return rk_acpi_table(sig); }

int kl_request_firmware(const char *name, unsigned char **data, unsigned long *size) { return rk_request_firmware(name, data, size); }
void kl_release_firmware(unsigned char *data) { vfree(data); }

/* ---------------- character devices ---------------- */

/* One Linux side registers them all, with the same operations. */
static const struct kl_chrdev_ops *chr_ops;

/* System calls come in with interrupts off; Linux's run with them on, and its code
 * relies on it (waiting for a fence its own interrupt signals, under a spinlock). */
static unsigned long irqs_on(void) {
    unsigned long f = !irqs_disabled();
    if (!f && !in_atomic()) __asm__ __volatile__("sti");
    return f;
}
static void irqs_back(unsigned long was_on) { if (!was_on) __asm__ __volatile__("cli"); }

static int chr_open(struct file *f) {
    unsigned long i = irqs_on();
    int r = chr_ops->open(f->major, f->minor, f->f_flags, &f->private_data);
    irqs_back(i);
    if (!r) f->f_mapping = chr_ops->mapping(f->private_data);
    return r;
}
static int chr_release(struct file *f) {
    unsigned long i = irqs_on();
    int r = chr_ops->release(f->private_data);
    irqs_back(i);
    return r;
}
static long chr_ioctl(struct file *f, unsigned int cmd, unsigned long arg) {
    unsigned long i = irqs_on();
    long r = chr_ops->ioctl(f->private_data, f->f_flags, cmd, arg);
    irqs_back(i);
    return r;
}
static ssize_t chr_read(struct file *f, char __user *buf, size_t n, loff_t *pos) {
    unsigned long i = irqs_on();
    ssize_t r = chr_ops->read(f->private_data, f->f_flags, buf, n, pos);
    irqs_back(i);
    return r;
}
static loff_t chr_llseek(struct file *f, loff_t off, int whence) { return chr_ops->llseek(f->private_data, off, whence); }
static __poll_t chr_poll(struct file *f, poll_table *pt) { return chr_ops->poll(f->private_data, f, pt); }

/* mmap: vm_private_data is the Linux side's vm_area_struct. */
static struct kl_vma kl_view(struct vm_area_struct *v) {
    return (struct kl_vma){ v->vm_start, v->vm_end, v->vm_pgoff, v->vm_flags, v };
}
static void vma_open(struct vm_area_struct *v) {
    struct kl_vma kv = kl_view(v);
    v->vm_private_data = chr_ops->vma_open(v->vm_private_data, &kv);
}
static void vma_close(struct vm_area_struct *v) {
    struct kl_vma kv = kl_view(v);
    unsigned long i = irqs_on();
    chr_ops->vma_close(v->vm_private_data, &kv);
    irqs_back(i);
}
static vm_fault_t vma_fault(struct vm_fault *vmf) {
    struct kl_vma kv = kl_view(vmf->vma);
    unsigned long i = irqs_on();
    int r = chr_ops->vma_fault(vmf->vma->vm_private_data, &kv, vmf->address, vmf->pgoff, vmf->flags & FAULT_FLAG_WRITE);
    irqs_back(i);
    return r == 0 ? RK_FAULT_NOPAGE : r == 2 ? RK_FAULT_OOM : RK_FAULT_SIGBUS;
}
static const struct vm_operations_struct chr_vm_ops = { .open = vma_open, .close = vma_close, .fault = vma_fault };

static int chr_mmap(struct file *f, struct vm_area_struct *v) {
    struct kl_vma kv = kl_view(v);
    void *lvma = NULL;
    unsigned long i = irqs_on();
    int r = chr_ops->mmap(f->private_data, &kv, &lvma);
    irqs_back(i);
    if (r) return r;
    v->vm_private_data = lvma;
    v->vm_ops = &chr_vm_ops;
    v->vm_pgoff = kv.pgoff;
    v->vm_flags = kv.flags;
    return 0;
}

int rk_vm_insert_pfn(struct vm_area_struct *v, unsigned long addr, unsigned long pfn, unsigned int cache, bool write);
int kl_insert_pfn(void *kvma, unsigned long addr, unsigned long pfn, int cache, int write) { return rk_vm_insert_pfn(kvma, addr, pfn, cache, write); }
void unmap_mapping_range(struct address_space *mapping, loff_t holebegin, loff_t holelen, int even_cows);
void kl_unmap_range(void *mapping, long long start, long long len) { unmap_mapping_range(mapping, start, len, 1); }

static const struct file_operations chr_fops = {
    .open = chr_open, .release = chr_release, .read = chr_read, .unlocked_ioctl = chr_ioctl,
    .mmap = chr_mmap, .poll = chr_poll, .llseek = chr_llseek,
};

void *kl_pollq_new(void) { return kzalloc(sizeof(wait_queue_head_t), GFP_KERNEL); }
void kl_pollq_free(void *q) { if (q) { destroy_waitqueue_head((wait_queue_head_t *)q); kfree(q); } }
void kl_pollq_wake(void *q) { wake_up((wait_queue_head_t *)q); }
void kl_pollq_wait(void *q, void *kfile, void *kpt) { poll_wait(kfile, q, kpt); }

int rk_fd_reserve(bool cloexec);
void rk_fd_unreserve(int fd);
void rk_fd_install(int fd, const char *name, unsigned int flags, const struct file_operations *fops, void *private);
int kl_fd_reserve(int cloexec) { return rk_fd_reserve(cloexec); }
void kl_fd_unreserve(int fd) { rk_fd_unreserve(fd); }
void kl_fd_install(int fd, void *lf, const char *name, unsigned int flags) { rk_fd_install(fd, name, flags, &chr_fops, lf); }
void *kl_fd_get(unsigned int fd, void (*get)(void *lf)) {
    struct file *f = fget(fd);
    if (!f) return NULL;
    void *lf = f->f_op == &chr_fops ? f->private_data : NULL;   /* else another C driver's */
    if (lf) get(lf);
    fput(f);
    return lf;
}

int kl_register_chrdev(unsigned int major, const char *name, const struct kl_chrdev_ops *ops) {
    chr_ops = ops;
    int r = register_chrdev(major, name, &chr_fops);
    return r < 0 ? r : 0;
}
void kl_unregister_chrdev(unsigned int major) { unregister_chrdev(major, ""); }
int kl_devfs_create(const char *name, unsigned int major, unsigned int minor, unsigned int mode) { return rk_devfs_create(name, major, minor, mode); }
void kl_devfs_remove(const char *name) { rk_devfs_remove(name); }

/* ---------------- start ---------------- */

/* In a thread of its own (Linux's kernel_init), which boot waits for: probing sleeps,
 * and needs a real `current`. */
static DECLARE_COMPLETION(started);
static int start_result;
static int start_thread(void *unused) {
    (void)unused;
    start_result = kellos_linux_start();
    complete(&started);
    return 0;
}

static int amdgpu_start(void) {
    struct task_struct *t = kthread_run(start_thread, NULL, "linux-init");
    if (IS_ERR(t)) return PTR_ERR(t);
    /* A card that hangs its driver must not hang the boot: the driver goes on alone. */
    if (wait_for_completion_timeout_ms(&started, 60000)) {
        pr_err("amdgpu: the driver has not come up in 60 s; booting on without waiting\n");
        return 0;
    }
    pr_info("amdgpu: Linux DRM and amdgpu started (%d initcalls failed)\n", start_result);
    return start_result ? -EIO : 0;
}
late_initcall(amdgpu_start);
