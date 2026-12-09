/* Self-test of the glue RM's GPU bring-up uses, for QEMU (which has no NVIDIA GPU):
 * system memory (nv_alloc_pages, kernel mappings, cache types), DMA mapping limits,
 * kernel-thread queues, firmware lookup errors. Run by tests/nvidia.rs; returns 0 or
 * the number of the failed check (also logged). */
#include "nv-glue.h"

#define CHECK(n, c) do { if (!(c)) { printk(KERN_ERR "nv selftest: check %d failed: %s\n", n, #c); return n; } } while (0)

static int alloc_test(nv_state_t *nv, NvU32 pages, NvU64 page_size, NvBool contig, NvU32 cache, int base) {
    NvU64 pte[64];
    void *priv = NULL;
    CHECK(base + 1, pages <= 64);
    CHECK(base + 2, nv_alloc_pages(nv, pages, page_size, contig, cache, NV_TRUE, NV_FALSE, -1, pte, &priv) == NV_OK);
    NvU32 n = 0;
    CHECK(base + 3, nv_get_num_phys_pages(priv, &n) == NV_OK && n == pages);
    for (NvU32 i = 0; i < (contig ? 1 : pages); i++) CHECK(base + 4, pte[i] && !(pte[i] & (PAGE_SIZE - 1)));
    if (!contig && page_size > PAGE_SIZE) /* chunks are physically contiguous */
        for (NvU32 i = 1; i < pages; i++)
            if (i % (page_size / PAGE_SIZE)) CHECK(base + 5, pte[i] == pte[i - 1] + PAGE_SIZE);

    /* Single-page mapping: zeroed, writable. */
    void *mp;
    u8 *p = nv_alloc_kernel_mapping(nv, priv, pages - 1, 16, 32, &mp);
    CHECK(base + 6, p && mp == NULL);
    for (int i = 0; i < 32; i++) CHECK(base + 7, p[i] == 0);
    memset(p, 0xa5, 32);
    nv_free_kernel_mapping(nv, priv, p, mp);

    /* A mapping across every page: a pattern written through it shows up through
     * single-page mappings of each page. */
    if (pages > 1) {
        NvU64 size = (NvU64)pages * PAGE_SIZE - 100;
        u8 *v = nv_alloc_kernel_mapping(nv, priv, 0, 100, size, &mp);
        CHECK(base + 8, v && mp != NULL);
        for (NvU64 off = 0; off < size; off += 512) v[off] = (u8)(off >> 9);
        /* The single-page write above (last page, offset 16), seen through this one. */
        CHECK(base + 9, v[(NvU64)(pages - 1) * PAGE_SIZE + 16 - 100] == 0xa5);
        nv_free_kernel_mapping(nv, priv, v, mp);
        for (NvU64 off = 0; off < size; off += 512) {
            NvU64 at = off + 100;
            u8 *q = nv_alloc_kernel_mapping(nv, priv, at / PAGE_SIZE, at % PAGE_SIZE, 1, &mp);
            CHECK(base + 10, q && *q == (u8)(off >> 9));
        }
    }

    /* DMA: a 32-bit device can't reach memory above 4 GiB; mapping hands back its own
     * handle and unmapping restores the caller's. */
    nv_dma_device_t dd = { .dev = NULL, .addressable_limit = ~0ULL };
    void *h = priv;
    CHECK(base + 11, nv_dma_map_alloc(&dd, pages, pte, contig, &h) == NV_OK && h != priv);
    CHECK(base + 12, nv_dma_unmap_alloc(&dd, pages, pte, &h) == NV_OK && h == priv);
    dd.addressable_limit = pte[0] - 1;
    h = priv;
    CHECK(base + 13, nv_dma_map_alloc(&dd, pages, pte, contig, &h) == NV_ERR_INVALID_ADDRESS && h == priv);

    CHECK(base + 14, nv_free_pages(nv, pages, contig, cache, priv) == NV_OK);
    return 0;
}

static atomic64_t q_runs;
static void q_item_fn(void *arg) {
    msleep(5); /* items may sleep */
    atomic64_inc(&q_runs);
    if (arg) kfree(arg);
}

static int queue_test(void) {
    struct os_work_queue q;
    nvq_item_t fixed;
    CHECK(101, nvq_init(&q, "nv_selftest_q") == 0);
    atomic64_set(&q_runs, 0);
    for (int i = 0; i < 4; i++) {
        nvq_item_t *it = kmalloc(sizeof *it, GFP_KERNEL);
        CHECK(102, it != NULL);
        nvq_item_init(it, q_item_fn, it);
        CHECK(103, nvq_schedule(&q, it));
    }
    nvq_item_init(&fixed, q_item_fn, NULL);
    CHECK(104, nvq_schedule(&q, &fixed));
    nvq_flush(&q);
    CHECK(105, atomic64_read(&q_runs) == 5);
    /* Done items can be queued again. */
    CHECK(106, nvq_schedule(&q, &fixed));
    nvq_stop(&q); /* flushes first */
    CHECK(107, atomic64_read(&q_runs) == 6);
    /* The driver-wide queue is up (nvidia_init_module). */
    CHECK(108, nv_global_queue.thread != NULL);
    return 0;
}

static int firmware_test(void) {
    const struct firmware *fw;
    CHECK(201, request_firmware(&fw, "nvidia/does-not-exist.bin", NULL) == -ENOENT && fw == NULL);
    CHECK(202, request_firmware(&fw, "../etc/passwd", NULL) == -EINVAL);
    CHECK(203, request_firmware(&fw, "/etc/passwd", NULL) == -EINVAL);
    return 0;
}

/* The legacy first megabyte, as RM's VBIOS emulator maps it: cached only, through the
 * physical map, and unmapping it is a no-op. */
static int low_meg_test(void) {
    volatile u8 *bda = os_map_kernel_space(0x400, 0x100, NV_MEMORY_CACHED);
    CHECK(301, bda == (volatile u8 *)phys_to_virt(0x400));
    (void)bda[0];
    os_unmap_kernel_space((void *)bda, 0x100);
    void *rom = os_map_kernel_space(0xc0000, 0x40000, NV_MEMORY_CACHED);
    CHECK(302, rom == phys_to_virt(0xc0000));
    os_unmap_kernel_space(rom, 0x40000);
    CHECK(303, os_map_kernel_space(0xa0000, 0x20000, NV_MEMORY_UNCACHED) == NULL);
    /* Busy-waiting with interrupts let in returns with the caller's interrupt state. */
    bool off = irqs_disabled();
    os_delay_us(100);
    CHECK(304, irqs_disabled() == off);
    return 0;
}

int rk_nv_glue_selftest(void) {
    nv_state_t *ctl = nv_get_ctl_state();
    int rc;
    if ((rc = alloc_test(ctl, 3, PAGE_SIZE, NV_FALSE, NV_MEMORY_CACHED, 0))) return rc;
    if ((rc = alloc_test(ctl, 5, 0, NV_TRUE, NV_MEMORY_UNCACHED, 20))) return rc;
    if ((rc = alloc_test(NULL, 20, 64 * 1024, NV_FALSE, NV_MEMORY_WRITECOMBINED, 40))) return rc;
    if ((rc = alloc_test(ctl, 1, PAGE_SIZE, NV_FALSE, NV_MEMORY_UNCACHED, 60))) return rc;
    if ((rc = queue_test())) return rc;
    if ((rc = firmware_test())) return rc;
    if ((rc = low_meg_test())) return rc;
    printk(KERN_INFO "nv selftest: ok\n");
    return 0;
}
