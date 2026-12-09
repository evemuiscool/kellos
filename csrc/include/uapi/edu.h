/* ioctl interface of /dev/edu (csrc/drivers/edu.c), shared with user programs:
 * plain C, no kernel headers. */
#ifndef UAPI_EDU_H
#define UAPI_EDU_H

/* A DMA between user memory and the device's 4 KiB buffer (through the driver's
 * coherent bounce buffer). */
struct edu_dma {
    unsigned long long buf; /* user address */
    unsigned int len;       /* bytes, 1..4096 */
    unsigned int offset;    /* into the device buffer; offset + len <= 4096 */
};

struct edu_stats {
    unsigned long long irqs;      /* interrupts handled */
    unsigned long long fact_irqs; /* factorial completions */
    unsigned long long dma_irqs;  /* DMA completions */
    unsigned long long raised;    /* EDU_IOC_RAISE interrupts */
    unsigned int id;              /* identification register (0x010000ed) */
    unsigned int msi;             /* 1 if interrupts come by MSI */
};

/* Linux _IOWR('E', 1, unsigned int) etc., spelled out. */
#define EDU_IOC_FACTORIAL 0xC0044501u /* in: n, out: n! (32-bit) */
#define EDU_IOC_DMA_TO_DEVICE 0x40104502u
#define EDU_IOC_DMA_FROM_DEVICE 0x40104503u
#define EDU_IOC_STATS 0x80284504u
#define EDU_IOC_RAISE 0x00004505u /* raise an interrupt: wakes poll() */

/* Mappings made through the driver's fault hook (EDU_MMAP_FAULT), counted. */
struct edu_vmstats {
    unsigned long long faults; /* pages the hook provided */
    unsigned long long maps;   /* mmap() calls */
    unsigned long long opens;  /* VMA copies (fork) and pieces (munmap/mprotect splits) */
    unsigned long long closes; /* VMAs (and pieces) gone */
};

/* Pin user pages (rk_pin_user_pages); the driver writes 0xED000000 | page index
 * into the first word of each through the kernel's mapping of the frame. hold = 0:
 * unpin at once. hold = 1: keep them pinned until EDU_IOC_UNPIN, which checks the
 * words are still there (the frames weren't freed and reused meanwhile) and returns
 * the number that weren't. */
struct edu_pin {
    unsigned long long buf;   /* page aligned */
    unsigned int pages;       /* 1..16 */
    unsigned int hold;
};

/* rk_follow_pfn on `addr` of the caller; bar0_pfn is BAR0's frame number. */
struct edu_follow {
    unsigned long long addr;
    unsigned long long pfn;      /* out */
    unsigned long long bar0_pfn; /* out */
    long long ret;               /* out: 0 or -errno */
};

#define EDU_IOC_VMSTATS 0x80204506u /* _IOR('E', 6, struct edu_vmstats) */
#define EDU_IOC_REVOKE 0x00004507u  /* unmap every EDU_MMAP_FAULT page everywhere */
#define EDU_IOC_PIN 0x40104508u     /* _IOW('E', 8, struct edu_pin) */
#define EDU_IOC_UNPIN 0x00004509u
#define EDU_IOC_FOLLOW 0xC020450Au  /* _IOWR('E', 10, struct edu_follow) */

/* mmap offsets */
#define EDU_MMAP_MMIO 0x0           /* BAR0 registers (uncached), up to 1 MiB */
#define EDU_MMAP_DMABUF 0x100000    /* the driver's 4 KiB DMA bounce buffer */
#define EDU_MMAP_FAULT 0x200000     /* 2 pages from a fault hook: the DMA buffer, then BAR0's first page */

#endif
