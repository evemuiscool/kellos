/* rust-os glue for NVIDIA's resource manager: system memory, DMA mapping, firmware.
 *
 * System memory (Linux's nv_alloc_pages, nv-vm.c): RM asks for `page_count` 4 KiB
 * pages, either physically contiguous or in chunks of `page_size`, with a cache type,
 * and gets back their DMA addresses. RM keeps our nv_sysmem_t as its private handle.
 * Memory the GPU reads without snooping (any cache type but CACHED) gets its
 * physical-map alias switched to UC, as Linux does with set_memory_uc, and back to WB
 * before it is freed.
 *
 * DMA: there is no IOMMU, so a device address is the physical address. Mapping only
 * checks the device's address width (nv_set_dma_address_size).
 *
 * Firmware: request_firmware from /lib/firmware or /disk/lib/firmware (on bare metal,
 * the RAM disk tools/mkusb.sh builds carries nvidia/<version>/gsp_*.bin). */
/* Before nv.h pulls in nv-firmware.h: names relative to the firmware directory. */
#define NV_FIRMWARE_FOR_NAME(name) "nvidia/" NV_VERSION_STRING "/" name ".bin"
#include "nv-glue.h"

#define NV_DBG_MEMINFO NV_DBG_INFO /* as nv-linux.h */

/* ---------------- system memory ---------------- */

typedef struct nv_sysmem {
    NvU64 num_pages;       /* 4 KiB pages */
    NvU32 cache_type;      /* NV_MEMORY_* */
    NvU32 chunk_pages;     /* pages per physically contiguous chunk (contig: num_pages) */
    NvBool contig;
    NvBool uncached_alias; /* the physical-map alias was switched away from WB */
    atomic64_t usage_count;
    NvU64 phys[];          /* each 4 KiB page */
} nv_sysmem_t;

/* Allocations that must sit below a device's DMA limit. 0: anywhere. Only GPUs have
 * one; RM also allocates for the control device and for no device at all. RM sets
 * nv->force_dma32_alloc around allocations that must be 32-bit addressable
 * (MEMDESC_FLAGS_ALLOC_32BIT_ADDRESSABLE) and clears it after, as Linux's GFP_DMA32. */
static NvU64 nv_dma_limit(nv_state_t *nv) {
    NvU64 limit = 0;
    if (nv && nv->os_state && nv_dev_of(nv)->pci_dev) {
        NvU64 mask = nv_dev_of(nv)->dma_dev.addressable_limit;
        if (mask != ~0ULL) limit = mask + 1;
    }
    if (nv && nv->force_dma32_alloc && (limit == 0 || limit > (1ULL << 32))) limit = 1ULL << 32;
    return limit;
}

/* Free the chunks holding the first `allocated_pages` pages (each chunk whole). */
static void nv_sysmem_free_chunks(nv_sysmem_t *m, NvU64 allocated_pages) {
    if (m->uncached_alias)
        for (NvU64 i = 0; i < allocated_pages; i += m->chunk_pages)
            rk_set_memory_cache(m->phys[i], m->chunk_pages, RK_CACHE_WB);
    for (NvU64 i = 0; i < allocated_pages; i += m->chunk_pages)
        rk_free_contig(m->phys[i], m->chunk_pages);
}

NV_STATUS NV_API_CALL nv_alloc_pages(nv_state_t *nv, NvU32 page_count, NvU64 page_size, NvBool contiguous,
                                     NvU32 cache_type, NvBool zeroed, NvBool unencrypted, NvS32 node_id,
                                     NvU64 *pte_array, void **priv_data) {
    nv_printf(NV_DBG_MEMINFO, "NVRM: VM: nv_alloc_pages: %u pages, contig %d, page_size 0x%llx, cache_type %u\n",
              page_count, contiguous, page_size, cache_type);
    if (page_count == 0) return NV_ERR_INVALID_ARGUMENT;
    switch (cache_type) {
    case NV_MEMORY_CACHED:
    case NV_MEMORY_UNCACHED:
    case NV_MEMORY_UNCACHED_WEAK:
    case NV_MEMORY_WRITECOMBINED:
    case NV_MEMORY_DEFAULT:
        break;
    default:
        return NV_ERR_NOT_SUPPORTED;
    }

    NvU32 chunk;
    if (contiguous) {
        chunk = page_count;
    } else {
        if (page_size == 0) return NV_ERR_INVALID_ARGUMENT;
        chunk = page_size <= PAGE_SIZE ? 1 : 1u << get_order(page_size);
    }

    nv_sysmem_t *m = kvzalloc(sizeof *m + (size_t)page_count * sizeof(NvU64), GFP_KERNEL);
    if (!m) return NV_ERR_NO_MEMORY;
    m->num_pages = page_count;
    m->cache_type = cache_type;
    m->chunk_pages = chunk;
    m->contig = contiguous;

    NvU64 limit = nv_dma_limit(nv);
    NvU64 done = 0;
    while (done < page_count) {
        /* The last chunk of a non-contiguous allocation is still a whole chunk
         * (RM's page_size granularity), as Linux allocates it. */
        NvU64 phys = rk_alloc_contig(chunk, limit);
        if (!phys) {
            nv_printf(NV_DBG_ERRORS, "NVRM: VM: nv_alloc_pages: out of memory (%u pages, contig %d, chunk %u, limit 0x%llx)\n",
                      page_count, contiguous, chunk, limit);
            nv_sysmem_free_chunks(m, done);
            kvfree(m);
            return NV_ERR_NO_MEMORY;
        }
        /* Always zeroed: RM's memory must not leak old contents to the GPU or users. */
        memset(phys_to_virt(phys), 0, (size_t)chunk * PAGE_SIZE);
        for (NvU32 i = 0; i < chunk && done + i < page_count; i++) m->phys[done + i] = phys + (NvU64)i * PAGE_SIZE;
        done += chunk;
    }
    (void)zeroed;
    (void)unencrypted; /* only confidential computing has encrypted memory */
    (void)node_id;     /* one NUMA node */

    if (cache_type != NV_MEMORY_CACHED) {
        m->uncached_alias = NV_TRUE;
        for (NvU64 i = 0; i < page_count; i += chunk) rk_set_memory_cache(m->phys[i], chunk, RK_CACHE_UC);
    }

    for (NvU64 i = 0; i < (contiguous ? 1 : page_count); i++) pte_array[i] = m->phys[i];
    atomic64_set(&m->usage_count, 1);
    *priv_data = m;
    return NV_OK;
}

NV_STATUS NV_API_CALL nv_free_pages(nv_state_t *nv, NvU32 page_count, NvBool contiguous, NvU32 cache_type, void *priv_data) {
    nv_sysmem_t *m = priv_data;
    nv_printf(NV_DBG_MEMINFO, "NVRM: VM: nv_free_pages: 0x%x\n", page_count);
    /* (Linux defers the free while user mappings remain; there are none yet.) */
    if (!atomic64_dec_and_test(&m->usage_count)) return NV_OK;
    nv_sysmem_free_chunks(m, m->num_pages);
    kvfree(m);
    return NV_OK;
}

NV_STATUS NV_API_CALL nv_get_num_phys_pages(void *pAllocPrivate, NvU32 *pNumPages) {
    nv_sysmem_t *m = pAllocPrivate;
    if (!pNumPages) return NV_ERR_INVALID_ARGUMENT;
    *pNumPages = (NvU32)m->num_pages;
    return NV_OK;
}

/* A kernel virtual address for `size` bytes at page `pageIndex` + `pageOffset` of an
 * allocation. Within one page that is the physical-map address (its cache type was
 * set at allocation); across pages, a vmap with the allocation's cache type. */
void *NV_API_CALL nv_alloc_kernel_mapping(nv_state_t *nv, void *pAllocPrivate, NvU64 pageIndex, NvU32 pageOffset,
                                          NvU64 size, void **pPrivate) {
    nv_sysmem_t *m = pAllocPrivate;
    if (pageIndex >= m->num_pages) return NULL;
    if (size + pageOffset <= PAGE_SIZE) {
        *pPrivate = NULL;
        return (u8 *)phys_to_virt(m->phys[pageIndex]) + pageOffset;
    }
    size += pageOffset;
    NvU64 n = (size + PAGE_SIZE - 1) >> PAGE_SHIFT;
    if (pageIndex + n > m->num_pages) return NULL;
    void *va = rk_vmap((const u64 *)&m->phys[pageIndex], n, m->cache_type == NV_MEMORY_CACHED ? RK_CACHE_WB : RK_CACHE_UC);
    if (!va) {
        nv_printf(NV_DBG_ERRORS, "NVRM: failed to map pages!\n");
        return NULL;
    }
    *pPrivate = (void *)(uintptr_t)n;
    return (u8 *)va + pageOffset;
}

void NV_API_CALL nv_free_kernel_mapping(nv_state_t *nv, void *pAllocPrivate, void *address, void *pPrivate) {
    if (pPrivate) vunmap((void *)((uintptr_t)address & PAGE_MASK));
}

/* RM uses these on memory it pinned or allocated itself, to keep pages alive while it
 * maps them for users. Our frames have no reference counts visible here; nothing frees
 * them behind RM's back, so taking and dropping a reference is a no-op. */
NV_STATUS NV_API_CALL os_get_page(NvU64 address) { return NV_OK; }
NV_STATUS NV_API_CALL os_put_page(NvU64 address) { return NV_OK; }
NvU32 NV_API_CALL os_get_page_refcount(NvU64 address) { return 1; }
NvU32 NV_API_CALL os_count_tail_pages(NvU64 address) { return 0; }

/* ---------------- DMA mapping (no IOMMU) ---------------- */

/* What nv_dma_map_alloc hands back in *priv; nv_dma_unmap_alloc puts the old value back. */
typedef struct {
    void *orig;
    NvU64 page_count;
} nv_dma_map_t;

static NvBool nv_dma_addressable(nv_dma_device_t *dma_dev, NvU64 start, NvU64 len) {
    return start + len - 1 <= dma_dev->addressable_limit;
}

NV_STATUS NV_API_CALL nv_dma_map_alloc(nv_dma_device_t *dma_dev, NvU64 page_count, NvU64 *va_array, NvBool contig, void **priv) {
    /* va_array holds CPU physical addresses; device addresses are the same. */
    for (NvU64 i = 0; i < (contig ? 1 : page_count); i++) {
        NvU64 len = contig ? page_count * PAGE_SIZE : PAGE_SIZE;
        if (!nv_dma_addressable(dma_dev, va_array[i], len)) {
            nv_printf(NV_DBG_ERRORS, "NVRM: DMA map: 0x%llx (+0x%llx) is beyond the device's limit 0x%llx\n",
                      va_array[i], len, dma_dev->addressable_limit);
            return NV_ERR_INVALID_ADDRESS;
        }
    }
    nv_dma_map_t *map = kmalloc(sizeof *map, GFP_KERNEL);
    if (!map) return NV_ERR_NO_MEMORY;
    map->orig = *priv;
    map->page_count = page_count;
    *priv = map;
    return NV_OK;
}

NV_STATUS NV_API_CALL nv_dma_unmap_alloc(nv_dma_device_t *dma_dev, NvU64 page_count, NvU64 *va_array, void **priv) {
    if (!priv || !*priv) return NV_ERR_NOT_SUPPORTED;
    nv_dma_map_t *map = *priv;
    *priv = map->orig;
    kfree(map);
    return NV_OK;
}

/* Peer MMIO (another device's BAR) for the GPU to reach: passed through, as Linux
 * does without dma_map_resource. */
NV_STATUS NV_API_CALL nv_dma_map_mmio(nv_dma_device_t *dma_dev, NvU64 page_count, NvU64 *va) {
    BUG_ON(!va);
    return NV_OK;
}

void NV_API_CALL nv_dma_unmap_mmio(nv_dma_device_t *dma_dev, NvU64 page_count, NvU64 va) {}

/* x86 DMA is cache-coherent: nothing to do (Linux only does work here on ARM). */
void NV_API_CALL nv_dma_cache_invalidate(nv_dma_device_t *dma_dev, void *priv) {}
void NV_API_CALL nv_flush_coherent_cpu_cache_range(nv_state_t *nv, NvU64 cpu_virtual, NvU64 size) {}

/* ---------------- firmware ---------------- */

const void *NV_API_CALL nv_get_firmware(nv_state_t *nv, nv_firmware_type_t fw_type, nv_firmware_chip_family_t fw_chip_family,
                                        const void **fw_buf, NvU32 *fw_size) {
    const char *name = nv_firmware_for_chip_family(fw_type, fw_chip_family);
    const struct firmware *fw;
    if (!name || !*name) {
        nv_printf(NV_DBG_ERRORS, "NVRM: no firmware file for type %d, chip family %d\n", fw_type, fw_chip_family);
        return NULL;
    }
    int rc = request_firmware(&fw, name, NULL);
    if (rc != 0) {
        nv_printf(NV_DBG_ERRORS, "NVRM: request_firmware(%s) failed (%d)\n", name, rc);
        return NULL;
    }
    printk(KERN_INFO "NVRM: firmware %s: %zu bytes\n", name, fw->size);
    *fw_size = (NvU32)fw->size;
    *fw_buf = fw->data;
    return fw;
}

void NV_API_CALL nv_put_firmware(const void *fw_handle) { release_firmware(fw_handle); }
