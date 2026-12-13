/* MMIO, port I/O and cache control. */
#ifndef KELLOS_IO_H
#define KELLOS_IO_H

#include <kellos/kernel.h>

/* Cache types (src/pat.rs). */
#define RK_CACHE_WB 0
#define RK_CACHE_WC 1
#define RK_CACHE_UC 2
#define RK_CACHE_UC_MINUS 3
#define RK_CACHE_WT 4

/* Map device memory into the kernel (vmalloc-like region, guard pages). NULL on failure. */
void __iomem *rk_ioremap(phys_addr_t phys, size_t size, int cache);
void rk_iounmap(volatile void __iomem *addr);
static inline void __iomem *ioremap(phys_addr_t p, size_t n) { return rk_ioremap(p, n, RK_CACHE_UC_MINUS); }
static inline void __iomem *ioremap_uc(phys_addr_t p, size_t n) { return rk_ioremap(p, n, RK_CACHE_UC); }
static inline void __iomem *ioremap_wc(phys_addr_t p, size_t n) { return rk_ioremap(p, n, RK_CACHE_WC); }
static inline void __iomem *ioremap_cache(phys_addr_t p, size_t n) { return rk_ioremap(p, n, RK_CACHE_WB); }
static inline void iounmap(volatile void __iomem *a) { rk_iounmap(a); }

#define __RK_MMIO(sz, T)                                                                        \
    static inline T read##sz(const volatile void __iomem *a) { T v = *(const volatile T *)a; barrier(); return v; } \
    static inline void write##sz(T v, volatile void __iomem *a) { barrier(); *(volatile T *)a = v; }
__RK_MMIO(b, u8)
__RK_MMIO(w, u16)
__RK_MMIO(l, u32)
__RK_MMIO(q, u64)
#undef __RK_MMIO
#define readb_relaxed readb
#define readw_relaxed readw
#define readl_relaxed readl
#define readq_relaxed readq
#define writeb_relaxed writeb
#define writew_relaxed writew
#define writel_relaxed writel
#define writeq_relaxed writeq
#define ioread8 readb
#define ioread16 readw
#define ioread32 readl
#define iowrite8 writeb
#define iowrite16 writew
#define iowrite32 writel

static inline void memcpy_fromio(void *dst, const volatile void __iomem *src, size_t n) {
    u8 *d = dst; const volatile u8 *s = src;
    while (n--) *d++ = *s++;
}
static inline void memcpy_toio(volatile void __iomem *dst, const void *src, size_t n) {
    volatile u8 *d = dst; const u8 *s = src;
    while (n--) *d++ = *s++;
}
static inline void memset_io(volatile void __iomem *dst, int c, size_t n) {
    volatile u8 *d = dst;
    while (n--) *d++ = (u8)c;
}

static inline u8 inb(u16 port) { u8 v; __asm__ __volatile__("inb %1, %0" : "=a"(v) : "Nd"(port)); return v; }
static inline u16 inw(u16 port) { u16 v; __asm__ __volatile__("inw %1, %0" : "=a"(v) : "Nd"(port)); return v; }
static inline u32 inl(u16 port) { u32 v; __asm__ __volatile__("inl %1, %0" : "=a"(v) : "Nd"(port)); return v; }
static inline void outb(u8 v, u16 port) { __asm__ __volatile__("outb %0, %1" :: "a"(v), "Nd"(port)); }
static inline void outw(u16 v, u16 port) { __asm__ __volatile__("outw %0, %1" :: "a"(v), "Nd"(port)); }
static inline void outl(u32 v, u16 port) { __asm__ __volatile__("outl %0, %1" :: "a"(v), "Nd"(port)); }

static inline void clflush(volatile void *p) { __asm__ __volatile__("clflush %0" : "+m"(*(volatile char *)p)); }
static inline void clflush_cache_range(void *p, size_t n) {
    char *c = (char *)((unsigned long)p & ~63UL), *e = (char *)p + n;
    mb();
    for (; c < e; c += 64) clflush(c);
    mb();
}
static inline void wbinvd(void) { __asm__ __volatile__("wbinvd" ::: "memory"); }

#endif
