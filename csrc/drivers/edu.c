/*
 * Driver for QEMU's "edu" teaching device (PCI 1234:11e8), written against the C
 * kernel API the way a Linux driver would be: PCI probe by ID table, BAR mapping,
 * MSI (or INTx) interrupts, coherent DMA, and a character device (/dev/edu) with
 * read, ioctl, mmap and poll. It exists to prove that whole path from C.
 *
 * Device registers (BAR0, see QEMU docs/specs/edu.rst):
 *   0x00 id (0x010000ed)   0x04 liveness (reads back inverted)   0x08 factorial
 *   0x20 status (bit 0 computing, bit 7 raise IRQ when done)
 *   0x24 IRQ status   0x60 IRQ raise   0x64 IRQ acknowledge
 *   0x80 DMA source   0x88 DMA destination   0x90 DMA count
 *   0x98 DMA command (bit 0 start, bit 1 device->RAM, bit 2 raise IRQ 0x100 when done)
 *   The device's DMA buffer is at device address 0x40000, 4 KiB.
 */
#define pr_fmt(fmt) "edu: " fmt
#include <rustos/kernel.h>
#include <rustos/pci.h>
#include <rustos/fs.h>
#include <uapi/edu.h>

#define EDU_ID 0x00
#define EDU_LIVENESS 0x04
#define EDU_FACT 0x08
#define EDU_STATUS 0x20
#define EDU_IRQ_STATUS 0x24
#define EDU_IRQ_RAISE 0x60
#define EDU_IRQ_ACK 0x64
#define EDU_DMA_SRC 0x80
#define EDU_DMA_DST 0x88
#define EDU_DMA_COUNT 0x90
#define EDU_DMA_CMD 0x98
#define EDU_STATUS_COMPUTING 0x01
#define EDU_STATUS_IRQFACT 0x80
#define EDU_DMA_START 0x1
#define EDU_DMA_FROM_DEV 0x2
#define EDU_DMA_IRQ 0x4
#define EDU_IRQ_FACT 0x1
#define EDU_IRQ_DMA 0x100
#define EDU_IRQ_USER 0x10000
#define EDU_BUF_ADDR 0x40000
#define EDU_BUF_SIZE 4096
#define EDU_TIMEOUT_MS 2000

BUILD_BUG_ON(EDU_IOC_FACTORIAL != _IOWR('E', 1, u32));
BUILD_BUG_ON(EDU_IOC_DMA_TO_DEVICE != _IOW('E', 2, struct edu_dma));
BUILD_BUG_ON(EDU_IOC_DMA_FROM_DEVICE != _IOW('E', 3, struct edu_dma));
BUILD_BUG_ON(EDU_IOC_STATS != _IOR('E', 4, struct edu_stats));
BUILD_BUG_ON(EDU_IOC_RAISE != _IO('E', 5));
BUILD_BUG_ON(EDU_IOC_VMSTATS != _IOR('E', 6, struct edu_vmstats));
BUILD_BUG_ON(EDU_IOC_REVOKE != _IO('E', 7));
BUILD_BUG_ON(EDU_IOC_PIN != _IOW('E', 8, struct edu_pin));
BUILD_BUG_ON(EDU_IOC_UNPIN != _IO('E', 9));
BUILD_BUG_ON(EDU_IOC_FOLLOW != _IOWR('E', 10, struct edu_follow));

struct edu {
    struct pci_dev *pdev;
    void __iomem *mmio;
    unsigned int irq;
    int major;
    struct mutex lock;        /* one command at a time */
    struct completion done;   /* factorial or DMA finished */
    wait_queue_head_t events; /* EDU_IOC_RAISE interrupts (poll) */
    void *dma_cpu;
    dma_addr_t dma_handle;
    atomic64_t irqs, fact_irqs, dma_irqs, raised;
    atomic64_t vm_faults, vm_maps, vm_opens, vm_closes;
    u64 uc_page;              /* EDU_MMAP_FAULT page 0: RAM with an uncached physical-map alias */
    u64 held[16];             /* EDU_IOC_PIN with hold */
    unsigned int nheld;
};

/* One instance (QEMU gives at most one in our setups). */
static struct edu *edu_dev;

struct edu_file { struct edu *edu; s64 seen; };

static u32 rd(struct edu *e, unsigned r) { return readl((u8 __iomem *)e->mmio + r); }
static void wr(struct edu *e, unsigned r, u32 v) { writel(v, (u8 __iomem *)e->mmio + r); }
static void wr64(struct edu *e, unsigned r, u64 v) { writeq(v, (u8 __iomem *)e->mmio + r); }

static irqreturn_t edu_irq(int irq, void *dev_id) {
    struct edu *e = dev_id;
    u32 st = rd(e, EDU_IRQ_STATUS);
    if (!st) return IRQ_NONE;
    wr(e, EDU_IRQ_ACK, st);
    atomic64_inc(&e->irqs);
    if (st & EDU_IRQ_FACT) { atomic64_inc(&e->fact_irqs); complete(&e->done); }
    if (st & EDU_IRQ_DMA) { atomic64_inc(&e->dma_irqs); complete(&e->done); }
    if (st & EDU_IRQ_USER) { atomic64_inc(&e->raised); wake_up(&e->events); }
    return IRQ_HANDLED;
}

static long edu_factorial(struct edu *e, u32 __user *arg) {
    u32 n;
    if (get_user(n, arg)) return -EFAULT;
    if (mutex_lock_interruptible(&e->lock)) return -ERESTARTSYS;
    reinit_completion(&e->done);
    wr(e, EDU_STATUS, EDU_STATUS_IRQFACT);
    wr(e, EDU_FACT, n);
    long r = wait_for_completion_timeout_ms(&e->done, EDU_TIMEOUT_MS);
    u32 v = rd(e, EDU_FACT);
    bool busy = rd(e, EDU_STATUS) & EDU_STATUS_COMPUTING;
    mutex_unlock(&e->lock);
    if (r || busy) { pr_err("factorial(%u) timed out\n", n); return -ETIMEDOUT; }
    return put_user(v, arg);
}

static long edu_dma(struct edu *e, const struct edu_dma __user *arg, bool to_device) {
    struct edu_dma d;
    if (copy_from_user(&d, arg, sizeof d)) return -EFAULT;
    if (!d.len || d.len > EDU_BUF_SIZE || d.offset > EDU_BUF_SIZE - d.len) return -EINVAL;
    void __user *ubuf = (void __user *)(unsigned long)d.buf;
    if (!access_ok(ubuf, d.len)) return -EFAULT;
    if (mutex_lock_interruptible(&e->lock)) return -ERESTARTSYS;
    long r = 0;
    if (to_device && copy_from_user(e->dma_cpu, ubuf, d.len)) { r = -EFAULT; goto out; }
    reinit_completion(&e->done);
    if (to_device) {
        wr64(e, EDU_DMA_SRC, e->dma_handle);
        wr64(e, EDU_DMA_DST, EDU_BUF_ADDR + d.offset);
    } else {
        wr64(e, EDU_DMA_SRC, EDU_BUF_ADDR + d.offset);
        wr64(e, EDU_DMA_DST, e->dma_handle);
    }
    wr64(e, EDU_DMA_COUNT, d.len);
    wmb();
    wr(e, EDU_DMA_CMD, EDU_DMA_START | EDU_DMA_IRQ | (to_device ? 0 : EDU_DMA_FROM_DEV));
    if (wait_for_completion_timeout_ms(&e->done, EDU_TIMEOUT_MS) || (rd(e, EDU_DMA_CMD) & EDU_DMA_START)) {
        pr_err("DMA (%s, %u bytes) timed out\n", to_device ? "to device" : "from device", d.len);
        r = -ETIMEDOUT;
        goto out;
    }
    rmb();
    if (!to_device && copy_to_user(ubuf, e->dma_cpu, d.len)) r = -EFAULT;
out:
    mutex_unlock(&e->lock);
    return r;
}

#define EDU_PIN_MAGIC 0xED000000u

static long edu_unpin_held(struct edu *e) {
    long bad = 0;
    for (unsigned int i = 0; i < e->nheld; i++) {
        if (*(u32 *)phys_to_virt(e->held[i]) != (EDU_PIN_MAGIC | i)) bad++;
        rk_unpin_user_page(e->held[i], true);
    }
    e->nheld = 0;
    return bad;
}

static long edu_pin(struct edu *e, const struct edu_pin __user *arg) {
    struct edu_pin p;
    u64 phys[16];
    if (copy_from_user(&p, arg, sizeof p)) return -EFAULT;
    if (!p.pages || p.pages > 16) return -EINVAL;
    long n = rk_pin_user_pages(p.buf, p.pages, true, phys);
    if (n < 0) return n;
    for (unsigned int i = 0; i < p.pages; i++) *(u32 *)phys_to_virt(phys[i]) = EDU_PIN_MAGIC | i;
    if (!p.hold) {
        for (unsigned int i = 0; i < p.pages; i++) rk_unpin_user_page(phys[i], true);
        return 0;
    }
    mutex_lock(&e->lock);
    edu_unpin_held(e);
    memcpy(e->held, phys, p.pages * sizeof phys[0]);
    e->nheld = p.pages;
    mutex_unlock(&e->lock);
    return 0;
}

static long edu_follow(struct edu *e, struct edu_follow __user *arg) {
    struct edu_follow fo;
    unsigned long pfn = 0;
    if (copy_from_user(&fo, arg, sizeof fo)) return -EFAULT;
    fo.ret = rk_follow_pfn(fo.addr, &pfn);
    fo.pfn = pfn;
    fo.bar0_pfn = pci_resource_start(e->pdev, 0) >> PAGE_SHIFT;
    return copy_to_user(arg, &fo, sizeof fo) ? -EFAULT : 0;
}

static const struct vm_operations_struct edu_vm_ops;

static long edu_ioctl(struct file *f, unsigned int cmd, unsigned long arg) {
    struct edu_file *ef = f->private_data;
    struct edu *e = ef->edu;
    switch (cmd) {
    case EDU_IOC_FACTORIAL: return edu_factorial(e, (u32 __user *)arg);
    case EDU_IOC_DMA_TO_DEVICE: return edu_dma(e, (const struct edu_dma __user *)arg, true);
    case EDU_IOC_DMA_FROM_DEVICE: return edu_dma(e, (const struct edu_dma __user *)arg, false);
    case EDU_IOC_RAISE: wr(e, EDU_IRQ_RAISE, EDU_IRQ_USER); return 0;
    case EDU_IOC_STATS: {
        struct edu_stats s = {
            .irqs = atomic64_read(&e->irqs), .fact_irqs = atomic64_read(&e->fact_irqs),
            .dma_irqs = atomic64_read(&e->dma_irqs), .raised = atomic64_read(&e->raised),
            .id = rd(e, EDU_ID), .msi = pci_dev_msi_enabled(e->pdev),
        };
        return copy_to_user((void __user *)arg, &s, sizeof s) ? -EFAULT : 0;
    }
    case EDU_IOC_VMSTATS: {
        struct edu_vmstats s = {
            .faults = atomic64_read(&e->vm_faults), .maps = atomic64_read(&e->vm_maps),
            .opens = atomic64_read(&e->vm_opens), .closes = atomic64_read(&e->vm_closes),
        };
        return copy_to_user((void __user *)arg, &s, sizeof s) ? -EFAULT : 0;
    }
    case EDU_IOC_REVOKE: rk_unmap_vmas(&edu_vm_ops, e); return 0;
    case EDU_IOC_PIN: return edu_pin(e, (const struct edu_pin __user *)arg);
    case EDU_IOC_UNPIN: {
        mutex_lock(&e->lock);
        long bad = edu_unpin_held(e);
        mutex_unlock(&e->lock);
        return bad;
    }
    case EDU_IOC_FOLLOW: return edu_follow(e, (struct edu_follow __user *)arg);
    default: return -ENOTTY;
    }
}

static int edu_open(struct file *f) {
    struct edu_file *ef = kzalloc(sizeof *ef, GFP_KERNEL);
    if (!ef) return -ENOMEM;
    ef->edu = edu_dev;
    ef->seen = atomic64_read(&edu_dev->raised);
    f->private_data = ef;
    return 0;
}

static int edu_release(struct file *f) {
    kfree(f->private_data);
    return 0;
}

/* A status line; reading also marks raised interrupts as seen (for poll). */
static ssize_t edu_read(struct file *f, char __user *buf, size_t n, loff_t *pos) {
    struct edu_file *ef = f->private_data;
    struct edu *e = ef->edu;
    char line[128];
    ef->seen = atomic64_read(&e->raised);
    int len = scnprintf(line, sizeof line, "edu %s id %#010x irqs %lld raised %lld %s\n", pci_name(e->pdev),
                        rd(e, EDU_ID), (long long)atomic64_read(&e->irqs), (long long)ef->seen,
                        pci_dev_msi_enabled(e->pdev) ? "msi" : "intx");
    if (*pos >= len) return 0;
    size_t k = min((size_t)(len - *pos), n);
    if (copy_to_user(buf, line + *pos, k)) return -EFAULT;
    *pos += k;
    return (ssize_t)k;
}

static __poll_t edu_poll(struct file *f, poll_table *pt) {
    struct edu_file *ef = f->private_data;
    poll_wait(f, &ef->edu->events, pt);
    return atomic64_read(&ef->edu->raised) != ef->seen ? (EPOLLIN | EPOLLRDNORM) : 0;
}

/* EDU_MMAP_FAULT: page 0 is uc_page (RAM made uncached, as GPU drivers do with
 * memory the device reads without snooping), page 1 BAR0's first page. Both live as
 * long as the device, so the mapping needs no reference to them. */
static int edu_vm_fault(struct vm_area_struct *vma, unsigned long pgoff, bool write, unsigned long *pfn) {
    struct edu *e = vma->vm_private_data;
    atomic64_inc(&e->vm_faults);
    if (pgoff == 0) *pfn = e->uc_page >> PAGE_SHIFT;
    else if (pgoff == 1) *pfn = pci_resource_start(e->pdev, 0) >> PAGE_SHIFT;
    else return RK_FAULT_SIGBUS;
    return RK_FAULT_PFN;
}
static void edu_vm_open(struct vm_area_struct *vma) { atomic64_inc(&((struct edu *)vma->vm_private_data)->vm_opens); }
static void edu_vm_close(struct vm_area_struct *vma) { atomic64_inc(&((struct edu *)vma->vm_private_data)->vm_closes); }
static const struct vm_operations_struct edu_vm_ops = {
    .open = edu_vm_open,
    .close = edu_vm_close,
    .fault = edu_vm_fault,
};

static int edu_mmap(struct file *f, struct vm_area_struct *vma) {
    struct edu *e = ((struct edu_file *)f->private_data)->edu;
    unsigned long len = vma->vm_end - vma->vm_start, off = vma->vm_pgoff << PAGE_SHIFT;
    if (off == EDU_MMAP_MMIO) {
        if (len > pci_resource_len(e->pdev, 0)) return -EINVAL;
        vma->vm_flags |= VM_IO | VM_DONTCOPY | VM_DONTEXPAND;
        return remap_pfn_range(vma, vma->vm_start, pci_resource_start(e->pdev, 0) >> PAGE_SHIFT, len,
                               pgprot_noncached(vma->vm_page_prot));
    }
    if (off == EDU_MMAP_DMABUF) {
        if (len > EDU_BUF_SIZE) return -EINVAL;
        vma->vm_pgoff = 0;
        return dma_mmap_coherent(&e->pdev->dev, vma, e->dma_cpu, e->dma_handle, EDU_BUF_SIZE);
    }
    if (off == EDU_MMAP_FAULT) {
        if (len > 2 * PAGE_SIZE) return -EINVAL;
        vma->vm_pgoff = 0;
        vma->vm_page_prot = pgprot_noncached(vma->vm_page_prot);
        vma->vm_private_data = e;
        vma->vm_ops = &edu_vm_ops;
        vma->vm_flags |= VM_IO | VM_PFNMAP | VM_DONTEXPAND;
        atomic64_inc(&e->vm_maps);
        return 0;
    }
    return -EINVAL;
}

static const struct file_operations edu_fops = {
    .open = edu_open,
    .release = edu_release,
    .read = edu_read,
    .unlocked_ioctl = edu_ioctl,
    .mmap = edu_mmap,
    .poll = edu_poll,
};

static int edu_probe(struct pci_dev *pdev, const struct pci_device_id *id) {
    if (edu_dev) return -EBUSY;
    struct edu *e = kzalloc(sizeof *e, GFP_KERNEL);
    if (!e) return -ENOMEM;
    int r;
    e->pdev = pdev;
    mutex_init(&e->lock);
    init_completion(&e->done);
    init_waitqueue_head(&e->events);
    if ((r = pci_enable_device(pdev))) goto fail;
    pci_set_master(pdev);
    e->mmio = pci_iomap(pdev, 0, 0);
    if (!e->mmio) { r = -ENOMEM; goto fail; }
    u32 idr = rd(e, EDU_ID);
    if ((idr & 0xff) != 0xed) { dev_err(&pdev->dev, "unexpected id %#x\n", idr); r = -ENODEV; goto fail_unmap; }
    wr(e, EDU_LIVENESS, 0x5a5aa5a5);
    if (rd(e, EDU_LIVENESS) != ~0x5a5aa5a5u) { dev_err(&pdev->dev, "liveness check failed\n"); r = -EIO; goto fail_unmap; }
    /* The device generates 28-bit DMA addresses (QEMU's default dma_mask). */
    dma_set_mask_and_coherent(&pdev->dev, DMA_BIT_MASK(28));
    e->dma_cpu = dma_alloc_coherent(&pdev->dev, EDU_BUF_SIZE, &e->dma_handle, GFP_KERNEL);
    if (!e->dma_cpu) { r = -ENOMEM; goto fail_unmap; }
    e->uc_page = rk_alloc_contig(1, 0);
    if (!e->uc_page) { r = -ENOMEM; goto fail_dma; }
    memset(phys_to_virt(e->uc_page), 0, PAGE_SIZE);
    rk_set_memory_cache(e->uc_page, 1, RK_CACHE_UC);
    if ((r = pci_alloc_irq_vectors(pdev, 1, 1, PCI_IRQ_MSI | PCI_IRQ_INTX)) < 0) goto fail_dma;
    e->irq = pci_irq_vector(pdev, 0);
    if ((r = request_irq(e->irq, edu_irq, 0, "edu", e))) goto fail_vectors;
    if ((r = register_chrdev(0, "edu", &edu_fops)) < 0) goto fail_irq;
    e->major = r;
    edu_dev = e;
    if ((r = rk_devfs_create("edu", e->major, 0, 0666))) goto fail_chrdev;
    pci_set_drvdata(pdev, e);
    dev_info(&pdev->dev, "id %#x, %s vector %#x, DMA buffer at bus %#llx, /dev/edu (major %d)\n", idr,
             pci_dev_msi_enabled(pdev) ? "MSI" : "INTx", e->irq, (unsigned long long)e->dma_handle, e->major);
    return 0;

fail_chrdev:
    edu_dev = NULL;
    unregister_chrdev(e->major, "edu");
fail_irq:
    free_irq(e->irq, e);
fail_vectors:
    pci_free_irq_vectors(pdev);
fail_dma:
    if (e->uc_page) {
        rk_set_memory_cache(e->uc_page, 1, RK_CACHE_WB);
        rk_free_contig(e->uc_page, 1);
    }
    dma_free_coherent(&pdev->dev, EDU_BUF_SIZE, e->dma_cpu, e->dma_handle);
fail_unmap:
    pci_iounmap(pdev, e->mmio);
fail:
    kfree(e);
    return r;
}

static void edu_remove(struct pci_dev *pdev) {
    struct edu *e = pci_get_drvdata(pdev);
    rk_devfs_remove("edu");
    unregister_chrdev(e->major, "edu");
    free_irq(e->irq, e);
    pci_free_irq_vectors(pdev);
    /* Like the rest of remove, this assumes nobody has the device open any more
     * (unbinding is a test hook); unmapping first keeps any stale page table entry
     * from reaching freed memory. */
    rk_unmap_vmas(&edu_vm_ops, e);
    edu_unpin_held(e);
    rk_set_memory_cache(e->uc_page, 1, RK_CACHE_WB);
    rk_free_contig(e->uc_page, 1);
    dma_free_coherent(&pdev->dev, EDU_BUF_SIZE, e->dma_cpu, e->dma_handle);
    pci_iounmap(pdev, e->mmio);
    pci_clear_master(pdev);
    mutex_destroy(&e->lock);
    destroy_completion(&e->done);
    destroy_waitqueue_head(&e->events);
    edu_dev = NULL;
    kfree(e);
}

static const struct pci_device_id edu_ids[] = {
    { PCI_DEVICE(0x1234, 0x11e8) },
    { 0 },
};

static struct pci_driver edu_driver = {
    .name = "edu",
    .id_table = edu_ids,
    .probe = edu_probe,
    .remove = edu_remove,
};

static int __init edu_init(void) { return pci_register_driver(&edu_driver); }
static void __exit edu_exit(void) { pci_unregister_driver(&edu_driver); }
module_init(edu_init);
module_exit(edu_exit);

/* For tests: unbind and rebind (exercises remove and a second probe). */
void edu_rebind(void) {
    edu_exit();
    pci_register_driver(&edu_driver);
}
