// SPDX-License-Identifier: GPL-2.0
/*
 * Memory for Linux code on kellos.
 *
 * Linux code does address arithmetic inline: page_to_pfn() is `page - vmemmap`,
 * page_address() is `__va(pfn << PAGE_SHIFT)` with __va(x) = x + page_offset_base,
 * virt_to_page() the reverse. So:
 *   - page_offset_base is kellos's direct map (all RAM, phys p at offset + p);
 *   - vmemmap_base is a kellos virtual slot holding a Linux struct page per page frame,
 *     backed on demand (a 4 KiB page of struct pages per 64 frames) wherever we hand
 *     out memory: lk_populate_range();
 *   - Linux's kmalloc is ours and only ever returns direct-map memory, so that
 *     virt_to_page() of a kmalloc pointer works (kellos's own heap is elsewhere).
 * Small kmalloc sizes come from power-of-two slabs (one page each, the size class in
 * the slab page's page->private); larger ones are physically contiguous pages.
 */
#include <linux/mm.h>
#include <linux/slab.h>
#include <linux/vmalloc.h>
#include <linux/io.h>
#include <linux/dma-mapping.h>
#include <linux/scatterlist.h>
#include <linux/pci.h>
#include <linux/uaccess.h>
#include <linux/pagevec.h>
#include <linux/swap.h>
#include <linux/mman.h>
#include <linux/highmem.h>
#include <linux/rcupdate.h>
#include <asm/set_memory.h>
#include <asm/memtype.h>
#include <asm/pgtable.h>
#include "lk.h"

unsigned long page_offset_base __ro_after_init;
unsigned long vmemmap_base __ro_after_init;
unsigned long phys_base;
pteval_t __default_kernel_pte_mask __read_mostly = ~0;
atomic_long_t _totalram_pages __read_mostly;
DEFINE_STATIC_KEY_MAYBE(CONFIG_INIT_ON_FREE_DEFAULT_ON, init_on_free);
kmem_buckets kmalloc_caches[NR_KMALLOC_TYPES] __ro_after_init;

/* ---------------------------------------------------------------- struct pages */

#define LK_GRANULE_PFNS (PAGE_SIZE / sizeof(struct page))   /* frames per vmemmap page */
static unsigned long *lk_backed;             /* bit per vmemmap page that is mapped */
static unsigned long lk_max_pfn;
static DEFINE_SPINLOCK(lk_backed_lock);

void lk_populate_range(unsigned long phys, unsigned long len)
{
	unsigned long g = (phys >> PAGE_SHIFT) / LK_GRANULE_PFNS;
	unsigned long end = (((phys + len - 1) >> PAGE_SHIFT) / LK_GRANULE_PFNS);

	for (; g <= end; g++) {
		unsigned long flags;

		if (g >= DIV_ROUND_UP(lk_max_pfn, LK_GRANULE_PFNS))
			kl_panic("kellos: struct page for a frame beyond max_pfn");
		if (test_bit(g, lk_backed))
			continue;
		spin_lock_irqsave(&lk_backed_lock, flags);
		if (!test_bit(g, lk_backed)) {
			if (kl_vmemmap_populate(vmemmap_base + g * PAGE_SIZE, PAGE_SIZE))
				kl_panic("kellos: cannot back the vmemmap");
			set_bit(g, lk_backed);
		}
		spin_unlock_irqrestore(&lk_backed_lock, flags);
	}
}

struct page *lk_pfn_to_page(unsigned long pfn)
{
	lk_populate_range(pfn << PAGE_SHIFT, PAGE_SIZE);
	return pfn_to_page(pfn);
}

void lk_mem_init(void)
{
	unsigned long n;

	page_offset_base = kl_phys_offset();
	vmemmap_base = kl_vmemmap_base();
	lk_max_pfn = kl_max_pfn();
	atomic_long_set(&_totalram_pages, kl_total_ram_pages());
	n = BITS_TO_LONGS(DIV_ROUND_UP(lk_max_pfn, LK_GRANULE_PFNS)) * sizeof(long);
	lk_backed = kl_vmalloc(n);           /* not kmalloc: that needs the vmemmap */
	if (!lk_backed)
		kl_panic("kellos: no memory for the vmemmap bitmap");
}

/* ---------------------------------------------------------------- page allocator */

static struct page *lk_alloc_frames(gfp_t gfp, unsigned int order)
{
	unsigned long n = 1UL << order, i;
	kl_u64 phys = kl_alloc_contig(n, (gfp & (__GFP_DMA32 | __GFP_DMA)) ? SZ_4G : 0);
	struct page *page;

	if (!phys)
		return NULL;
	lk_populate_range(phys, n << PAGE_SHIFT);
	page = pfn_to_page(phys >> PAGE_SHIFT);
	memset(page, 0, n * sizeof(*page));
	for (i = 0; i < n; i++)
		INIT_LIST_HEAD(&page[i].lru);
	if (gfp & __GFP_ZERO)
		memset(page_address(page), 0, n << PAGE_SHIFT);
	return page;
}

static void lk_free_frames(struct page *page, unsigned int order)
{
	unsigned long n = 1UL << order;
	kl_u64 phys = page_to_phys(page);

	memset(page, 0, n * sizeof(*page));
	kl_free_contig(phys, n);
}

struct page *__alloc_pages_noprof(gfp_t gfp, unsigned int order, int preferred_nid, nodemask_t *nodemask)
{
	struct page *page = lk_alloc_frames(gfp, order);
	unsigned long i;

	if (!page)
		return NULL;
	set_page_count(page, 1);
	if ((gfp & __GFP_COMP) && order) {
		struct folio *folio = (struct folio *)page;

		__SetPageHead(page);
		folio->_flags_1 = (folio->_flags_1 & ~0xffUL) | order;
		folio->_folio_nr_pages = 1U << order;
		for (i = 1; i < (1UL << order); i++)
			set_compound_head(page + i, page);
	}
	return page;
}

static void lk_free_page_order(struct page *page, unsigned int order)
{
	lk_free_frames(page, order);
}

void __free_pages(struct page *page, unsigned int order)
{
	if (put_page_testzero(page))
		lk_free_page_order(page, PageHead(page) ? compound_order(page) : order);
}

void free_pages(unsigned long addr, unsigned int order)
{
	if (addr)
		__free_pages(virt_to_page((void *)addr), order);
}

unsigned long get_free_pages_noprof(gfp_t gfp_mask, unsigned int order)
{
	struct page *page = __alloc_pages_noprof(gfp_mask & ~__GFP_HIGHMEM, order, 0, NULL);

	return page ? (unsigned long)page_address(page) : 0;
}

void __folio_put(struct folio *folio)
{
	lk_free_page_order(&folio->page, folio_test_large(folio) ? folio_order(folio) : 0);
}

void __folio_batch_release(struct folio_batch *fbatch)
{
	unsigned int i;

	for (i = 0; i < folio_batch_count(fbatch); i++)
		folio_put(fbatch->folios[i]);
	folio_batch_reinit(fbatch);
}

void check_move_unevictable_folios(struct folio_batch *fbatch) { }
void folio_mark_accessed(struct folio *folio) { }
void mark_page_accessed(struct page *page) { }
bool folio_mark_dirty(struct folio *folio) { return true; }
bool set_page_dirty(struct page *page) { return true; }

int page_is_ram(unsigned long pfn)
{
	return kl_is_ram((kl_u64)pfn << PAGE_SHIFT, PAGE_SIZE);
}

void si_meminfo(struct sysinfo *val)
{
	memset(val, 0, sizeof(*val));
	val->totalram = kl_total_ram_pages();
	val->freeram = kl_free_ram_pages();
	val->mem_unit = PAGE_SIZE;
}

/* ---------------------------------------------------------------- kmalloc */

#define LK_MIN_SHIFT 4
#define LK_MAX_SHIFT 11              /* larger: whole pages */
#define LK_TAG_SLAB  0x51ab0000UL
#define LK_TAG_LARGE 0x1a790000UL
#define LK_TAG_MASK  0xffff0000UL

struct lk_class {
	spinlock_t lock;
	void *free;
};
static struct lk_class lk_classes[LK_MAX_SHIFT - LK_MIN_SHIFT + 1];

static void *lk_kmalloc(size_t size, gfp_t flags)
{
	void *p;

	if (!size)
		return ZERO_SIZE_PTR;
	if (size > (1UL << LK_MAX_SHIFT)) {
		unsigned int order = get_order(size);
		struct page *page = lk_alloc_frames(flags, order);

		if (!page)
			return NULL;
		page->private = LK_TAG_LARGE | order;
		return page_address(page);
	} else {
		unsigned int shift = max_t(unsigned int, LK_MIN_SHIFT, fls_long(size - 1));
		struct lk_class *c = &lk_classes[shift - LK_MIN_SHIFT];
		unsigned long irqf;

		spin_lock_irqsave(&c->lock, irqf);
		if (!c->free) {
			struct page *page = lk_alloc_frames(0, 0);
			char *base;
			unsigned long off;

			if (!page) {
				spin_unlock_irqrestore(&c->lock, irqf);
				return NULL;
			}
			page->private = LK_TAG_SLAB | shift;
			base = page_address(page);
			for (off = 0; off < PAGE_SIZE; off += 1UL << shift) {
				*(void **)(base + off) = c->free;
				c->free = base + off;
			}
		}
		p = c->free;
		c->free = *(void **)p;
		spin_unlock_irqrestore(&c->lock, irqf);
		if (flags & __GFP_ZERO)
			memset(p, 0, 1UL << shift);
		return p;
	}
}

static struct page *lk_kmalloc_page(const void *p, unsigned long *tag)
{
	unsigned long a = (unsigned long)p;
	struct page *page;

	if (a < page_offset_base || a >= page_offset_base + (lk_max_pfn << PAGE_SHIFT))
		goto bad;
	page = virt_to_page(p);
	*tag = page->private & LK_TAG_MASK;
	if (*tag == LK_TAG_SLAB || *tag == LK_TAG_LARGE)
		return page;
bad:
	pr_err("kellos: kfree/ksize of %px: not from kmalloc\n", p);
	dump_stack();
	kl_panic("kellos: bad kfree");
}

void kfree(const void *p)
{
	unsigned long tag;
	struct page *page;

	if (ZERO_OR_NULL_PTR(p))
		return;
	page = lk_kmalloc_page(p, &tag);
	if (tag == LK_TAG_LARGE) {
		lk_free_frames(page, page->private & 0xff);
	} else {
		struct lk_class *c = &lk_classes[(page->private & 0xff) - LK_MIN_SHIFT];
		unsigned long irqf;

		spin_lock_irqsave(&c->lock, irqf);
		*(void **)p = c->free;
		c->free = (void *)p;
		spin_unlock_irqrestore(&c->lock, irqf);
	}
}

size_t ksize(const void *p)
{
	unsigned long tag;
	struct page *page;

	if (ZERO_OR_NULL_PTR(p))
		return 0;
	page = lk_kmalloc_page(p, &tag);
	return tag == LK_TAG_LARGE ? PAGE_SIZE << (page->private & 0xff) : 1UL << (page->private & 0xff);
}

size_t kmalloc_size_roundup(size_t size)
{
	if (!size)
		return 0;
	if (size > (1UL << LK_MAX_SHIFT))
		return PAGE_SIZE << get_order(size);
	return 1UL << max_t(unsigned int, LK_MIN_SHIFT, fls_long(size - 1));
}

void *__kmalloc_noprof(size_t size, gfp_t flags) { return lk_kmalloc(size, flags); }
void *__kmalloc_node_noprof(size_t size, gfp_t flags, int node) { return lk_kmalloc(size, flags); }
void *__kmalloc_cache_noprof(struct kmem_cache *s, gfp_t flags, size_t size) { return lk_kmalloc(size, flags); }
void *__kmalloc_large_noprof(size_t size, gfp_t flags) { return lk_kmalloc(size, flags); }
void *__kmalloc_node_track_caller_noprof(size_t size, gfp_t flags, int node, unsigned long caller)
{
	return lk_kmalloc(size, flags);
}

void *krealloc_noprof(const void *p, size_t new_size, gfp_t flags)
{
	size_t old;
	void *n;

	if (!new_size) {
		kfree(p);
		return ZERO_SIZE_PTR;
	}
	old = ksize(p);
	if (old >= new_size) {
		if (flags & __GFP_ZERO)
			memset((char *)p + new_size, 0, old - new_size);
		return (void *)p;
	}
	n = lk_kmalloc(new_size, flags);
	if (n && !ZERO_OR_NULL_PTR(p)) {
		memcpy(n, p, old);
		kfree(p);
	}
	return n;
}

void *__kvmalloc_node_noprof(size_t size, gfp_t flags, int node)
{
	void *p;

	if (size <= 8 * PAGE_SIZE || !gfpflags_allow_blocking(flags)) {
		p = lk_kmalloc(size, flags | __GFP_NOWARN);
		if (p || !gfpflags_allow_blocking(flags))
			return p;
	}
	return kl_vmalloc(size);     /* zeroed */
}

void kvfree(const void *addr)
{
	if (is_vmalloc_addr(addr))
		kl_vfree(addr);
	else
		kfree(addr);
}

void *kvrealloc_noprof(const void *p, size_t size, gfp_t flags)
{
	void *n;
	size_t old;

	if (!is_vmalloc_addr(p))
		return krealloc_noprof(p, size, flags) ?: __kvmalloc_node_noprof(size, flags, NUMA_NO_NODE);
	n = __kvmalloc_node_noprof(size, flags, NUMA_NO_NODE);
	if (!n)
		return NULL;
	old = PAGE_ALIGN(size);        /* vmalloc sizes are not recorded: copy what fits */
	memcpy(n, p, min(old, size));
	kvfree(p);
	return n;
}

void kfree_const(const void *x) { kfree(x); }

char *kstrdup(const char *s, gfp_t gfp)
{
	size_t len;
	char *buf;

	if (!s)
		return NULL;
	len = strlen(s) + 1;
	buf = lk_kmalloc(len, gfp);
	if (buf)
		memcpy(buf, s, len);
	return buf;
}

const char *kstrdup_const(const char *s, gfp_t gfp) { return kstrdup(s, gfp); }

void *kmemdup_noprof(const void *src, size_t len, gfp_t gfp)
{
	void *p = lk_kmalloc(len, gfp);

	if (p)
		memcpy(p, src, len);
	return p;
}

void *memdup_user(const void __user *src, size_t len)
{
	void *p = lk_kmalloc(len, GFP_KERNEL);

	if (!p)
		return ERR_PTR(-ENOMEM);
	if (copy_from_user(p, src, len)) {
		kfree(p);
		return ERR_PTR(-EFAULT);
	}
	return p;
}

void *vmemdup_user(const void __user *src, size_t len)
{
	void *p = kvmalloc(len, GFP_KERNEL);

	if (!p)
		return ERR_PTR(-ENOMEM);
	if (copy_from_user(p, src, len)) {
		kvfree(p);
		return ERR_PTR(-EFAULT);
	}
	return p;
}

void *memdup_user_nul(const void __user *src, size_t len)
{
	char *p = lk_kmalloc(len + 1, GFP_KERNEL);

	if (!p)
		return ERR_PTR(-ENOMEM);
	if (copy_from_user(p, src, len)) {
		kfree(p);
		return ERR_PTR(-EFAULT);
	}
	p[len] = 0;
	return p;
}

char *strndup_user(const char __user *s, long n)
{
	char *p = lk_kmalloc(n, GFP_KERNEL);
	long i;

	if (!p)
		return ERR_PTR(-ENOMEM);
	/* Byte by byte: a short string may end just before an unmapped page. */
	for (i = 0; i < n; i++) {
		if (get_user(p[i], s + i)) {
			kfree(p);
			return ERR_PTR(-EFAULT);
		}
		if (!p[i])
			return p;
	}
	kfree(p);
	return ERR_PTR(-EINVAL);
}

/* ---------------------------------------------------------------- kmem_cache */

struct kmem_cache {
	const char *name;
	unsigned int size;
	slab_flags_t flags;
	void (*ctor)(void *);
};

struct kmem_cache *__kmem_cache_create_args(const char *name, unsigned int object_size,
					    struct kmem_cache_args *args, slab_flags_t flags)
{
	struct kmem_cache *s = lk_kmalloc(sizeof(*s), GFP_KERNEL | __GFP_ZERO);
	unsigned int align = args && args->align ? args->align : sizeof(void *);

	if (!s)
		return NULL;
	if (flags & SLAB_HWCACHE_ALIGN)
		align = max_t(unsigned int, align, L1_CACHE_BYTES);
	s->name = name;
	s->size = max(object_size, align);   /* kmalloc classes are naturally aligned */
	s->flags = flags;
	s->ctor = args ? args->ctor : NULL;
	return s;
}

void *kmem_cache_alloc_noprof(struct kmem_cache *s, gfp_t flags)
{
	void *p = lk_kmalloc(s->size, flags);

	if (p && s->ctor)
		s->ctor(p);
	return p;
}

void *kmem_cache_alloc_lru_noprof(struct kmem_cache *s, struct list_lru *lru, gfp_t flags)
{
	return kmem_cache_alloc_noprof(s, flags);
}

struct lk_deferred_free { struct rcu_head head; void *p; };

static void lk_deferred_free_cb(struct rcu_head *h)
{
	struct lk_deferred_free *d = container_of(h, struct lk_deferred_free, head);

	kfree(d->p);
	kfree(d);
}

void kmem_cache_free(struct kmem_cache *s, void *p)
{
	/* SLAB_TYPESAFE_BY_RCU: the memory keeps its type until a grace period has passed. */
	if (p && (s->flags & SLAB_TYPESAFE_BY_RCU)) {
		struct lk_deferred_free *d = lk_kmalloc(sizeof(*d), GFP_ATOMIC);

		if (d) {
			d->p = p;
			call_rcu(&d->head, lk_deferred_free_cb);
			return;
		}
		synchronize_rcu();
	}
	kfree(p);
}

void kmem_cache_destroy(struct kmem_cache *s)
{
	if (s && (s->flags & SLAB_TYPESAFE_BY_RCU))
		rcu_barrier();
	kfree(s);
}

/* ---------------------------------------------------------------- vmalloc, mappings */

void *vmalloc_noprof(unsigned long size) { return kl_vmalloc(size); }
void *vzalloc_noprof(unsigned long size) { return kl_vmalloc(size); }
void vfree(const void *addr) { if (addr) kl_vfree(addr); }
bool is_vmalloc_addr(const void *x) { return kl_is_vmalloc(x); }
int is_vmalloc_or_module_addr(const void *x) { return kl_is_vmalloc(x); }

struct page *vmalloc_to_page(const void *addr)
{
	kl_u64 phys = kl_virt_to_phys(addr);

	return phys == ~0ULL ? NULL : lk_pfn_to_page(phys >> PAGE_SHIFT);
}

static int lk_prot_cache(pgprot_t prot)
{
	switch (pgprot_val(prot) & (_PAGE_PAT | _PAGE_PCD | _PAGE_PWT)) {
	case 0: return KL_CACHE_WB;
	case _PAGE_PWT: return KL_CACHE_WC;
	case _PAGE_PCD: return KL_CACHE_UC_MINUS;
	default: return KL_CACHE_UC;
	}
}

void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot)
{
	kl_u64 *phys = kmalloc_array(count, sizeof(*phys), GFP_KERNEL);
	void *v;
	unsigned int i;

	if (!phys)
		return NULL;
	for (i = 0; i < count; i++)
		phys[i] = page_to_phys(pages[i]);
	v = kl_vmap(phys, count, lk_prot_cache(prot));
	kfree(phys);
	return v;
}

void vunmap(const void *addr) { if (addr) kl_vunmap(addr); }

void __iomem *ioremap(resource_size_t offset, unsigned long size)
{
	return (void __iomem *)kl_ioremap(offset, size, KL_CACHE_UC_MINUS);
}

void __iomem *ioremap_wc(resource_size_t offset, unsigned long size)
{
	return (void __iomem *)kl_ioremap(offset, size, KL_CACHE_WC);
}

void __iomem *ioremap_cache(resource_size_t offset, unsigned long size)
{
	return (void __iomem *)kl_ioremap(offset, size, KL_CACHE_WB);
}

void iounmap(volatile void __iomem *addr)
{
	if (addr)
		kl_iounmap((const void *)addr);
}

static bool lk_in_direct_map(const void *p)
{
	unsigned long a = (unsigned long)p;

	return a >= page_offset_base && a < page_offset_base + (lk_max_pfn << PAGE_SHIFT);
}

void *memremap(resource_size_t offset, size_t size, unsigned long flags)
{
	if ((flags & MEMREMAP_WB) && kl_is_ram(offset, size)) {
		lk_populate_range(offset, size);
		return __va(offset);
	}
	if (flags & MEMREMAP_WB)
		return (void __force *)ioremap_cache(offset, size);
	if (flags & MEMREMAP_WC)
		return (void __force *)ioremap_wc(offset, size);
	return NULL;
}

void memunmap(void *addr)
{
	if (addr && !lk_in_direct_map(addr))
		iounmap((void __iomem *)addr);
}

int arch_phys_wc_add(unsigned long base, unsigned long size) { return 0; }
void arch_phys_wc_del(int handle) { }
int arch_io_reserve_memtype_wc(resource_size_t start, resource_size_t size) { return 0; }
void arch_io_free_memtype_wc(resource_size_t start, resource_size_t size) { }

static int lk_set_pages(struct page **pages, int numpages, int cache)
{
	int i;

	for (i = 0; i < numpages; i++)
		if (kl_set_memory_cache(page_to_phys(pages[i]), 1, cache))
			return -EINVAL;
	return 0;
}

int set_pages_array_wc(struct page **pages, int numpages) { return lk_set_pages(pages, numpages, KL_CACHE_WC); }
int set_pages_array_uc(struct page **pages, int numpages) { return lk_set_pages(pages, numpages, KL_CACHE_UC_MINUS); }
int set_pages_array_wb(struct page **pages, int numpages) { return lk_set_pages(pages, numpages, KL_CACHE_WB); }

/* Kellos programs the PAT with Linux's layout (src/pat.rs). */
unsigned long cachemode2protval(enum page_cache_mode pcm)
{
	switch (pcm) {
	case _PAGE_CACHE_MODE_WB: return 0;
	case _PAGE_CACHE_MODE_WC: return _PAGE_PWT;
	case _PAGE_CACHE_MODE_UC_MINUS: return _PAGE_PCD;
	case _PAGE_CACHE_MODE_UC: return _PAGE_PCD | _PAGE_PWT;
	case _PAGE_CACHE_MODE_WT: return _PAGE_PAT | _PAGE_PCD | _PAGE_PWT;
	case _PAGE_CACHE_MODE_WP: return _PAGE_PAT | _PAGE_PWT;
	default: return _PAGE_PCD | _PAGE_PWT;
	}
}

pgprot_t pgprot_writecombine(pgprot_t prot)
{
	return __pgprot((pgprot_val(prot) & ~(_PAGE_PAT | _PAGE_PCD | _PAGE_PWT)) | _PAGE_PWT);
}

pgprot_t vm_get_page_prot(unsigned long vm_flags)
{
	pteval_t v = _PAGE_PRESENT | _PAGE_USER | _PAGE_ACCESSED;

	if ((vm_flags & (VM_WRITE | VM_SHARED)) == (VM_WRITE | VM_SHARED))
		v |= _PAGE_RW;
	if (!(vm_flags & VM_EXEC))
		v |= _PAGE_NX;
	return __pgprot(v);
}

int wbinvd_on_all_cpus(void)
{
	kl_wbinvd_all();
	return 0;
}

/* ---------------------------------------------------------------- user copies */

unsigned long _copy_from_user(void *to, const void __user *from, unsigned long n)
{
	unsigned long left = kl_copy_from_user(to, (const void __force *)from, n);

	if (left)
		memset((char *)to + (n - left), 0, left);
	return left;
}

unsigned long _copy_to_user(void __user *to, const void *from, unsigned long n)
{
	return kl_copy_to_user((void __force *)to, from, n);
}

/* ---------------------------------------------------------------- DMA */

static void *lk_dma_kdev(struct device *dev)
{
	void *k = dev ? lk_pci_kdev(dev) : NULL;

	if (!k)
		WARN_ONCE(1, "kellos: DMA for a device that is not PCI\n");
	return k;
}

int dma_set_mask(struct device *dev, u64 mask)
{
	void *k = lk_dma_kdev(dev);

	if (!k || !dev->dma_mask)
		return -EIO;
	*dev->dma_mask = mask;
	return kl_dma_set_mask(k, mask, 0);
}

int dma_set_coherent_mask(struct device *dev, u64 mask)
{
	void *k = lk_dma_kdev(dev);

	if (!k)
		return -EIO;
	dev->coherent_dma_mask = mask;
	return kl_dma_set_mask(k, mask, 1);
}

bool dma_addressing_limited(struct device *dev)
{
	return dev->dma_mask && *dev->dma_mask < ((u64)lk_max_pfn << PAGE_SHIFT) - 1;
}

size_t dma_max_mapping_size(struct device *dev) { return SIZE_MAX; }

void *dma_alloc_attrs(struct device *dev, size_t size, dma_addr_t *dma_handle, gfp_t flag, unsigned long attrs)
{
	void *k = lk_dma_kdev(dev);
	kl_u64 h;
	void *v;

	if (!k)
		return NULL;
	v = kl_dma_alloc_coherent(k, PAGE_ALIGN(size), &h);
	if (!v)
		return NULL;
	lk_populate_range(kl_virt_to_phys(v), PAGE_ALIGN(size));
	*dma_handle = h;
	return v;
}

void dma_free_attrs(struct device *dev, size_t size, void *cpu_addr, dma_addr_t dma_handle, unsigned long attrs)
{
	void *k = lk_dma_kdev(dev);

	if (k && cpu_addr)
		kl_dma_free_coherent(k, PAGE_ALIGN(size), cpu_addr, dma_handle);
}

dma_addr_t dma_map_page_attrs(struct device *dev, struct page *page, size_t offset, size_t size,
			      enum dma_data_direction dir, unsigned long attrs)
{
	void *k = lk_dma_kdev(dev);

	if (!k)
		return DMA_MAPPING_ERROR;
	return kl_dma_map(k, page_to_phys(page) + offset, size, dir);
}

void dma_unmap_page_attrs(struct device *dev, dma_addr_t addr, size_t size,
			  enum dma_data_direction dir, unsigned long attrs)
{
	void *k = lk_dma_kdev(dev);

	if (k)
		kl_dma_unmap(k, addr, size, dir);
}

/* Peer MMIO: bus address = physical address (no IOMMU remapping of BARs yet). */
dma_addr_t dma_map_resource(struct device *dev, phys_addr_t phys_addr, size_t size,
			    enum dma_data_direction dir, unsigned long attrs)
{
	return phys_addr;
}

void dma_unmap_resource(struct device *dev, dma_addr_t addr, size_t size,
			enum dma_data_direction dir, unsigned long attrs) { }

void dma_unmap_sg_attrs(struct device *dev, struct scatterlist *sg, int nents,
			enum dma_data_direction dir, unsigned long attrs)
{
	struct scatterlist *s;
	int i;

	for_each_sg(sg, s, nents, i)
		dma_unmap_page_attrs(dev, sg_dma_address(s), sg_dma_len(s), dir, attrs);
}

int dma_map_sgtable(struct device *dev, struct sg_table *sgt, enum dma_data_direction dir, unsigned long attrs)
{
	struct scatterlist *s;
	int i;

	for_each_sgtable_sg(sgt, s, i) {
		dma_addr_t a = dma_map_page_attrs(dev, sg_page(s), s->offset, s->length, dir, attrs);

		if (a == DMA_MAPPING_ERROR) {
			dma_unmap_sg_attrs(dev, sgt->sgl, i, dir, attrs);
			return -EIO;
		}
		sg_dma_address(s) = a;
		sg_dma_len(s) = s->length;
	}
	sgt->nents = sgt->orig_nents;
	return 0;
}
