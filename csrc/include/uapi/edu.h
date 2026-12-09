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

/* mmap offsets */
#define EDU_MMAP_MMIO 0x0           /* BAR0 registers (uncached), up to 1 MiB */
#define EDU_MMAP_DMABUF 0x100000    /* the driver's 4 KiB DMA bounce buffer */

#endif
