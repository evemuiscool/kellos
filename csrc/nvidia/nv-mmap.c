/* rust-os glue for NVIDIA's resource manager: user mappings and user memory (Linux's
 * nv-mmap.c, nv-usermap.c, os-usermap.c and os-mlock.c).
 *
 * Mapping RM memory into a process takes two steps, as on Linux. NV_ESC_RM_MAP_MEMORY
 * (an RM ioctl) names a file descriptor of ours, and RM records what it may map
 * there with nv_add_mapping_context_to_file: one context per file. User space then
 * mmap()s that fd at offset 0:
 *
 *  - a GPU file (/dev/nvidiaN) maps the context's ranges of the GPU's BARs: registers
 *    uncached, framebuffer (BAR1) write-combined unless RM says otherwise;
 *  - the control file (/dev/nvidiactl) maps system memory RM allocated
 *    (nv_alloc_pages) or registered, from page `page_index` of it.
 *
 * Pages come from the VMA's fault hook rather than being mapped up front: mmap runs
 * before the address is chosen, and GPU mappings must be revocable anyway (RM revokes
 * them around power transitions; faults then wait until the GPU is usable again).
 * A system-memory mapping holds a reference to its allocation until the VMA goes,
 * so a process may keep a mapping after RM freed the memory (Linux's usage_count).
 *
 * User memory RM pins (os_lock_user_pages, for DMA to user buffers) uses the kernel's
 * rk_pin_user_pages; our "page array" is the pages' physical addresses. */
#include "nv-glue.h"
#include <rustos/fs.h>

#define NV_DBG_MEMINFO NV_DBG_INFO /* as nv-linux.h */

struct nv_mmap_ctx {
    nv_alloc_mapping_context_t c;
};

/* ---------------- mapping contexts (nv-usermap.c) ---------------- */

/* RM validated a mapping and says what mmap() of `fd` may map. */
NV_STATUS NV_API_CALL nv_add_mapping_context_to_file(nv_state_t *nv, nv_usermap_access_params_t *nvuap, NvU32 prot,
                                                     void *pAllocPriv, NvU64 pageIndex, NvU32 fd) {
    void *priv = NULL;
    nv_file_private_t *nvfp = nv_get_file_private(fd, NV_IS_CTL_DEVICE(nv), &priv);
    if (!nvfp) return NV_ERR_INVALID_ARGUMENT;
    nv_file_t *nvf = nv_file_of(nvfp);
    NV_STATUS status = NV_OK;

    struct nv_mmap_ctx *ctx = kzalloc(sizeof *ctx, GFP_KERNEL);
    if (!ctx) {
        status = NV_ERR_NO_MEMORY;
        goto done;
    }
    nv_alloc_mapping_context_t *c = &ctx->c;
    if (NV_IS_CTL_DEVICE(nv)) {
        c->alloc = pAllocPriv;
        c->page_index = pageIndex;
    } else {
        if (&nvf->dev->nv_state != nv) {
            kfree(ctx);
            status = NV_ERR_INVALID_ARGUMENT;
            goto done;
        }
        c->memArea.pRanges = kmalloc(sizeof(MemoryRange) * nvuap->memArea.numRanges, GFP_KERNEL);
        if (!c->memArea.pRanges) {
            kfree(ctx);
            status = NV_ERR_NO_MEMORY;
            goto done;
        }
        c->memArea.numRanges = nvuap->memArea.numRanges;
        memcpy(c->memArea.pRanges, nvuap->memArea.pRanges, sizeof(MemoryRange) * nvuap->memArea.numRanges);
        c->access_start = nvuap->access_start;
        c->access_size = nvuap->access_size;
        /* (page_array: NUMA-onlined GPU memory only.) */
    }
    c->prot = prot;
    c->valid = NV_TRUE;
    c->caching = nvuap->caching;

    down_write(&nvf->va_lock);
    if (!nvf->mmap_ctx) {
        nvf->mmap_ctx = ctx;
        /* The file may map the memory until it closes, whatever RM does meanwhile. */
        if (NV_IS_CTL_DEVICE(nv)) atomic64_inc(&((nv_sysmem_t *)c->alloc)->usage_count);
        ctx = NULL;
    } else {
        status = NV_ERR_STATE_IN_USE;
    }
    up_write(&nvf->va_lock);
    if (ctx) {
        kfree(ctx->c.memArea.pRanges);
        kfree(ctx);
    }
done:
    nv_put_file_private(priv);
    return status;
}

void nv_file_free_mmap(nv_file_t *nvf) {
    struct nv_mmap_ctx *ctx = nvf->mmap_ctx;
    nvf->mmap_ctx = NULL;
    if (!ctx) return;
    if (ctx->c.alloc) nv_sysmem_put(ctx->c.alloc);
    kfree(ctx->c.memArea.pRanges);
    kfree(ctx);
}

/* RM's "user address" for system memory is the mmap cookie it later matches with
 * os_match_mmap_offset: the page's physical address (as Linux). */
NV_STATUS NV_API_CALL nv_alloc_user_mapping(nv_state_t *nv, void *pAllocPrivate, NvU64 pageIndex, NvU32 pageOffset,
                                            NvU64 size, NvU32 protect, NvU64 *pUserAddress, void **ppPrivate) {
    nv_sysmem_t *m = pAllocPrivate;
    if (pageIndex >= m->num_pages) return NV_ERR_INVALID_ARGUMENT;
    *pUserAddress = m->phys[pageIndex] + pageOffset;
    return NV_OK;
}

void NV_API_CALL nv_free_user_mapping(nv_state_t *nv, void *pAllocPrivate, NvU64 userAddress, void *pPrivate) {}

NV_STATUS NV_API_CALL os_match_mmap_offset(void *pAllocPrivate, NvU64 offset, NvU64 *pPageIndex) {
    nv_sysmem_t *m = pAllocPrivate;
    for (NvU64 i = 0; i < m->num_pages; i++) {
        if (m->phys[i] == offset) {
            *pPageIndex = i;
            return NV_OK;
        }
    }
    return NV_ERR_OBJECT_NOT_FOUND;
}

/* ---------------- GPU (BAR) mappings ---------------- */

static vm_fault_t nv_gpu_vma_fault(struct vm_fault *vmf) {
    nv_file_t *nvf = vmf->vma->vm_private_data;
    nv_dev_t *d = nvf->dev;
    nv_state_t *nv = &d->nv_state;

    /* Only try it: nv_revoke_gpu_mappings holds it while it unmaps, and the fault
     * handler may be waited for there (Linux's fault takes the semaphore too, but its
     * unmap_mapping_range never waits for a fault). */
    if (down_trylock(&d->mmap_lock)) return RK_FAULT_RETRY;
    if (!d->safe_to_mmap) {
        /* The GPU is powered down: have RM wake it, and fault again meanwhile. */
        if (d->gpu_wakeup_callback_needed) {
            NV_STATUS st = rm_schedule_gpu_wakeup(NULL, nv);
            if (st != NV_OK) {
                nv_printf(NV_DBG_ERRORS, "NVRM: VM: rm_schedule_gpu_wakeup failed: %x\n", st);
                up(&d->mmap_lock);
                return RK_FAULT_SIGBUS;
            }
            d->gpu_wakeup_callback_needed = NV_FALSE;
        }
        up(&d->mmap_lock);
        return RK_FAULT_RETRY;
    }

    int ret = RK_FAULT_SIGBUS;
    down_read(&nvf->va_lock);
    struct nv_mmap_ctx *ctx = nvf->mmap_ctx;
    if (ctx) {
        NvU64 off = (NvU64)vmf->pgoff << PAGE_SHIFT, cur = 0;
        for (NvU64 i = 0; i < ctx->c.memArea.numRanges; i++) {
            MemoryRange *r = &ctx->c.memArea.pRanges[i];
            if (off < cur + r->size) {
                vmf->pfn = (unsigned long)((r->start + (off - cur)) >> PAGE_SHIFT);
                ret = RK_FAULT_PFN;
                break;
            }
            cur += r->size;
        }
    }
    up_read(&nvf->va_lock);
    if (ret == RK_FAULT_PFN) d->all_mappings_revoked = NV_FALSE;
    up(&d->mmap_lock);
    return ret;
}

/* The VMA keeps the file open, and with it the file's context: nothing to count. */
static const struct vm_operations_struct nv_gpu_vm_ops = {
    .fault = nv_gpu_vma_fault,
};

/* Linux's nv_encode_caching for one memory type: the cache type to map with, or -1. */
static int nv_cache_for(NvU32 cache_type, nv_memory_type_t memory_type) {
    switch (cache_type) {
    case NV_MEMORY_UNCACHED_WEAK:
        return RK_CACHE_UC_MINUS;
    case NV_MEMORY_UNCACHED:
        return memory_type == NV_MEMORY_TYPE_SYSTEM ? RK_CACHE_UC : RK_CACHE_UC_MINUS;
    case NV_MEMORY_DEFAULT:
    case NV_MEMORY_WRITECOMBINED:
        return memory_type == NV_MEMORY_TYPE_REGISTERS ? -1 : RK_CACHE_WC;
    case NV_MEMORY_CACHED:
        return memory_type == NV_MEMORY_TYPE_SYSTEM ? RK_CACHE_WB : -1;
    default:
        nv_printf(NV_DBG_ERRORS, "NVRM: VM: cache type %d not supported for memory type %d!\n", cache_type, memory_type);
        return -1;
    }
}

static int nv_mmap_gpu(nv_file_t *nvf, struct vm_area_struct *vma, nv_alloc_mapping_context_t *c) {
    nv_state_t *nv = &nvf->dev->nv_state;
    if (vma->vm_end - vma->vm_start != memareaSize(c->memArea)) return -ENXIO;
    NvU64 start = c->access_start, len = c->access_size;
    int cache;
    if (IS_REG_OFFSET(nv, start, len)) {
        cache = nv_cache_for(NV_MEMORY_UNCACHED, NV_MEMORY_TYPE_REGISTERS);
    } else if (IS_FB_OFFSET(nv, start, len)) {
        if (IS_UD_OFFSET(nv, start, len)) {
            cache = nv_cache_for(NV_MEMORY_UNCACHED, NV_MEMORY_TYPE_FRAMEBUFFER);
        } else {
            cache = nv_cache_for(rm_disable_iomap_wc() ? NV_MEMORY_UNCACHED : c->caching, NV_MEMORY_TYPE_FRAMEBUFFER);
            if (cache < 0) cache = nv_cache_for(NV_MEMORY_UNCACHED_WEAK, NV_MEMORY_TYPE_FRAMEBUFFER);
        }
    } else {
        /* Elsewhere in the BARs (BAR3/IMEM): Linux's io_remap_pfn_range gets UC- there. */
        cache = RK_CACHE_UC_MINUS;
    }
    if (cache < 0) return -ENXIO;
    vma->vm_page_prot = (pgprot_t){ cache };
    vma->vm_private_data = nvf;
    vma->vm_ops = &nv_gpu_vm_ops;
    vma->vm_flags |= VM_IO | VM_PFNMAP | VM_DONTEXPAND;
    return 0;
}

/* ---------------- system memory mappings (control device) ---------------- */

static vm_fault_t nv_sysmem_vma_fault(struct vm_fault *vmf) {
    nv_sysmem_t *m = vmf->vma->vm_private_data;
    if (vmf->pgoff >= m->num_pages) return RK_FAULT_SIGBUS;
    vmf->pfn = (unsigned long)(m->phys[vmf->pgoff] >> PAGE_SHIFT);
    return RK_FAULT_PFN;
}

static void nv_sysmem_vma_open(struct vm_area_struct *vma) {
    atomic64_inc(&((nv_sysmem_t *)vma->vm_private_data)->usage_count);
}

static void nv_sysmem_vma_close(struct vm_area_struct *vma) { nv_sysmem_put(vma->vm_private_data); }

static const struct vm_operations_struct nv_sysmem_vm_ops = {
    .open = nv_sysmem_vma_open,
    .close = nv_sysmem_vma_close,
    .fault = nv_sysmem_vma_fault,
};

static int nv_mmap_sysmem(struct vm_area_struct *vma, nv_alloc_mapping_context_t *c) {
    nv_sysmem_t *m = c->alloc;
    NvU64 pages = (vma->vm_end - vma->vm_start) >> PAGE_SHIFT;
    if (c->page_index + pages > m->num_pages) return -ERANGE;
    int cache;
    if (m->physical && !rk_is_ram(m->phys[c->page_index], PAGE_SIZE)) {
        cache = nv_cache_for(m->cache_type, NV_MEMORY_TYPE_DEVICE_MMIO);
        vma->vm_flags |= VM_IO;
    } else if (!m->owned) {
        /* Someone else's RAM (pinned user pages): their physical-map alias and the
         * owner's mapping are write-back, so this one is too (no cache-type aliases;
         * x86 DMA snoops). */
        cache = RK_CACHE_WB;
    } else {
        /* Our own: its physical-map alias was given the allocation's cache type. */
        cache = nv_cache_for(m->cache_type, NV_MEMORY_TYPE_SYSTEM);
    }
    if (cache < 0) return -ENXIO;
    vma->vm_page_prot = (pgprot_t){ cache };
    vma->vm_pgoff = c->page_index; /* the fault hook gets page indexes into the allocation */
    atomic64_inc(&m->usage_count);  /* dropped by the VMA's close */
    vma->vm_private_data = m;
    vma->vm_ops = &nv_sysmem_vm_ops;
    vma->vm_flags |= VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP;
    return 0;
}

/* ---------------- mmap ---------------- */

int nvidia_mmap(struct file *f, struct vm_area_struct *vma) {
    nv_file_t *nvf = f->private_data;
    /* A file holding RM objects (NV_ESC_REGISTER_FD) can't also map. */
    if (nvf->nvfp.handles != NULL) return -EINVAL;
    nv_state_t *nv = &nvf->dev->nv_state;
    int ret = -EINVAL;

    down_read(&nvf->va_lock);
    struct nv_mmap_ctx *ctx = nvf->mmap_ctx;
    if (!ctx) {
        /* Not validated by RM first. */
        nv_printf(NV_DBG_ERRORS, "NVRM: VM: invalid mmap context\n");
        goto done;
    }
    if (vma->vm_pgoff != 0) goto done;
    if (!NV_IS_CTL_DEVICE(nv) && nv_check_gpu_state(nv) != NV_OK) goto done;

    ret = NV_IS_CTL_DEVICE(nv) ? nv_mmap_sysmem(vma, &ctx->c) : nv_mmap_gpu(nvf, vma, &ctx->c);
    if (ret == 0 && !(ctx->c.prot & NV_PROTECT_WRITEABLE)) vma->vm_flags &= ~(VM_WRITE | VM_MAYWRITE);
done:
    up_read(&nvf->va_lock);
    return ret;
}

/* ---------------- revocation ---------------- */

/* RM unmaps users' GPU mappings around power transitions (RTD3): later accesses fault
 * and wait in nv_gpu_vma_fault until safe_to_mmap. (Each GPU's VMAs are unmapped; with
 * more than one GPU the others' just fault back in.) */
NV_STATUS NV_API_CALL nv_revoke_gpu_mappings(nv_state_t *nv) {
    if (NV_IS_CTL_DEVICE(nv)) return NV_ERR_NOT_SUPPORTED;
    nv_dev_t *d = nv_dev_of(nv);
    down(&d->mmap_lock);
    rk_unmap_vmas(&nv_gpu_vm_ops, NULL);
    d->all_mappings_revoked = NV_TRUE;
    up(&d->mmap_lock);
    return NV_OK;
}

void NV_API_CALL nv_acquire_mmap_lock(nv_state_t *nv) { down(&nv_dev_of(nv)->mmap_lock); }
void NV_API_CALL nv_release_mmap_lock(nv_state_t *nv) { up(&nv_dev_of(nv)->mmap_lock); }

NvBool NV_API_CALL nv_get_all_mappings_revoked_locked(nv_state_t *nv) { return nv_dev_of(nv)->all_mappings_revoked; }

void NV_API_CALL nv_set_safe_to_mmap_locked(nv_state_t *nv, NvBool safe_to_mmap) {
    nv_dev_t *d = nv_dev_of(nv);
    /* Going unsafe: the next fault schedules one GPU wakeup. */
    if (!safe_to_mmap && d->safe_to_mmap) d->gpu_wakeup_callback_needed = NV_TRUE;
    d->safe_to_mmap = safe_to_mmap;
}

/* ---------------- pinned user memory (os-mlock.c) ---------------- */

/* Pin `page_count` pages of the calling process from `address` for the GPU's DMA.
 * *page_array gets an array of their physical addresses (nv_register_user_pages takes
 * it from there). */
NV_STATUS NV_API_CALL os_lock_user_pages(void *address, NvU64 page_count, void **page_array, NvU32 flags) {
    if (!nv_may_sleep()) {
        nv_printf(NV_DBG_ERRORS, "NVRM: %s(): invalid context!\n", __func__);
        return NV_ERR_NOT_SUPPORTED;
    }
    bool write = DRF_VAL(_LOCK_USER_PAGES, _FLAGS, _WRITE, flags) != 0;
    NvU64 *phys;
    NV_STATUS st = os_alloc_mem((void **)&phys, page_count * sizeof *phys);
    if (st != NV_OK) {
        nv_printf(NV_DBG_ERRORS, "NVRM: failed to allocate page table!\n");
        return st;
    }
    long r = rk_pin_user_pages((unsigned long)address & PAGE_MASK, page_count, write, (u64 *)phys);
    if (r != (long)page_count) {
        os_free_mem(phys);
        return NV_ERR_INVALID_ADDRESS;
    }
    *page_array = phys;
    return NV_OK;
}

NV_STATUS NV_API_CALL os_unlock_user_pages(NvU64 page_count, void *page_array, NvU32 flags) {
    bool write = FLD_TEST_DRF(_LOCK_USER_PAGES, _FLAGS, _WRITE, _YES, flags);
    NvU64 *phys = page_array;
    for (NvU64 i = 0; i < page_count; i++) rk_unpin_user_page(phys[i], write);
    os_free_mem(phys);
    return NV_OK;
}

/* The physical pages behind a user mapping of device memory (another device's BAR, or
 * our own GPU mapping), which must be contiguous. *pte_array: their addresses. */
NV_STATUS NV_API_CALL os_lookup_user_io_memory(void *address, NvU64 page_count, NvU64 **pte_array) {
    if (!nv_may_sleep()) {
        nv_printf(NV_DBG_ERRORS, "NVRM: %s(): invalid context!\n", __func__);
        return NV_ERR_NOT_SUPPORTED;
    }
    NvU64 *res;
    NV_STATUS st = os_alloc_mem((void **)&res, page_count * sizeof *res);
    if (st != NV_OK) {
        nv_printf(NV_DBG_ERRORS, "NVRM: failed to allocate page table!\n");
        return st;
    }
    unsigned long start = (unsigned long)address;
    for (NvU64 i = 0; i < page_count; i++) {
        unsigned long pfn;
        if (rk_follow_pfn(start + i * PAGE_SIZE, &pfn) != 0 ||
            (i > 0 && ((NvU64)pfn << PAGE_SHIFT) != res[i - 1] + PAGE_SIZE)) {
            nv_printf(NV_DBG_ERRORS, "Cannot map memory with base addr 0x%lx and size of 0x%llx pages\n", start, page_count);
            os_free_mem(res);
            return NV_ERR_INVALID_ADDRESS;
        }
        res[i] = (NvU64)pfn << PAGE_SHIFT;
    }
    *pte_array = res;
    return NV_OK;
}
