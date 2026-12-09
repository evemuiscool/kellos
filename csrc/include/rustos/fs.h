/* Character devices, user memory and mmap for kernel C code. */
#ifndef RUSTOS_FS_H
#define RUSTOS_FS_H

#include <rustos/kernel.h>

/* ---------------- user memory ---------------- */

/* Return the number of bytes NOT copied (0 on success), like Linux. A user address is
 * checked and faulted in (copy-on-write broken before writing); a kernel address is
 * copied directly, so a driver's read/write work for in-kernel callers too. Sleeps. */
unsigned long copy_to_user(void __user *dst, const void *src, unsigned long n);
unsigned long copy_from_user(void *dst, const void __user *src, unsigned long n);
unsigned long clear_user(void __user *dst, unsigned long n);
/* Length copied (without the NUL), or -EFAULT. */
long strncpy_from_user(char *dst, const char __user *src, long count);
bool access_ok(const void __user *p, unsigned long n);

/* Linux's pin_user_pages(FOLL_LONGTERM): fault in `n` pages from page-aligned `uaddr`
 * of the calling process (writable if `write`) and pin them; their physical addresses
 * go to phys[]. Returns n, or -errno with nothing pinned. Device mappings can't be
 * pinned. Sleeps. */
long rk_pin_user_pages(unsigned long uaddr, unsigned long n, bool write, u64 *phys);
/* Undo one page of it; `dirty` if the device wrote it. */
void rk_unpin_user_page(u64 phys, bool dirty);
/* Linux's follow_pfn: the frame mapped at `uaddr` of the calling process, which must be
 * a device mapping (VM_IO/VM_PFNMAP; a driver's fault hook runs if needed). 0 or -errno. */
int rk_follow_pfn(unsigned long uaddr, unsigned long *pfn);
#define get_user(x, ptr) ({ __typeof__(*(ptr)) __v; int __e = copy_from_user(&__v, ptr, sizeof(__v)) ? -EFAULT : 0; if (!__e) (x) = __v; __e; })
#define put_user(x, ptr) ({ __typeof__(*(ptr)) __v = (x); copy_to_user(ptr, &__v, sizeof(__v)) ? -EFAULT : 0; })

/* ---------------- ioctl numbers (Linux asm-generic layout) ---------------- */

#define _IOC_NRBITS 8
#define _IOC_TYPEBITS 8
#define _IOC_SIZEBITS 14
#define _IOC_NRSHIFT 0
#define _IOC_TYPESHIFT 8
#define _IOC_SIZESHIFT 16
#define _IOC_DIRSHIFT 30
#define _IOC_NONE 0U
#define _IOC_WRITE 1U
#define _IOC_READ 2U
#define _IOC(dir, type, nr, size) (((dir) << _IOC_DIRSHIFT) | ((type) << _IOC_TYPESHIFT) | ((nr) << _IOC_NRSHIFT) | ((size) << _IOC_SIZESHIFT))
#define _IO(type, nr) _IOC(_IOC_NONE, (type), (nr), 0)
#define _IOR(type, nr, T) _IOC(_IOC_READ, (type), (nr), sizeof(T))
#define _IOW(type, nr, T) _IOC(_IOC_WRITE, (type), (nr), sizeof(T))
#define _IOWR(type, nr, T) _IOC(_IOC_READ | _IOC_WRITE, (type), (nr), sizeof(T))
#define _IOC_DIR(nr) (((nr) >> _IOC_DIRSHIFT) & 3)
#define _IOC_TYPE(nr) (((nr) >> _IOC_TYPESHIFT) & 0xff)
#define _IOC_NR(nr) (((nr) >> _IOC_NRSHIFT) & 0xff)
#define _IOC_SIZE(nr) (((nr) >> _IOC_SIZESHIFT) & 0x3fff)

/* ---------------- files ---------------- */

#define O_ACCMODE 3
#define O_RDONLY 0
#define O_WRONLY 1
#define O_RDWR 2
#define O_NONBLOCK 04000

/* One open file of a C character device. Layout shared with src/kc/chrdev.rs. */
struct file {
    void *private_data;   /* the driver's */
    unsigned int f_flags; /* O_* */
    unsigned int major, minor;
    unsigned int pad;
    void *rk;
};
static inline unsigned int iminor(const struct file *f) { return f->minor; }
static inline unsigned int imajor(const struct file *f) { return f->major; }

/* The C character-device file open as `fd` in the calling process, holding a
 * reference; NULL if `fd` is not open or is some other kind of file. If the process
 * closes `fd` meanwhile, the release runs inside fput() (Linux defers it to the
 * task's return to user space), so don't fput() holding a lock release takes. */
struct file *fget(unsigned int fd);
void fput(struct file *f);

#define VM_READ 0x1UL
#define VM_WRITE 0x2UL
#define VM_EXEC 0x4UL
#define VM_SHARED 0x8UL
#define VM_MAYREAD 0x10UL
#define VM_MAYWRITE 0x20UL
#define VM_MAYEXEC 0x40UL
#define VM_MAYSHARE 0x80UL
#define VM_PFNMAP 0x400UL
#define VM_IO 0x4000UL
#define VM_DONTCOPY 0x20000UL
#define VM_DONTEXPAND 0x40000UL
#define VM_DONTDUMP 0x4000000UL

/* Page protections carry just a cache type here (RK_CACHE_* in rustos/io.h). */
typedef struct { unsigned long cache; } pgprot_t;
static inline pgprot_t pgprot_noncached(pgprot_t p) { (void)p; return (pgprot_t){ 2 }; }
static inline pgprot_t pgprot_writecombine(pgprot_t p) { (void)p; return (pgprot_t){ 1 }; }
static inline pgprot_t pgprot_cached(pgprot_t p) { (void)p; return (pgprot_t){ 0 }; }

struct vm_operations_struct;

/* The mapping being created by mmap(). vm_flags may be changed by the driver (the
 * VM_DONT* / VM_IO / VM_PFNMAP bits are kept; access bits may be dropped, not added).
 * Inside mmap, vm_start is not known yet (it is 0): map with remap_pfn_range or set
 * vm_ops and let the fault hook provide pages, rather than computing addresses. */
struct vm_area_struct {
    unsigned long vm_start, vm_end;
    unsigned long vm_pgoff;     /* the mmap offset in pages */
    unsigned long vm_flags;
    pgprot_t vm_page_prot;      /* write-back unless the driver changes it */
    void *vm_private_data;
    const struct vm_operations_struct *vm_ops;
    void *rk;                   /* NULL in the vm_ops hooks */
};

/* A driver's hooks for a mapping (set vma->vm_ops in mmap). They get a copy of the VMA
 * (vm_private_data and vm_page_prot as mmap left them); changes to it are ignored. */
#define RK_FAULT_PFN 0     /* *pfn is mapped (no page reference: the driver keeps it alive until close) */
#define RK_FAULT_RETRY 1   /* nothing mapped now; the access faults again (Linux's VM_FAULT_NOPAGE) */
#define RK_FAULT_SIGBUS -1
struct vm_operations_struct {
    /* A new VMA shares the mapping: a fork's copy, or a piece split off by munmap or
     * mprotect. Not called for the VMA mmap made. */
    void (*open)(struct vm_area_struct *vma);
    /* A VMA (or piece) went away; its pages were unmapped before. May sleep. */
    void (*close)(struct vm_area_struct *vma);
    /* Page `pgoff` of the mapping (vm_pgoff at mmap + page index, so stable across
     * splits) was touched. Runs with the process's VMA lock held: a lock that is also
     * held around rk_unmap_vmas must only be try-locked here (RK_FAULT_RETRY on failure). */
    int (*fault)(struct vm_area_struct *vma, unsigned long pgoff, bool write, unsigned long *pfn);
};
/* Unmap the pages of every VMA mapped with `ops` (and `private`, unless NULL) in every
 * process (Linux's unmap_mapping_range): the next access runs the fault hook again. */
void rk_unmap_vmas(const struct vm_operations_struct *ops, void *private);
/* Map physical pages `pfn`.. over the whole VMA (addr must be vm_start, size cover it). */
int remap_pfn_range(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn, unsigned long size, pgprot_t prot);
int io_remap_pfn_range(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn, unsigned long size, pgprot_t prot);
/* A dma_alloc_coherent buffer into user space (vm_pgoff = byte offset / PAGE_SIZE into it). */
struct device;
int dma_mmap_coherent(struct device *d, struct vm_area_struct *vma, void *cpu_addr, dma_addr_t handle, size_t size);

#define POLLIN 0x0001
#define POLLPRI 0x0002
#define POLLOUT 0x0004
#define POLLERR 0x0008
#define POLLHUP 0x0010
#define POLLRDNORM 0x0040
#define POLLWRNORM 0x0100
#define EPOLLIN POLLIN
#define EPOLLOUT POLLOUT
#define EPOLLERR POLLERR
#define EPOLLHUP POLLHUP
#define EPOLLRDNORM POLLRDNORM
#define EPOLLWRNORM POLLWRNORM
typedef struct poll_table_struct { void *rk; } poll_table;
/* Note a queue the file's readiness changes on (no-op when pt is NULL). */
void poll_wait(struct file *f, wait_queue_head_t *wq, poll_table *pt);

struct file_operations {
    int (*open)(struct file *f);
    int (*release)(struct file *f);
    /* buf may be a user or a kernel address: always go through copy_to_user/copy_from_user. */
    ssize_t (*read)(struct file *f, char __user *buf, size_t n, loff_t *pos);
    ssize_t (*write)(struct file *f, const char __user *buf, size_t n, loff_t *pos);
    long (*unlocked_ioctl)(struct file *f, unsigned int cmd, unsigned long arg);
    int (*mmap)(struct file *f, struct vm_area_struct *vma);
    __poll_t (*poll)(struct file *f, poll_table *pt);
};

/* major 0: pick a free one (from 240 down). Returns the major or -errno. `name` and
 * `fops` must stay valid (static). Shows in /proc/devices. */
int register_chrdev(unsigned int major, const char *name, const struct file_operations *fops);
void unregister_chrdev(unsigned int major, const char *name);
/* Make /dev/<name> (a char node; `name` may not contain '/'). */
int rk_devfs_create(const char *name, unsigned int major, unsigned int minor, unsigned int mode);
void rk_devfs_remove(const char *name);

#endif
