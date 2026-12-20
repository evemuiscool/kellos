/* SPDX-License-Identifier: GPL-2.0 */
/*
 * The interface between the two halves of the Linux glue:
 *
 *   csrc/amdgpu/linux/      the Linux side: compiled in the Linux tree against Linux's
 *                           headers, implements Linux's kernel API (lk_*.c)
 *   csrc/amdgpu/shim.c      the kellos side: compiled by build.rs against kellos's C API
 *                           (csrc/include/kellos), implements the kl_* functions below
 *
 * Neither side can include the other's headers (both define kmalloc, spinlock_t,
 * struct pci_dev ...), so this file uses only C's own types, and kernel objects of
 * either side cross as opaque pointers.
 */
#ifndef KELLOS_KL_H
#define KELLOS_KL_H

typedef unsigned long long kl_u64;

/* ---- memory ---- */
/* Physically contiguous pages below `limit` (0: anywhere): physical address or 0. */
kl_u64 kl_alloc_contig(unsigned long pages, kl_u64 limit);
void kl_free_contig(kl_u64 phys, unsigned long pages);
kl_u64 kl_phys_offset(void);               /* the direct map: phys p is at offset + p */
kl_u64 kl_max_pfn(void);
kl_u64 kl_total_ram_pages(void);
kl_u64 kl_free_ram_pages(void);
int kl_is_ram(kl_u64 phys, kl_u64 len);
/* The vmemmap slot (Linux's struct page array): its base, and backing (zeroed) for
 * [va, va + len), mapped on first use. 0 on success. */
kl_u64 kl_vmemmap_base(void);
int kl_vmemmap_populate(kl_u64 va, kl_u64 len);
void *kl_vmalloc(unsigned long size);      /* zeroed */
void kl_vfree(const void *p);
int kl_is_vmalloc(const void *p);
kl_u64 kl_virt_to_phys(const void *p);    /* any mapped kernel address; ~0 if none */
/* Cache types (RK_CACHE_*): */
#define KL_CACHE_WB 0
#define KL_CACHE_WC 1
#define KL_CACHE_UC 2
#define KL_CACHE_UC_MINUS 3
void *kl_vmap(const kl_u64 *phys, unsigned long n, int cache);
void kl_vunmap(const void *p);
void *kl_ioremap(kl_u64 phys, unsigned long size, int cache);
void kl_iounmap(const void *p);
int kl_set_memory_cache(kl_u64 phys, unsigned long pages, int cache);
void kl_wbinvd_all(void);
unsigned long kl_copy_from_user(void *to, const void *from, unsigned long n);  /* bytes left */
unsigned long kl_copy_to_user(void *to, const void *from, unsigned long n);

/* ---- CPUs, tasks, sleeping ---- */
int kl_cpu_id(void);
int kl_num_cpus(void);                     /* possible CPUs: ids are 0..n-1 */
void kl_cpu_relax(void);                   /* busy-wait body (answers TLB shootdowns) */
void kl_local_bh_disable(void);
void kl_local_bh_enable(void);
/* The current kellos task's slot for its Linux task_struct (NULL until set), and the
 * destructor kellos runs on a non-NULL slot when the task goes away. */
void **kl_task_slot(void);
void kl_set_task_dtor(void (*dtor)(void *));
int kl_task_pid(void);
int kl_task_tgid(void);
int kl_task_is_kthread(void);
void kl_task_comm(char *buf, unsigned long len);
int kl_signal_pending(void);
int kl_fatal_signal_pending(void);
/* A kernel thread running fn(arg) at once; 0 or -errno. */
int kl_thread_create(int (*fn)(void *), void *arg, const char *name);
void kl_yield(void);
/* An event a task sleeps on: wait returns once signalled (consuming it), 0; or after
 * timeout_ns (0: none) with -ETIMEDOUT; or, interruptible, on a signal with -EINTR. */
void *kl_event_new(void);
void kl_event_free(void *ev);
long kl_event_wait(void *ev, int interruptible, kl_u64 timeout_ns);
void kl_event_signal(void *ev);
/* Run fn(arg) on every online CPU from a thread bound to it, and wait (an RCU grace
 * period: the kernel is not preemptible). */
void kl_on_each_cpu(void (*fn)(void *), void *arg);
void kl_kernel_fpu_begin(void);
void kl_kernel_fpu_end(void);

/* ---- time ---- */
kl_u64 kl_ktime_ns(void);
kl_u64 kl_ktime_real_ns(void);
void kl_ndelay(kl_u64 ns);                 /* busy */
void kl_msleep(unsigned int ms);
void kl_usleep(kl_u64 min_us, kl_u64 max_us);
/* One-shot timers; fn runs in softirq context. arm: (re)start, relative. cancel:
 * whether it was pending; _sync also waits for a running fn. */
void *kl_timer_new(void (*fn)(void *), void *arg);
void kl_timer_arm(void *t, kl_u64 delay_ns);
int kl_timer_cancel(void *t);
int kl_timer_cancel_sync(void *t);
void kl_timer_free(void *t);

/* ---- logging ---- */
void kl_printk(int level, const char *msg, unsigned long len);
void kl_dump_stack(void);
void kl_get_random_bytes(void *buf, unsigned long len);
void kl_panic(const char *msg) __attribute__((noreturn));

/* ---- PCI ---- */
/* Whether the Linux PCI driver `name` may bind: amdgpu always, others (bochs, for
 * tests in QEMU, whose display kellos's own console uses) only when a test asks. */
int kl_driver_allowed(const char *name);
/* Kellos's PCI functions, by index (0..count-1, stable). */
int kl_pci_count(void);
void *kl_pci_dev(int i);
struct kl_pci_info {
	unsigned short domain, vendor, device, subvendor, subdevice;
	unsigned char bus, devfn, revision, hdr_type, pin, irq_line;
	unsigned int class;                   /* class << 16 | subclass << 8 | prog-if */
	kl_u64 bar_start[7], bar_len[7];      /* 6 = ROM */
	unsigned long bar_flags[7];           /* IORESOURCE_* and PCI_BASE_ADDRESS_* bits */
};
void kl_pci_info(void *kdev, struct kl_pci_info *info);
int kl_pci_read(void *kdev, int where, int size, unsigned int *val);
int kl_pci_write(void *kdev, int where, int size, unsigned int val);
int kl_pci_enable(void *kdev);
void kl_pci_disable(void *kdev);
void kl_pci_set_master(void *kdev, int on);
int kl_pci_alloc_irq_vectors(void *kdev, unsigned int min, unsigned int max, unsigned int flags);
void kl_pci_free_irq_vectors(void *kdev);
int kl_pci_irq_vector(void *kdev, unsigned int nr);
int kl_pci_msi_enabled(void *kdev);
/* fn(irq, arg) in hard-IRQ context; returns 1 if handled. */
int kl_request_irq(unsigned int irq, int (*fn)(int, void *), void *arg, const char *name);
void kl_free_irq(unsigned int irq, void *arg);
void kl_disable_irq(unsigned int irq);
void kl_enable_irq(unsigned int irq);
/* DMA for a PCI function (honours the IOMMU): coherent buffers come back as direct
 * map addresses. */
int kl_dma_set_mask(void *kdev, kl_u64 mask, int coherent);
void *kl_dma_alloc_coherent(void *kdev, unsigned long size, kl_u64 *handle);
void kl_dma_free_coherent(void *kdev, unsigned long size, void *virt, kl_u64 handle);
kl_u64 kl_dma_map(void *kdev, kl_u64 phys, unsigned long size, int dir);   /* ~0 on error */
void kl_dma_unmap(void *kdev, kl_u64 handle, unsigned long size, int dir);

/* ---- the console ---- */
/* Stop drawing on the boot framebuffer if it lies in [base, base + len): 1 if it did. */
int kl_console_detach(kl_u64 base, kl_u64 len);
/* Back to it, if detached and not attached anywhere else since (the driver gave up). */
void kl_console_restore(void);
/* Draw (and offer as /dev/fb0) on an XRGB8888 buffer at bus address `phys`. 0 or -errno. */
int kl_console_attach(kl_u64 phys, unsigned int width, unsigned int height, unsigned int pitch);
int kl_console_present(void);

/* ---- firmware ---- */
/* An ACPI table (header included) by its 4-letter signature, or NULL. */
const void *kl_acpi_table(const char *sig);
int kl_request_firmware(const char *name, unsigned char **data, unsigned long *size);
void kl_release_firmware(unsigned char *data);

/* ---- character devices ---- */
/* Linux-side file operations, called by the kellos side's character device. `lf` is
 * the Linux side's per-open object. */
/* `flags` are the file's current O_* flags. */
struct kl_vma { unsigned long start, end, pgoff, flags; void *kvma; };   /* VM_* as Linux's */
struct kl_chrdev_ops {
	int (*open)(unsigned int major, unsigned int minor, unsigned int flags, void **lf);
	int (*release)(void *lf);
	long (*ioctl)(void *lf, unsigned int flags, unsigned int cmd, unsigned long arg);
	long (*read)(void *lf, unsigned int flags, char *buf, unsigned long len, long long *pos);
	long long (*llseek)(void *lf, long long off, int whence);
	unsigned int (*poll)(void *lf, void *kfile, void *kpt);
	void *(*mapping)(void *lf);       /* what kl_unmap_range calls the file's mappings */
	/* Make a Linux vm_area_struct (*lvma) and run the driver's mmap. kv->flags comes back. */
	int (*mmap)(void *lf, struct kl_vma *kv, void **lvma);
	/* A fork's copy or a split-off piece of `lvma`: its own object. */
	void *(*vma_open)(void *lvma, const struct kl_vma *kv);
	void (*vma_close)(void *lvma, const struct kl_vma *kv);
	/* 0: handled (the access is retried); 1: SIGBUS; 2: out of memory. */
	int (*vma_fault)(void *lvma, const struct kl_vma *kv, unsigned long addr, unsigned long pgoff, int write);
};
/* Map a frame in a fault hook, with a KL_CACHE_* type. */
int kl_insert_pfn(void *kvma, unsigned long addr, unsigned long pfn, int cache, int write);
/* Unmap [start, start + len) (bytes of file offset; 0: to the end) of a mapping everywhere. */
void kl_unmap_range(void *mapping, long long start, long long len);
/* Poll: a kellos wait queue per Linux file. */
void *kl_pollq_new(void);
void kl_pollq_free(void *q);
void kl_pollq_wake(void *q);
void kl_pollq_wait(void *q, void *kfile, void *kpt);
/* Descriptors for Linux files: reserve, then install (which takes over the caller's
 * reference to lf: release() drops it) or unreserve. */
int kl_fd_reserve(int cloexec);
void kl_fd_unreserve(int fd);
void kl_fd_install(int fd, void *lf, const char *name, unsigned int flags);
/* The Linux file behind a descriptor, after calling get(lf), or NULL. */
void *kl_fd_get(unsigned int fd, void (*get)(void *lf));
int kl_register_chrdev(unsigned int major, const char *name, const struct kl_chrdev_ops *ops);
void kl_unregister_chrdev(unsigned int major);
int kl_devfs_create(const char *name, unsigned int major, unsigned int minor, unsigned int mode);
void kl_devfs_remove(const char *name);

#endif
