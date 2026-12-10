/*
 * The kernel API for C code linked into rust-os: logging, memory, locks, sleeping,
 * time, timers, work, kernel threads, CPUs and init calls. Names and semantics follow
 * Linux where that is unambiguous; where Linux uses jiffies we take explicit units
 * (_ns/_ms in the name) instead.
 *
 * Everything prefixed rk_ is implemented in Rust (src/kc/); the rest is here or in
 * csrc/lib. Context rules are the kernel's (src/sync/mod.rs): spinlocks never sleep
 * and may be taken in IRQ handlers; anything that sleeps (mutex_lock, wait_event*,
 * msleep, kmalloc is fine anywhere) panics when called holding a spinlock or in an
 * interrupt or timer callback.
 */
#ifndef RUSTOS_KERNEL_H
#define RUSTOS_KERNEL_H

#include <rustos/types.h>
#include <string.h>

/* ---------------- logging and assertions ---------------- */

#define KERN_SOH "\001"
#define KERN_EMERG KERN_SOH "0"
#define KERN_ALERT KERN_SOH "1"
#define KERN_CRIT KERN_SOH "2"
#define KERN_ERR KERN_SOH "3"
#define KERN_WARNING KERN_SOH "4"
#define KERN_NOTICE KERN_SOH "5"
#define KERN_INFO KERN_SOH "6"
#define KERN_DEBUG KERN_SOH "7"

int vsnprintf(char *buf, size_t size, const char *fmt, va_list ap);
int snprintf(char *buf, size_t size, const char *fmt, ...) __printf(3, 4);
int vscnprintf(char *buf, size_t size, const char *fmt, va_list ap);
int scnprintf(char *buf, size_t size, const char *fmt, ...) __printf(3, 4);
int sprintf(char *buf, const char *fmt, ...) __printf(2, 3);
int vprintk(const char *fmt, va_list ap);
/* To the serial console and the kernel log (dmesg); "[name] " prefixes are the caller's. */
int printk(const char *fmt, ...) __printf(1, 2);

#ifndef pr_fmt
#define pr_fmt(fmt) fmt
#endif
#define pr_emerg(fmt, ...) printk(KERN_EMERG pr_fmt(fmt), ##__VA_ARGS__)
#define pr_err(fmt, ...) printk(KERN_ERR pr_fmt(fmt), ##__VA_ARGS__)
#define pr_warn(fmt, ...) printk(KERN_WARNING pr_fmt(fmt), ##__VA_ARGS__)
#define pr_notice(fmt, ...) printk(KERN_NOTICE pr_fmt(fmt), ##__VA_ARGS__)
#define pr_info(fmt, ...) printk(KERN_INFO pr_fmt(fmt), ##__VA_ARGS__)
#define pr_debug(fmt, ...) printk(KERN_DEBUG pr_fmt(fmt), ##__VA_ARGS__)

void panic(const char *fmt, ...) __printf(1, 2) __noreturn;
void rk_bug(const char *file, int line, const char *func) __noreturn;
void rk_warn(const char *file, int line, const char *func);
#define BUG() rk_bug(__FILE__, __LINE__, __func__)
#define BUG_ON(c) do { if (unlikely(c)) BUG(); } while (0)
#define WARN_ON(c) ({ int __c = !!(c); if (unlikely(__c)) rk_warn(__FILE__, __LINE__, __func__); unlikely(__c); })
#define WARN_ON_ONCE(c) ({ static bool __w; int __c = !!(c); if (unlikely(__c) && !__w) { __w = true; rk_warn(__FILE__, __LINE__, __func__); } unlikely(__c); })

/* ---------------- memory ---------------- */

#define GFP_KERNEL 0x0u  /* may sleep */
#define GFP_ATOMIC 0x1u  /* any context (the kernel heap never sleeps, so the same) */
#define GFP_NOWAIT GFP_ATOMIC
#define GFP_DMA32 0x4u   /* pages: below 4 GiB */
#define __GFP_ZERO 0x100u
#define __GFP_NOWARN 0x200u

/* kmalloc memory is 16-byte aligned, physically contiguous only within a page. */
void *rk_kmalloc(size_t size, gfp_t flags);
void rk_kfree(const void *p);
size_t rk_ksize(const void *p);
void *rk_krealloc(const void *p, size_t size, gfp_t flags);
static inline void *kmalloc(size_t size, gfp_t flags) { return rk_kmalloc(size, flags); }
static inline void *kzalloc(size_t size, gfp_t flags) { return rk_kmalloc(size, flags | __GFP_ZERO); }
static inline void *kmalloc_array(size_t n, size_t size, gfp_t flags) {
    size_t bytes;
    if (__builtin_mul_overflow(n, size, &bytes)) return NULL;
    return rk_kmalloc(bytes, flags);
}
static inline void *kcalloc(size_t n, size_t size, gfp_t flags) { return kmalloc_array(n, size, flags | __GFP_ZERO); }
static inline void *krealloc(const void *p, size_t size, gfp_t flags) { return rk_krealloc(p, size, flags); }
static inline void kfree(const void *p) { rk_kfree(p); }
static inline size_t ksize(const void *p) { return rk_ksize(p); }
char *kstrdup(const char *s, gfp_t flags);
void *kmemdup(const void *p, size_t n, gfp_t flags);
/* A kmalloc'd formatted string (kfree it), or NULL. */
char *kvasprintf(gfp_t flags, const char *fmt, va_list ap);
char *kasprintf(gfp_t flags, const char *fmt, ...) __printf(2, 3);

/* Virtually contiguous, page granular, zeroed (vmalloc and vzalloc are the same here). */
void *rk_vmalloc(size_t size);
void rk_vfree(const void *p);
bool rk_is_vmalloc(const void *p);
static inline void *vmalloc(size_t size) { return rk_vmalloc(size); }
static inline void *vzalloc(size_t size) { return rk_vmalloc(size); }
static inline void vfree(const void *p) { rk_vfree(p); }
static inline bool is_vmalloc_addr(const void *p) { return rk_is_vmalloc(p); }
static inline void *kvmalloc(size_t size, gfp_t flags) { return size <= 16 * PAGE_SIZE ? kmalloc(size, flags) : vmalloc(size); }
static inline void *kvzalloc(size_t size, gfp_t flags) { return kvmalloc(size, flags | __GFP_ZERO); }
static inline void kvfree(const void *p) { if (is_vmalloc_addr(p)) vfree(p); else kfree(p); }

/* 2^order physically contiguous pages; returned and freed by their direct-map address. */
unsigned long __get_free_pages(gfp_t flags, unsigned int order);
void free_pages(unsigned long addr, unsigned int order);
static inline unsigned long get_zeroed_page(gfp_t flags) { return __get_free_pages(flags | __GFP_ZERO, 0); }
static inline unsigned long __get_free_page(gfp_t flags) { return __get_free_pages(flags, 0); }
static inline void free_page(unsigned long addr) { free_pages(addr, 0); }

/* Physically contiguous pages (up to 4 MiB) ending at or below `limit` (DMA mask + 1;
 * 0 = anywhere). Physical address or 0; not zeroed. */
u64 rk_alloc_contig(u64 pages, u64 limit);
void rk_free_contig(u64 phys, u64 pages);

/* Linux's vmap: `n` RAM pages (physical addresses, caller-owned) at consecutive kernel
 * addresses, cache type RK_CACHE_* (rustos/io.h). vunmap leaves the pages alone. */
void *rk_vmap(const u64 *phys, size_t n, unsigned int cache);
void vunmap(const void *addr);

/* Linux's set_memory_uc/wc/wb by physical address: the cache type of the kernel's
 * physical-map alias of RAM pages a device accesses without snooping. Put them back
 * to WB before freeing. 0 or -EINVAL. */
int rk_set_memory_cache(u64 phys, u64 pages, unsigned int cache);

/* Linux's request_firmware: `name` relative to the firmware directory
 * (/lib/firmware, then /disk/lib/firmware). Sleeps. */
struct firmware { size_t size; const u8 *data; };
int rk_request_firmware(const char *name, u8 **data, size_t *size);
static inline int request_firmware(const struct firmware **fw, const char *name, void *device) {
    (void)device;
    struct firmware *f = (struct firmware *)rk_kmalloc(sizeof *f, 0);
    if (!f) return -ENOMEM;
    u8 *data;
    int rc = rk_request_firmware(name, &data, &f->size);
    if (rc) { kfree(f); *fw = NULL; return rc; }
    f->data = data;
    *fw = f;
    return 0;
}
static inline void release_firmware(const struct firmware *fw) {
    if (!fw) return;
    vfree(fw->data);
    kfree((void *)fw);
}
static inline unsigned int get_order(unsigned long size) {
    return size <= PAGE_SIZE ? 0 : 64 - __builtin_clzl((size - 1) >> PAGE_SHIFT);
}

/* Does [phys, phys+len) overlap RAM (as opposed to device memory or a hole)? */
bool rk_is_ram(u64 phys, u64 len);
/* Physical address of any mapped kernel address (direct map, heap, image, vmalloc). 0 if unmapped. */
phys_addr_t rk_virt_to_phys(const volatile void *p);
/* Direct-map address of RAM (or anything below the end of the physical map). */
void *rk_phys_to_virt(phys_addr_t p);
static inline phys_addr_t virt_to_phys(const volatile void *p) { return rk_virt_to_phys(p); }
static inline void *phys_to_virt(phys_addr_t p) { return rk_phys_to_virt(p); }
#define __pa(x) virt_to_phys((void *)(x))
#define __va(x) phys_to_virt((phys_addr_t)(x))

/* ---------------- atomics and barriers ---------------- */

#define barrier() __asm__ __volatile__("" ::: "memory")
#define mb() __asm__ __volatile__("mfence" ::: "memory")
#define rmb() __asm__ __volatile__("lfence" ::: "memory")
#define wmb() __asm__ __volatile__("sfence" ::: "memory")
#define smp_mb() __atomic_thread_fence(__ATOMIC_SEQ_CST)
#define smp_rmb() barrier() /* x86 doesn't reorder loads with loads or stores with stores */
#define smp_wmb() barrier()
#define READ_ONCE(x) (*(const volatile __typeof__(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile __typeof__(x) *)&(x) = (v))
#define smp_load_acquire(p) __atomic_load_n(p, __ATOMIC_ACQUIRE)
#define smp_store_release(p, v) __atomic_store_n(p, v, __ATOMIC_RELEASE)

typedef struct { int counter; } atomic_t;
typedef struct { s64 counter; } atomic64_t;
#define ATOMIC_INIT(i) { (i) }
#define __ATOMIC_OPS(T, name, CT)                                                                       \
    static inline CT name##_read(const T *v) { return __atomic_load_n(&v->counter, __ATOMIC_RELAXED); } \
    static inline void name##_set(T *v, CT i) { __atomic_store_n(&v->counter, i, __ATOMIC_RELAXED); }   \
    static inline void name##_add(CT i, T *v) { __atomic_fetch_add(&v->counter, i, __ATOMIC_SEQ_CST); } \
    static inline void name##_sub(CT i, T *v) { __atomic_fetch_sub(&v->counter, i, __ATOMIC_SEQ_CST); } \
    static inline void name##_inc(T *v) { name##_add(1, v); }                                           \
    static inline void name##_dec(T *v) { name##_sub(1, v); }                                           \
    static inline CT name##_add_return(CT i, T *v) { return __atomic_add_fetch(&v->counter, i, __ATOMIC_SEQ_CST); } \
    static inline CT name##_sub_return(CT i, T *v) { return __atomic_sub_fetch(&v->counter, i, __ATOMIC_SEQ_CST); } \
    static inline CT name##_fetch_add(CT i, T *v) { return __atomic_fetch_add(&v->counter, i, __ATOMIC_SEQ_CST); } \
    static inline CT name##_inc_return(T *v) { return name##_add_return(1, v); }                        \
    static inline CT name##_dec_return(T *v) { return name##_sub_return(1, v); }                        \
    static inline bool name##_dec_and_test(T *v) { return name##_sub_return(1, v) == 0; }               \
    static inline bool name##_inc_and_test(T *v) { return name##_add_return(1, v) == 0; }               \
    static inline CT name##_xchg(T *v, CT n) { return __atomic_exchange_n(&v->counter, n, __ATOMIC_SEQ_CST); } \
    static inline CT name##_cmpxchg(T *v, CT old, CT n) {                                               \
        __atomic_compare_exchange_n(&v->counter, &old, n, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);   \
        return old;                                                                                     \
    }
__ATOMIC_OPS(atomic_t, atomic, int)
__ATOMIC_OPS(atomic64_t, atomic64, s64)
#undef __ATOMIC_OPS
#define cmpxchg(p, old, n) ({ __typeof__(*(p)) __o = (old); __atomic_compare_exchange_n(p, &__o, n, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST); __o; })
#define xchg(p, n) __atomic_exchange_n(p, n, __ATOMIC_SEQ_CST)

static inline void set_bit(unsigned nr, volatile unsigned long *a) { __atomic_fetch_or(&a[nr / 64], 1UL << (nr % 64), __ATOMIC_SEQ_CST); }
static inline void clear_bit(unsigned nr, volatile unsigned long *a) { __atomic_fetch_and(&a[nr / 64], ~(1UL << (nr % 64)), __ATOMIC_SEQ_CST); }
static inline bool test_bit(unsigned nr, const volatile unsigned long *a) { return (a[nr / 64] >> (nr % 64)) & 1; }
static inline bool test_and_set_bit(unsigned nr, volatile unsigned long *a) { return (__atomic_fetch_or(&a[nr / 64], 1UL << (nr % 64), __ATOMIC_SEQ_CST) >> (nr % 64)) & 1; }
static inline bool test_and_clear_bit(unsigned nr, volatile unsigned long *a) { return (__atomic_fetch_and(&a[nr / 64], ~(1UL << (nr % 64)), __ATOMIC_SEQ_CST) >> (nr % 64)) & 1; }

/* Every busy-wait must call this: it also answers TLB shootdowns from other CPUs
 * (a CPU spinning with interrupts off would otherwise deadlock them). */
void rk_cpu_relax(void);
static inline void cpu_relax(void) { rk_cpu_relax(); }

/* ---------------- spinlocks ---------------- */

/* The kernel's own spinlock word (0 = free). Taking one this CPU holds panics. */
typedef struct { unsigned long owner; } spinlock_t;
#define __SPIN_LOCK_UNLOCKED(x) { 0 }
#define DEFINE_SPINLOCK(x) spinlock_t x = { 0 }
static inline void spin_lock_init(spinlock_t *l) { l->owner = 0; }
void rk_spin_lock(spinlock_t *l);
void rk_spin_unlock(spinlock_t *l);
int rk_spin_trylock(spinlock_t *l);
unsigned long rk_spin_lock_irqsave(spinlock_t *l);
void rk_spin_unlock_irqrestore(spinlock_t *l, unsigned long flags);
/* spin_lock: interrupts left alone (never for data an IRQ handler takes). */
static inline void spin_lock(spinlock_t *l) { rk_spin_lock(l); }
static inline void spin_unlock(spinlock_t *l) { rk_spin_unlock(l); }
static inline int spin_trylock(spinlock_t *l) { return rk_spin_trylock(l); }
#define spin_lock_irqsave(l, flags) do { (flags) = rk_spin_lock_irqsave(l); } while (0)
static inline void spin_unlock_irqrestore(spinlock_t *l, unsigned long flags) { rk_spin_unlock_irqrestore(l, flags); }
static inline void spin_lock_irq(spinlock_t *l) { (void)rk_spin_lock_irqsave(l); }
static inline void spin_unlock_irq(spinlock_t *l) { rk_spin_unlock_irqrestore(l, 1); }
static inline bool spin_is_locked(spinlock_t *l) { return READ_ONCE(l->owner) != 0; }

unsigned long rk_local_irq_save(void);
void rk_local_irq_restore(unsigned long flags);
#define local_irq_save(flags) do { (flags) = rk_local_irq_save(); } while (0)
#define local_irq_restore(flags) rk_local_irq_restore(flags)
bool irqs_disabled(void);
/* In a hard IRQ, softirq/timer callback, or holding a spinlock: no sleeping. */
bool in_atomic(void);
bool in_interrupt(void);
/* Panics if sleeping is not allowed here (called by everything that sleeps). */
void might_sleep(void);

/* ---------------- wait queues ---------------- */

/* Zero-initialised is a valid empty queue; the kernel object behind it is created on
 * first wait. Waking a queue nobody ever waited on does nothing. */
typedef struct { void *q; } wait_queue_head_t;
#define DECLARE_WAIT_QUEUE_HEAD(name) wait_queue_head_t name = { NULL }
static inline void init_waitqueue_head(wait_queue_head_t *wq) { wq->q = NULL; }
/* Frees the kernel object (a queue embedded in memory about to be freed). No waiters may remain. */
void rk_waitqueue_destroy(wait_queue_head_t *wq);
#define destroy_waitqueue_head(wq) rk_waitqueue_destroy(wq)
void rk_wake_up(wait_queue_head_t *wq, int all);
#define wake_up(wq) rk_wake_up(wq, 1)
#define wake_up_all(wq) rk_wake_up(wq, 1)
#define wake_up_interruptible(wq) rk_wake_up(wq, 1)
#define wake_up_interruptible_all(wq) rk_wake_up(wq, 1)
#define wake_up_one(wq) rk_wake_up(wq, 0)
bool waitqueue_active(wait_queue_head_t *wq);

/* One wait in progress (the prepare_to_wait protocol: register and mark sleeping,
 * then test the condition, so a wakeup between the test and the sleep isn't lost).
 * Layout shared with src/kc/sync.rs. */
struct rk_wait {
    u64 token;
    void *queue;
    u64 deadline_ns; /* 0: none */
    void *timer;
    u32 interruptible;
    u32 scheduler; /* 0: early boot, polling */
};
void rk_wait_begin(struct rk_wait *w, wait_queue_head_t *wq, int interruptible, u64 timeout_ns);
void rk_wait_prepare(struct rk_wait *w);
/* 0: slept (re-test), -ERESTARTSYS: signal, -ETIMEDOUT: deadline passed. */
long rk_wait_sleep(struct rk_wait *w);
void rk_wait_end(struct rk_wait *w);

#define __rk_wait_event(wq, cond, intr, timeout_ns) ({                 \
    long __ret = 0;                                                    \
    if (!(cond)) {                                                     \
        struct rk_wait __w;                                            \
        rk_wait_begin(&__w, &(wq), intr, timeout_ns);                  \
        for (;;) {                                                     \
            rk_wait_prepare(&__w);                                     \
            if (cond) break;                                           \
            __ret = rk_wait_sleep(&__w);                               \
            if (__ret) { if (cond) __ret = 0; break; }                 \
        }                                                              \
        rk_wait_end(&__w);                                             \
    }                                                                  \
    __ret; })
/* `wq` is a wait_queue_head_t lvalue (as in Linux), `cond` any expression. */
#define wait_event(wq, cond) ((void)__rk_wait_event(wq, cond, 0, 0))
/* 0, or -ERESTARTSYS if a signal arrived first. */
#define wait_event_interruptible(wq, cond) ((int)__rk_wait_event(wq, cond, 1, 0))
/* 0 (condition true), or -ETIMEDOUT. */
static inline u64 __rk_timeout(u64 ns) { return ns ? ns : 1; } /* 0 would mean "no timeout" */
#define wait_event_timeout_ns(wq, cond, ns) __rk_wait_event(wq, cond, 0, __rk_timeout(ns))
#define wait_event_timeout_ms(wq, cond, ms) wait_event_timeout_ns(wq, cond, (u64)(ms) * 1000000)
/* 0, -ERESTARTSYS or -ETIMEDOUT. */
#define wait_event_interruptible_timeout_ns(wq, cond, ns) __rk_wait_event(wq, cond, 1, __rk_timeout(ns))

/* ---------------- sleeping locks (csrc/lib/sync.c, on wait queues) ---------------- */

struct mutex { unsigned long owner; wait_queue_head_t wq; };
#define DEFINE_MUTEX(m) struct mutex m = { 0, { NULL } }
static inline void mutex_init(struct mutex *m) { m->owner = 0; init_waitqueue_head(&m->wq); }
void mutex_destroy(struct mutex *m);
void mutex_lock(struct mutex *m);
int mutex_lock_interruptible(struct mutex *m); /* 0 or -ERESTARTSYS */
int mutex_trylock(struct mutex *m);            /* 1 if taken */
void mutex_unlock(struct mutex *m);
bool mutex_is_locked(struct mutex *m);

struct semaphore { spinlock_t lock; unsigned int count; wait_queue_head_t wq; };
#define DEFINE_SEMAPHORE(s, n) struct semaphore s = { { 0 }, n, { NULL } }
static inline void sema_init(struct semaphore *s, unsigned int n) { spin_lock_init(&s->lock); s->count = n; init_waitqueue_head(&s->wq); }
void sema_destroy(struct semaphore *s);
void down(struct semaphore *s);
int down_interruptible(struct semaphore *s);
int down_trylock(struct semaphore *s);  /* 0 if taken (Linux's inverted convention) */
int down_timeout_ms(struct semaphore *s, unsigned int ms); /* 0 or -ETIMEDOUT */
void up(struct semaphore *s);

/* Reader/writer semaphore. Writer-preferring: once a writer waits, new readers queue
 * behind it. The trylocks return 1 if taken (Linux convention). */
struct rw_semaphore { spinlock_t lock; long count; unsigned int writers_waiting; wait_queue_head_t wq; };
static inline void init_rwsem(struct rw_semaphore *s) { spin_lock_init(&s->lock); s->count = 0; s->writers_waiting = 0; init_waitqueue_head(&s->wq); }
void rwsem_destroy(struct rw_semaphore *s);
/* Turn a held write lock into a read lock without letting another writer in. */
void downgrade_write(struct rw_semaphore *s);
void down_read(struct rw_semaphore *s);
int down_read_trylock(struct rw_semaphore *s);
void up_read(struct rw_semaphore *s);
void down_write(struct rw_semaphore *s);
int down_write_trylock(struct rw_semaphore *s);
void up_write(struct rw_semaphore *s);

struct completion { spinlock_t lock; unsigned int done; wait_queue_head_t wq; };
#define DECLARE_COMPLETION(c) struct completion c = { { 0 }, 0, { NULL } }
static inline void init_completion(struct completion *c) { spin_lock_init(&c->lock); c->done = 0; init_waitqueue_head(&c->wq); }
static inline void reinit_completion(struct completion *c) { WRITE_ONCE(c->done, 0); }
void destroy_completion(struct completion *c);
void complete(struct completion *c);     /* any context */
void complete_all(struct completion *c); /* any context */
bool try_wait_for_completion(struct completion *c);
bool completion_done(struct completion *c);
void wait_for_completion(struct completion *c);
int wait_for_completion_interruptible(struct completion *c);         /* 0 or -ERESTARTSYS */
long wait_for_completion_timeout_ms(struct completion *c, unsigned int ms); /* 0 or -ETIMEDOUT */

/* ---------------- time ---------------- */

#define NSEC_PER_USEC 1000ULL
#define NSEC_PER_MSEC 1000000ULL
#define NSEC_PER_SEC 1000000000ULL
#define HZ 100
u64 rk_ktime_get_ns(void);      /* monotonic, since boot */
u64 rk_ktime_get_real_ns(void); /* since 1970 */
u64 rk_jiffies(void);           /* timer ticks at HZ */
static inline u64 ktime_get_ns(void) { return rk_ktime_get_ns(); }
static inline u64 ktime_get_real_ns(void) { return rk_ktime_get_real_ns(); }
static inline u64 get_jiffies_64(void) { return rk_jiffies(); }
#define jiffies rk_jiffies()
/* Busy-waits (any context). */
void rk_ndelay(u64 ns);
static inline void ndelay(unsigned long ns) { rk_ndelay(ns); }
static inline void udelay(unsigned long us) { rk_ndelay((u64)us * 1000); }
static inline void mdelay(unsigned long ms) { rk_ndelay((u64)ms * 1000000); }
/* Busy-waits with interrupts let in when the context allows it (not atomic): for a
 * driver polling for its own interrupt from a system call (which runs with them off). */
void rk_ndelay_irqs_on(u64 ns);
/* Sleeps. */
void rk_msleep(unsigned int ms);
void rk_usleep_range(unsigned long min_us, unsigned long max_us);
static inline void msleep(unsigned int ms) { rk_msleep(ms); }
static inline void usleep_range(unsigned long min_us, unsigned long max_us) { rk_usleep_range(min_us, max_us); }
static inline void ssleep(unsigned int s) { rk_msleep(s * 1000); }

/* ---------------- timers (callbacks in softirq context: no sleeping) ---------------- */

struct timer_list {
    void *rk;
    void (*function)(struct timer_list *);
};
#define from_timer(var, t, field) container_of(t, __typeof__(*var), field)
void rk_timer_setup(struct timer_list *t, void (*fn)(struct timer_list *));
#define timer_setup(t, fn, flags) rk_timer_setup(t, fn)
/* (Re)arm for an absolute ktime_get_ns() deadline; true if it was pending. */
bool mod_timer_ns(struct timer_list *t, u64 deadline_ns);
static inline bool mod_timer_ms(struct timer_list *t, unsigned int delay_ms) { return mod_timer_ns(t, ktime_get_ns() + (u64)delay_ms * NSEC_PER_MSEC); }
bool timer_pending(const struct timer_list *t);
bool timer_delete(struct timer_list *t);      /* true if it was pending */
bool timer_delete_sync(struct timer_list *t); /* also waits for a running callback */
#define del_timer timer_delete
#define del_timer_sync timer_delete_sync
void timer_destroy(struct timer_list *t);     /* delete_sync + free */

/* ---------------- work queues (functions run in a kernel thread: may sleep) ---------------- */

struct work_struct {
    void *rk;
    void (*func)(struct work_struct *);
};
void rk_init_work(struct work_struct *w, void (*fn)(struct work_struct *));
#define INIT_WORK(w, fn) rk_init_work(w, fn)
bool schedule_work(struct work_struct *w);      /* false if already queued */
bool cancel_work_sync(struct work_struct *w);
bool work_pending(struct work_struct *w);
void flush_scheduled_work(void);
void destroy_work(struct work_struct *w);       /* cancel_sync + free */

struct delayed_work {
    struct work_struct work;
    void *rk;
};
#define to_delayed_work(w) container_of(w, struct delayed_work, work)
void rk_init_delayed_work(struct delayed_work *w, void (*fn)(struct work_struct *));
#define INIT_DELAYED_WORK(w, fn) rk_init_delayed_work(w, fn)
bool schedule_delayed_work_ms(struct delayed_work *w, unsigned int delay_ms);
bool cancel_delayed_work_sync(struct delayed_work *w);
/* Stop it without waiting for a run in progress (doesn't sleep). */
bool cancel_delayed_work(struct delayed_work *w);
void destroy_delayed_work(struct delayed_work *w);

/* ---------------- kernel threads and CPUs ---------------- */

/* A task's C view (src/kc/mm.rs): opaque here; nvidia-uvm's uvm-os.h shows its
 * Linux-like fields. The thread a kthread_* call returns is the same object as
 * `current` in it. */
struct task_struct;
struct task_struct *rk_kthread_create(int (*fn)(void *), void *data, const char *name, int cpu);
/* Started at once. ERR_PTR on failure. `cpu` < 0: any CPU. */
struct task_struct *kthread_run(int (*fn)(void *), void *data, const char *namefmt, ...) __printf(3, 4);
struct task_struct *kthread_run_on_cpu(int (*fn)(void *), void *data, int cpu, const char *namefmt, ...) __printf(4, 5);
bool kthread_should_stop(void);
/* Ask it to stop, wake it, wait for it to exit; returns fn's result. The task pointer
 * is invalid afterwards. */
int kthread_stop(struct task_struct *t);
void wake_up_process(struct task_struct *t);
pid_t task_pid_nr(struct task_struct *t);
pid_t rk_current_pid(void);
/* Give the CPU to other runnable tasks (process context). */
void schedule(void);
void cond_resched(void);
int smp_processor_id(void);
int num_online_cpus(void);
/* Run fn(info) on every online CPU with interrupts off, each from a kernel thread bound
 * to that CPU, and wait for all of them (process context: it sleeps; `wait` is ignored). */
void on_each_cpu(void (*fn)(void *), void *info, int wait);

/* ---------------- misc ---------------- */

void dump_stack(void);                         /* frame-pointer call trace to the console */
void rk_get_random_bytes(void *buf, size_t len);
static inline void get_random_bytes(void *buf, size_t len) { rk_get_random_bytes(buf, len); }
void rk_current_comm(char *buf, size_t len);   /* current process name, NUL-terminated */
bool rk_efi_booted(void);                      /* booted through UEFI */
/* The boot framebuffer (Linux's screen_info for an EFI/VESA console). */
struct rk_screen_info { u64 phys; u32 width, height, depth, pitch; u64 size; };
bool rk_screen_info(struct rk_screen_info *si); /* false: no framebuffer */
u64 rk_acpi_rsdp(void);                        /* physical address of the ACPI RSDP, or 0 */

/* ---------------- init calls ---------------- */

/* module_init(fn) runs fn once at boot (src/kc/mod.rs), after the scheduler, PCI and
 * the VFS are up, in level order then link order. A negative return is logged. */
typedef int (*initcall_t)(void);
struct rk_initcall { initcall_t fn; const char *name; long level; };
#define __rk_initcall(fn, lvl)                                                         \
    static const struct rk_initcall __initcall_##fn __used __attribute__((retain))     \
        __attribute__((section("kc_initcalls"), aligned(8))) = { fn, #fn, lvl }
#define core_initcall(fn) __rk_initcall(fn, 1)
#define subsys_initcall(fn) __rk_initcall(fn, 4)
#define device_initcall(fn) __rk_initcall(fn, 6)
#define late_initcall(fn) __rk_initcall(fn, 7)
#define module_init(fn) device_initcall(fn)
#define module_exit(fn) /* built in: never unloaded */
#define __init
#define __exit
#define MODULE_LICENSE(x)
#define MODULE_AUTHOR(x)
#define MODULE_DESCRIPTION(x)
#define EXPORT_SYMBOL(x)
#define EXPORT_SYMBOL_GPL(x)

#endif
