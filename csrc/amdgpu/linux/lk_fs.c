// SPDX-License-Identifier: GPL-2.0
/*
 * Files for Linux code on kellos.
 *
 * A Linux character device (DRM's major 226) is registered with kellos through the
 * shim; each open of its /dev node makes a Linux struct file (and the minor's struct
 * inode, made once) and calls the Linux file_operations, so DRM sees what it would on
 * Linux: stub fops whose open replaces f_op with the driver's. device_add() of a device
 * with a devt on such a major creates the /dev node (dri/card0, dri/renderD128).
 *
 * The pseudo filesystems Linux code mounts for anonymous inodes (DRM's, dma-buf's)
 * are plain objects here: an inode is a struct inode with its address_space.
 *
 * mmap: each kellos VMA of such a file has a Linux vm_area_struct (struct lk_vma), made
 * by mmap, copied for a fork or a split, whose bounds are refreshed at every hook; the
 * driver's fault hook maps frames through vmf_insert_pfn_prot(). poll: the Linux wait
 * queues a driver names wake one kellos queue per file, kept until the file's release.
 * Files Linux code makes itself (dma-buf, sync_file) become kellos descriptors whose
 * release drops the Linux file's reference.
 */
#include <linux/fs.h>
#include <linux/file.h>
#include <linux/fdtable.h>
#include <linux/anon_inodes.h>
#include <linux/mount.h>
#include <linux/pseudo_fs.h>
#include <linux/fs_context.h>
#include <linux/slab.h>
#include <linux/poll.h>
#include <linux/mm.h>
#include <linux/shmem_fs.h>
#include <linux/pagemap.h>
#include <linux/device.h>
#include <linux/kdev_t.h>
#include <linux/cred.h>
#include <linux/wait.h>
#include <asm/pgtable.h>
#include <drm/drm_ioctl.h>
#include "lk.h"

/* ---------------------------------------------------------------- inodes */

static void lk_inode_init(struct inode *inode, struct super_block *sb)
{
	struct address_space *m = &inode->i_data;

	inode->i_sb = sb;
	atomic_set(&inode->i_count, 1);
	spin_lock_init(&inode->i_lock);
	init_rwsem(&inode->i_rwsem);
	inode->i_mapping = m;
	m->host = inode;
	xa_init_flags(&m->i_pages, XA_FLAGS_LOCK_IRQ);
	init_rwsem(&m->i_mmap_rwsem);
	m->i_mmap = RB_ROOT_CACHED;
	spin_lock_init(&m->i_private_lock);
	INIT_LIST_HEAD(&m->i_private_list);
	mapping_set_gfp_mask(m, GFP_HIGHUSER_MOVABLE);
}

struct inode *alloc_anon_inode(struct super_block *sb)
{
	struct inode *inode = kzalloc(sizeof(*inode), GFP_KERNEL);

	if (!inode)
		return ERR_PTR(-ENOMEM);
	lk_inode_init(inode, sb);
	inode->i_mode = S_IRUSR | S_IWUSR;
	return inode;
}

void iput(struct inode *inode)
{
	if (inode && atomic_dec_and_test(&inode->i_count))
		kfree(inode);
}

void inode_set_bytes(struct inode *inode, loff_t bytes)
{
	inode->i_blocks = bytes >> 9;
	inode->i_bytes = bytes & 511;
}

/* ---------------------------------------------------------------- pseudo filesystems */

struct vfsmount *kern_mount(struct file_system_type *type)
{
	struct vfsmount *mnt = kzalloc(sizeof(*mnt), GFP_KERNEL);
	struct super_block *sb = kzalloc(sizeof(*sb), GFP_KERNEL);

	if (!mnt || !sb) {
		kfree(mnt);
		kfree(sb);
		return ERR_PTR(-ENOMEM);
	}
	sb->s_type = type;
	mnt->mnt_sb = sb;
	if (type->init_fs_context) {            /* for the dentry operations (dma-buf's) */
		struct fs_context fc = { .fs_type = type };

		if (!type->init_fs_context(&fc) && fc.fs_private)
			sb->s_d_op = ((struct pseudo_fs_context *)fc.fs_private)->dops;
		kfree(fc.fs_private);
	}
	return mnt;
}

void kern_unmount(struct vfsmount *mnt)
{
	if (!IS_ERR_OR_NULL(mnt)) {
		kfree(mnt->mnt_sb);
		kfree(mnt);
	}
}

int simple_pin_fs(struct file_system_type *type, struct vfsmount **mount, int *count)
{
	if (!*mount) {
		struct vfsmount *mnt = kern_mount(type);

		if (IS_ERR(mnt))
			return PTR_ERR(mnt);
		*mount = mnt;
	}
	++*count;
	return 0;
}

void simple_release_fs(struct vfsmount **mount, int *count)
{
	if (!--*count) {
		kern_unmount(*mount);
		*mount = NULL;
	}
}

struct pseudo_fs_context *init_pseudo(struct fs_context *fc, unsigned long magic)
{
	struct pseudo_fs_context *ctx = kzalloc(sizeof(*ctx), GFP_KERNEL);

	if (ctx) {
		ctx->magic = magic;
		fc->fs_private = ctx;
	}
	return ctx;
}

void kill_anon_super(struct super_block *sb) { }

/* ---------------------------------------------------------------- files */

/* A Linux file and its poll state. */
#define LK_POLL_QUEUES 4
struct lk_file {
	struct file f;
	void *pollq;                                /* kl_pollq, made by the first poll that waits */
	int npoll;
	struct lk_poll { wait_queue_entry_t entry; wait_queue_head_t *head; struct lk_file *lf; } poll[LK_POLL_QUEUES];
	const char *name;
};
#define lk_file(file) container_of(file, struct lk_file, f)

static struct file *lk_alloc_file(struct inode *inode, const struct file_operations *fops, unsigned int flags)
{
	struct lk_file *lf = kzalloc(sizeof(*lf), GFP_KERNEL);
	struct file *f = &lf->f;

	if (!lf)
		return ERR_PTR(-ENOMEM);
	lf->name = "[linux]";
	atomic_long_set(&f->f_count, 1);
	spin_lock_init(&f->f_lock);
	mutex_init(&f->f_pos_lock);
	f->f_flags = flags;
	f->f_mode = FMODE_READ | FMODE_WRITE | FMODE_LSEEK | FMODE_PREAD | FMODE_PWRITE;
	if ((flags & O_ACCMODE) == O_RDONLY)
		f->f_mode &= ~FMODE_WRITE;
	if ((flags & O_ACCMODE) == O_WRONLY)
		f->f_mode &= ~FMODE_READ;
	f->f_op = fops;
	f->f_inode = inode;
	f->f_mapping = inode ? inode->i_mapping : NULL;
	f->f_cred = current_cred();
	return f;
}

struct file *anon_inode_getfile(const char *name, const struct file_operations *fops, void *priv, int flags)
{
	struct file *f = lk_alloc_file(NULL, fops, flags);

	if (!IS_ERR(f)) {
		f->private_data = priv;
		lk_file(f)->name = name;
	}
	return f;
}

struct file *alloc_file_pseudo(struct inode *inode, struct vfsmount *mnt, const char *name,
			       int flags, const struct file_operations *fops)
{
	struct dentry *d = kzalloc(sizeof(*d), GFP_KERNEL);
	struct file *f;

	if (!d)
		return ERR_PTR(-ENOMEM);
	f = lk_alloc_file(inode, fops, flags);
	if (IS_ERR(f)) {
		kfree(d);
		return f;
	}
	lk_file(f)->name = name;
	spin_lock_init(&d->d_lock);
	d->d_inode = inode;
	d->d_sb = mnt->mnt_sb;
	d->d_op = mnt->mnt_sb->s_d_op;
	f->f_path.mnt = mnt;
	f->f_path.dentry = d;                   /* it and the inode go with the file */
	return f;
}

struct file *dentry_open(const struct path *path, int flags, const struct cred *creds)
{
	return ERR_PTR(-ENOSYS);
}

static void lk_file_release(struct file *f)
{
	struct lk_file *lf = lk_file(f);
	int i;

	/* The queues belong to what ->release frees. */
	for (i = 0; i < lf->npoll; i++)
		remove_wait_queue(lf->poll[i].head, &lf->poll[i].entry);
	if (f->f_op && f->f_op->release)
		f->f_op->release(f->f_inode, f);
	if (f->f_path.dentry) {
		struct dentry *d = f->f_path.dentry;

		iput(d->d_inode);
		if (d->d_op && d->d_op->d_release)
			d->d_op->d_release(d);
		kfree(d);
	}
	kl_pollq_free(lf->pollq);
	kfree(lf);
}

void fput(struct file *file)
{
	if (atomic_long_dec_and_test(&file->f_count))
		lk_file_release(file);
}

int get_unused_fd_flags(unsigned flags) { return kl_fd_reserve(!!(flags & O_CLOEXEC)); }
void put_unused_fd(unsigned int fd) { kl_fd_unreserve(fd); }
void fd_install(unsigned int fd, struct file *file) { kl_fd_install(fd, file, lk_file(file)->name, file->f_flags); }

static void lk_get_file(void *lf) { get_file((struct file *)lf); }
struct file *fget(unsigned int fd) { return kl_fd_get(fd, lk_get_file); }
struct fd fdget(unsigned int fd)
{
	struct file *f = fget(fd);

	return f ? CLONED_FD(f) : EMPTY_FD;
}

loff_t noop_llseek(struct file *file, loff_t offset, int whence) { return file->f_pos; }

loff_t default_llseek(struct file *file, loff_t offset, int whence)
{
	switch (whence) {
	case SEEK_END:
		offset += i_size_read(file_inode(file));
		break;
	case SEEK_CUR:
		offset += file->f_pos;
		break;
	}
	if (offset < 0)
		return -EINVAL;
	file->f_pos = offset;
	return offset;
}

ssize_t memory_read_from_buffer(void *to, size_t count, loff_t *ppos, const void *from, size_t available)
{
	loff_t pos = *ppos;

	if (pos < 0)
		return -EINVAL;
	if (pos >= available)
		return 0;
	if (count > available - pos)
		count = available - pos;
	memcpy(to, from + pos, count);
	*ppos = pos + count;
	return count;
}

/* ---------------------------------------------------------------- shmem */

/*
 * GEM objects of simple drivers, and what TTM swaps buffers out to: a file whose pages
 * are made on first use and live in its inode's i_pages until the file goes. Kellos does
 * not swap them, so "swapped out" only means out of VRAM.
 */
static int lk_shmem_release(struct inode *inode, struct file *f)
{
	struct address_space *m = &inode->i_data;
	unsigned long index;
	struct folio *folio;

	xa_for_each(&m->i_pages, index, folio) {
		xa_erase_irq(&m->i_pages, index);
		folio->mapping = NULL;
		folio_put(folio);
	}
	xa_destroy(&m->i_pages);
	iput(inode);
	return 0;
}
static const struct file_operations lk_shmem_fops = { .release = lk_shmem_release };
static struct super_block lk_shmem_sb;

struct file *shmem_file_setup(const char *name, loff_t size, unsigned long flags)
{
	struct inode *inode = alloc_anon_inode(&lk_shmem_sb);
	struct file *f;

	if (IS_ERR(inode))
		return ERR_CAST(inode);
	i_size_write(inode, size);
	f = lk_alloc_file(inode, &lk_shmem_fops, O_RDWR);
	if (IS_ERR(f))
		iput(inode);
	else
		lk_file(f)->name = "[shmem]";     /* `name` may not outlive the call */
	return f;
}

/* The folio at `index` (zeroed if new), with a reference for the caller. */
struct folio *shmem_read_folio_gfp(struct address_space *mapping, pgoff_t index, gfp_t gfp)
{
	struct folio *folio, *old;
	struct page *page;

	if (index >= DIV_ROUND_UP(i_size_read(mapping->host), PAGE_SIZE))
		return ERR_PTR(-EINVAL);
	xa_lock_irq(&mapping->i_pages);
	folio = xa_load(&mapping->i_pages, index);
	if (folio)
		folio_get(folio);
	xa_unlock_irq(&mapping->i_pages);
	if (folio)
		return folio;
	page = alloc_pages((gfp & __GFP_DMA32) | GFP_KERNEL | __GFP_ZERO, 0);
	if (!page)
		return ERR_PTR(-ENOMEM);
	folio = page_folio(page);
	folio->mapping = mapping;
	folio->index = index;
	__folio_mark_uptodate(folio);
	folio_get(folio);                       /* the mapping's own reference */
	old = xa_cmpxchg_irq(&mapping->i_pages, index, NULL, folio, GFP_KERNEL);
	if (old) {                              /* an error, or somebody else's page */
		folio->mapping = NULL;
		folio_put(folio);
		folio_put(folio);
		if (xa_is_err(old))
			return ERR_PTR(xa_err(old));
		return shmem_read_folio_gfp(mapping, index, gfp);
	}
	return folio;
}

struct page *shmem_read_mapping_page_gfp(struct address_space *mapping, pgoff_t index, gfp_t gfp)
{
	struct folio *folio = shmem_read_folio_gfp(mapping, index, gfp);

	return IS_ERR(folio) ? ERR_CAST(folio) : folio_page(folio, 0);
}

/* ---------------------------------------------------------------- mappings */

struct lk_vma {
	struct vm_area_struct v;
	void *kvma;                     /* kellos's VMA, valid during a hook */
};

void unmap_mapping_range(struct address_space *mapping, loff_t const holebegin, loff_t const holelen, int even_cows)
{
	kl_unmap_range(mapping, holebegin, holelen);
}

static int lk_prot_cache(pgprot_t prot)
{
	switch (pgprot_val(prot) & (_PAGE_PWT | _PAGE_PCD)) {      /* cachemode2protval, lk_mem.c */
	case _PAGE_PWT: return KL_CACHE_WC;
	case _PAGE_PCD | _PAGE_PWT: return KL_CACHE_UC;
	case _PAGE_PCD: return KL_CACHE_UC_MINUS;
	default: return KL_CACHE_WB;
	}
}

vm_fault_t vmf_insert_pfn_prot(struct vm_area_struct *vma, unsigned long addr, unsigned long pfn, pgprot_t pgprot)
{
	struct lk_vma *lv = container_of(vma, struct lk_vma, v);

	switch (kl_insert_pfn(lv->kvma, addr, pfn, lk_prot_cache(pgprot), !!(pgprot_val(pgprot) & _PAGE_RW))) {
	case 0: return VM_FAULT_NOPAGE;
	case -ENOMEM: return VM_FAULT_OOM;
	default: return VM_FAULT_SIGBUS;
	}
}

/* The driver's fault hooks read the VMA's bounds and offset, which splits change. */
static void lk_vma_refresh(struct lk_vma *lv, const struct kl_vma *kv)
{
	lv->v.vm_start = kv->start;
	lv->v.vm_end = kv->end;
	lv->v.vm_pgoff = kv->pgoff;
	lv->kvma = kv->kvma;
}

static int lk_chr_mmap(void *p, struct kl_vma *kv, void **lvma)
{
	struct file *f = p;
	struct lk_vma *lv;
	int r;

	if (!f->f_op->mmap)
		return -ENODEV;
	lv = kzalloc(sizeof(*lv), GFP_KERNEL);
	if (!lv)
		return -ENOMEM;
	lk_vma_refresh(lv, kv);
	vm_flags_init(&lv->v, kv->flags);
	lv->v.vm_page_prot = vm_get_page_prot(kv->flags);
	lv->v.vm_mm = current->mm;
	lv->v.vm_file = get_file(f);
	r = f->f_op->mmap(f, &lv->v);
	if (r) {
		fput(lv->v.vm_file);
		kfree(lv);
		return r;
	}
	kv->pgoff = lv->v.vm_pgoff;
	kv->flags = lv->v.vm_flags;
	*lvma = lv;
	return 0;
}

static void *lk_vma_open(void *p, const struct kl_vma *kv)
{
	struct lk_vma *lv = kmemdup(p, sizeof(*lv), GFP_KERNEL | __GFP_NOFAIL);

	lk_vma_refresh(lv, kv);
	get_file(lv->v.vm_file);
	if (lv->v.vm_ops && lv->v.vm_ops->open)
		lv->v.vm_ops->open(&lv->v);
	return lv;
}

static void lk_vma_close(void *p, const struct kl_vma *kv)
{
	struct lk_vma *lv = p;

	lk_vma_refresh(lv, kv);
	if (lv->v.vm_ops && lv->v.vm_ops->close)
		lv->v.vm_ops->close(&lv->v);
	fput(lv->v.vm_file);
	kfree(lv);
}

/* No FAULT_FLAG_ALLOW_RETRY: the hook waits for the buffer with the mmap lock held.
 * That cannot deadlock: kl_unmap_range() takes no mmap lock. */
static int lk_vma_fault(void *p, const struct kl_vma *kv, unsigned long addr, unsigned long pgoff, int write)
{
	struct lk_vma *lv = p;
	struct vm_fault vmf = {
		.vma = &lv->v, .address = addr, .real_address = addr, .pgoff = pgoff,
		.flags = FAULT_FLAG_USER | (write ? FAULT_FLAG_WRITE : 0),
	};
	vm_fault_t r;

	lk_vma_refresh(lv, kv);
	if (!lv->v.vm_ops || !lv->v.vm_ops->fault)
		return 1;
	r = lv->v.vm_ops->fault(&vmf);
	if (r & VM_FAULT_OOM)
		return 2;
	return r & VM_FAULT_ERROR ? 1 : 0;
}

void vma_set_file(struct vm_area_struct *vma, struct file *file)
{
	get_file(file);
	swap(vma->vm_file, file);
	if (file)
		fput(file);
}

/* ---------------------------------------------------------------- character devices */

#define LK_MAX_MAJOR 256

static struct {
	const struct file_operations *fops;
	const char *name;
} lk_chrdevs[LK_MAX_MAJOR];

struct lk_cinode {
	struct list_head node;
	dev_t devt;
	struct inode inode;
};
static LIST_HEAD(lk_cinodes);
static DEFINE_MUTEX(lk_cinodes_lock);
static struct super_block lk_dev_sb;

static struct inode *lk_chr_inode(dev_t devt)
{
	struct lk_cinode *ci;

	mutex_lock(&lk_cinodes_lock);
	list_for_each_entry(ci, &lk_cinodes, node)
		if (ci->devt == devt)
			goto out;
	ci = kzalloc(sizeof(*ci), GFP_KERNEL);
	if (ci) {
		ci->devt = devt;
		lk_inode_init(&ci->inode, &lk_dev_sb);
		ci->inode.i_rdev = devt;
		ci->inode.i_mode = S_IFCHR | 0666;
		list_add(&ci->node, &lk_cinodes);
	}
out:
	mutex_unlock(&lk_cinodes_lock);
	return ci ? &ci->inode : NULL;
}

static long lk_errno(long r)
{
	/* Kellos restarts nothing: an interrupted call fails with EINTR. */
	if (r == -ERESTARTSYS || r == -ERESTARTNOINTR || r == -ERESTARTNOHAND || r == -ERESTART_RESTARTBLOCK)
		return -EINTR;
	return r;
}

static int lk_chr_open(unsigned int major, unsigned int minor, unsigned int flags, void **lf)
{
	struct inode *inode;
	struct file *f;
	int r;

	if (major >= LK_MAX_MAJOR || !lk_chrdevs[major].fops)
		return -ENODEV;
	inode = lk_chr_inode(MKDEV(major, minor));
	if (!inode)
		return -ENOMEM;
	f = lk_alloc_file(inode, lk_chrdevs[major].fops, flags);
	if (IS_ERR(f))
		return PTR_ERR(f);
	r = f->f_op->open ? f->f_op->open(inode, f) : 0;
	if (r) {
		kfree(lk_file(f));
		return lk_errno(r);
	}
	*lf = f;
	return 0;
}

static int lk_chr_release(void *lf)
{
	fput(lf);
	return 0;
}

static void lk_set_flags(struct file *f, unsigned int flags)
{
	f->f_flags = (f->f_flags & ~O_NONBLOCK) | (flags & O_NONBLOCK);      /* fcntl(F_SETFL) */
}

static long lk_chr_ioctl(void *lf, unsigned int flags, unsigned int cmd, unsigned long arg)
{
	struct file *f = lf;

	lk_set_flags(f, flags);
	if (!f->f_op->unlocked_ioctl)
		return -ENOTTY;
	return lk_errno(f->f_op->unlocked_ioctl(f, cmd, arg));
}

static long lk_chr_read(void *lf, unsigned int flags, char *buf, unsigned long len, long long *pos)
{
	struct file *f = lf;
	loff_t p = *pos;
	long r;

	lk_set_flags(f, flags);
	if (!f->f_op->read)
		return -EINVAL;
	r = lk_errno(f->f_op->read(f, (char __user *)buf, len, &p));
	*pos = p;
	return r;
}

static long long lk_chr_llseek(void *lf, long long off, int whence)
{
	struct file *f = lf;

	return f->f_op->llseek ? f->f_op->llseek(f, off, whence) : -ESPIPE;
}

static void *lk_chr_mapping(void *lf) { return ((struct file *)lf)->f_mapping; }

static DEFINE_MUTEX(lk_poll_lock);

static int lk_poll_wake(wait_queue_entry_t *e, unsigned int mode, int sync, void *key)
{
	kl_pollq_wake(container_of(e, struct lk_poll, entry)->lf->pollq);
	return 0;               /* not a waiter: wake_up_nr's count is for others */
}

/* poll_wait() on a driver's queue: have it wake the file's kellos queue from now on. */
static void lk_poll_queue(struct file *f, wait_queue_head_t *head, poll_table *pt)
{
	struct lk_file *lf = lk_file(f);
	struct lk_poll *p;
	int i;

	for (i = 0; i < lf->npoll; i++)
		if (lf->poll[i].head == head)
			return;
	if (WARN_ON_ONCE(lf->npoll == LK_POLL_QUEUES))
		return;
	p = &lf->poll[lf->npoll++];
	p->lf = lf;
	p->head = head;
	init_waitqueue_func_entry(&p->entry, lk_poll_wake);
	add_wait_queue(head, &p->entry);
}

static unsigned int lk_chr_poll(void *lf, void *kfile, void *kpt)
{
	struct file *f = lf;
	struct lk_file *l = lk_file(f);
	poll_table pt = { ._qproc = lk_poll_queue, ._key = ~0 };
	unsigned int r;

	if (!f->f_op->poll)
		return EPOLLIN | EPOLLOUT;
	if (!kpt)
		return f->f_op->poll(f, NULL);
	mutex_lock(&lk_poll_lock);
	if (!l->pollq)
		l->pollq = kl_pollq_new();
	if (l->pollq)
		kl_pollq_wait(l->pollq, kfile, kpt);
	r = f->f_op->poll(f, l->pollq ? &pt : NULL);
	mutex_unlock(&lk_poll_lock);
	return r;
}

static const struct kl_chrdev_ops lk_chrdev_ops = {
	.open = lk_chr_open,
	.release = lk_chr_release,
	.ioctl = lk_chr_ioctl,
	.read = lk_chr_read,
	.poll = lk_chr_poll,
	.llseek = lk_chr_llseek,
	.mapping = lk_chr_mapping,
	.mmap = lk_chr_mmap,
	.vma_open = lk_vma_open,
	.vma_close = lk_vma_close,
	.vma_fault = lk_vma_fault,
};

int __register_chrdev(unsigned int major, unsigned int baseminor, unsigned int count,
		      const char *name, const struct file_operations *fops)
{
	int r;

	if (!major || major >= LK_MAX_MAJOR)
		return -EINVAL;      /* dynamic majors: nothing here asks for one */
	r = kl_register_chrdev(major, name, &lk_chrdev_ops);
	if (r)
		return r;
	lk_chrdevs[major].fops = fops;
	lk_chrdevs[major].name = name;
	return 0;
}

void __unregister_chrdev(unsigned int major, unsigned int baseminor, unsigned int count, const char *name)
{
	if (major < LK_MAX_MAJOR && lk_chrdevs[major].fops) {
		kl_unregister_chrdev(major);
		lk_chrdevs[major].fops = NULL;
	}
}

/* device_add() of a device with a devt on one of our majors: its /dev node. DRM's
 * minors are named card0, renderD128 ... and live in /dev/dri. */
void lk_fs_device_added(struct device *dev)
{
	unsigned int major = MAJOR(dev->devt);
	char path[64];

	if (!dev->devt || major >= LK_MAX_MAJOR || !lk_chrdevs[major].fops)
		return;
	snprintf(path, sizeof(path), "%s%s", major == DRM_MAJOR ? "dri/" : "", dev_name(dev));
	if (kl_devfs_create(path, major, MINOR(dev->devt), 0666))
		pr_warn("kellos: cannot create /dev/%s\n", path);
	else
		pr_info("kellos: /dev/%s (%u:%u)\n", path, major, MINOR(dev->devt));
}

void lk_fs_device_removed(struct device *dev)
{
	unsigned int major = MAJOR(dev->devt);
	char path[64];

	if (!dev->devt || major >= LK_MAX_MAJOR || !lk_chrdevs[major].fops)
		return;
	snprintf(path, sizeof(path), "%s%s", major == DRM_MAJOR ? "dri/" : "", dev_name(dev));
	kl_devfs_remove(path);
}
