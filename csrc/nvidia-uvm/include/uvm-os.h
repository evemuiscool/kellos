/*
 * rust-os: the Linux kernel API as nvidia-uvm uses it. Every <linux/...h> and <asm/...h>
 * header that UVM includes is a one-line file including this one, so this is the whole of
 * "Linux" UVM sees. It is written for UVM only: what UVM does not use is left out.
 *
 * Built on the kernel C API (csrc/include/rustos); rk_* functions are Rust (src/kc/),
 * the out-of-line rest is in csrc/nvidia-uvm/uvm-os.c.
 *
 * No Linux kernel config option is defined, so UVM's HMM, ATS/SVA, mmu-notifier,
 * NUMA, P2P-DMA and device-private/coherent memory paths are compiled out
 * (UVM_IS_CONFIG_HMM() and friends are 0). The conftest results UVM tests are in
 * the conftest directory next to this file.
 */
#ifndef RUSTOS_UVM_OS_H
#define RUSTOS_UVM_OS_H

#include <rustos/kernel.h>
#include <rustos/io.h>
#include <rustos/pci.h>
#include <rustos/fs.h>


/* ---------------- compiler and basic helpers ---------------- */

#define __read_mostly
#define __must_check __attribute__((warn_unused_result))
#define __always_unused __attribute__((unused))
#define fallthrough __attribute__((__fallthrough__))
#define noinline __attribute__((noinline))
#define __stringify_1(x) #x
#define __stringify(x) __stringify_1(x)
#define THIS_MODULE ((void *)0)
#define ____cacheline_aligned __attribute__((aligned(64)))
#define ____cacheline_aligned_in_smp ____cacheline_aligned
#define __cacheline_aligned ____cacheline_aligned
#define no_printk(fmt, ...) ({ if (0) printk(fmt, ##__VA_ARGS__); 0; })
static inline const char *kbasename(const char *path) { const char *t = __builtin_strrchr(path, '/'); return t ? t + 1 : path; }
#define KBUILD_MODNAME "nvidia-uvm"
#define IS_ENABLED(option) 0
#define U8_MAX ((u8)~0U)
#define U16_MAX ((u16)~0U)
#define U32_MAX ((u32)~0U)
#define U64_MAX ((u64)~0ULL)
#define S64_MAX ((s64)(U64_MAX >> 1))
#define BITS_PER_LONG 64
#define BITS_PER_BYTE 8
#define BITS_TO_LONGS(n) DIV_ROUND_UP(n, BITS_PER_LONG)
#define BIT_MASK(nr) (1UL << ((nr) % BITS_PER_LONG))
#define BIT_WORD(nr) ((nr) / BITS_PER_LONG)
#define DECLARE_BITMAP(name, bits) unsigned long name[BITS_TO_LONGS(bits)]
#define round_up(x, y) ((((x) - 1) | ((__typeof__(x))((y) - 1))) + 1)
#define round_down(x, y) ((x) & ~((__typeof__(x))((y) - 1)))
#define roundup(x, y) ({ __typeof__(y) __y = (y); (((x) + (__y - 1)) / __y) * __y; })
#define rounddown(x, y) ({ __typeof__(x) __x = (x); __x - (__x % (y)); })
#define ALIGN_DOWN(x, a) round_down(x, a)
#define PTR_ALIGN(p, a) ((__typeof__(p))ALIGN((unsigned long)(p), (a)))
#define max3(a, b, c) max(max(a, b), c)
#define min3(a, b, c) min(min(a, b), c)
typedef unsigned long ulong;
typedef unsigned int uint;
#define __same_type(a, b) __builtin_types_compatible_p(__typeof__(a), __typeof__(b))
#define BUILD_BUG_ON_NOT_POWER_OF_2(n) BUILD_BUG_ON((n) == 0 || (((n) & ((n) - 1)) != 0))
#define BUILD_BUG_ON_ZERO(e) ((int)(sizeof(struct { int:(-!!(e)); })))
#define PAGE_ALIGNED(addr) IS_ALIGNED((unsigned long)(addr), PAGE_SIZE)
#define swap(a, b) do { __typeof__(a) __tmp = (a); (a) = (b); (b) = __tmp; } while (0)
#define do_div(n, base) ({ u32 __base = (base); u32 __rem = (u64)(n) % __base; (n) = (u64)(n) / __base; __rem; })
#define offset_in_page(p) ((unsigned long)(p) & ~PAGE_MASK)
#define PFN_DOWN(x) ((x) >> PAGE_SHIFT)
#define PFN_UP(x) (((x) + PAGE_SIZE - 1) >> PAGE_SHIFT)
#define PFN_PHYS(x) ((phys_addr_t)(x) << PAGE_SHIFT)
#define PHYS_PFN(x) ((unsigned long)((x) >> PAGE_SHIFT))
#define SZ_4K 0x1000
#define SZ_64K 0x10000
#define SZ_2M 0x200000
#define SZ_1G 0x40000000
#define UL(x) (x##UL)
#define ULL(x) (x##ULL)
#define TASK_COMM_LEN 16
#define NUMA_NO_NODE (-1)
#define MAX_NUMNODES 1
#define NR_CPUS 64
#define ENOTBLK 15
#define ENODATA 61
#define EBADFD 77
#define EADDRNOTAVAIL 99
#define ENOMSG 42
#define EHWPOISON 133
#define EOVERFLOW 75
#define EBADR 53
#define ENOLINK 67
#define EPROTO 71
#define ENOKEY 126
#define ETXTBSY 26
#define EADDRINUSE 98
#define ENOTCONN 107

typedef unsigned long pgoff_t;
typedef u64 resource_size_t;
typedef unsigned int fmode_t;
typedef unsigned short umode_t;
typedef int vm_fault_t;
typedef s64 ktime_t;

/* ---------------- printk ---------------- */

#define pr_cont(fmt, ...) printk(fmt, ##__VA_ARGS__)
#define pr_devel(fmt, ...) do { } while (0)
#define printk_ratelimited(fmt, ...) printk(fmt, ##__VA_ARGS__)
#define pr_info_ratelimited(fmt, ...) pr_info(fmt, ##__VA_ARGS__)
#define pr_err_ratelimited(fmt, ...) pr_err(fmt, ##__VA_ARGS__)
#define WARN(c, fmt, ...) ({ int __c = !!(c); if (unlikely(__c)) { printk(KERN_WARNING fmt, ##__VA_ARGS__); rk_warn(__FILE__, __LINE__, __func__); } unlikely(__c); })
#define WARN_ONCE(c, fmt, ...) WARN(c, fmt, ##__VA_ARGS__)

/* Rate limiting: UVM uses it for log lines only; allow `burst` per `interval` jiffies. */
struct ratelimit_state { spinlock_t lock; int interval, burst, printed; unsigned long begin; };
#define DEFAULT_RATELIMIT_INTERVAL (5 * HZ)
#define DEFAULT_RATELIMIT_BURST 10
#define DEFINE_RATELIMIT_STATE(name, i, b) struct ratelimit_state name = { { 0 }, i, b, 0, 0 }
int ___ratelimit(struct ratelimit_state *rs, const char *func);
#define __ratelimit(rs) ___ratelimit(rs, __func__)

/* ---------------- atomics, bits, maths ---------------- */

typedef atomic64_t atomic_long_t;
#define atomic_long_read atomic64_read
#define atomic_long_set atomic64_set
#define atomic_long_add atomic64_add
#define atomic_long_sub atomic64_sub
#define atomic_long_inc atomic64_inc
#define atomic_long_dec atomic64_dec
#define atomic_long_cmpxchg atomic64_cmpxchg
#define atomic_long_read_acquire atomic64_read_acquire
#define atomic_long_set_release atomic64_set_release
#define atomic_long_add_return atomic64_add_return
#define __UVM_ATOMIC_EXTRA(T, name, CT)                                                                   \
    static inline CT name##_read_acquire(const T *v) { return __atomic_load_n(&v->counter, __ATOMIC_ACQUIRE); } \
    static inline void name##_set_release(T *v, CT i) { __atomic_store_n(&v->counter, i, __ATOMIC_RELEASE); }  \
    static inline CT name##_dec_if_positive(T *v) {                                                       \
        CT c = name##_read(v);                                                                            \
        while (c > 0 && !__atomic_compare_exchange_n(&v->counter, &c, c - 1, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)) { } \
        return c - 1;                                                                                     \
    }                                                                                                     \
    static inline bool name##_add_unless(T *v, CT a, CT u) {                                              \
        CT c = name##_read(v);                                                                            \
        do { if (c == u) return false; } while (!__atomic_compare_exchange_n(&v->counter, &c, c + a, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)); \
        return true;                                                                                      \
    }
__UVM_ATOMIC_EXTRA(atomic_t, atomic, int)
__UVM_ATOMIC_EXTRA(atomic64_t, atomic64, s64)
#define atomic_inc_not_zero(v) atomic_add_unless(v, 1, 0)
#define smp_mb__before_atomic() smp_mb()
#define smp_mb__after_atomic() smp_mb()
#define smp_read_barrier_depends() do { } while (0)
#define dma_rmb() rmb()
#define dma_wmb() wmb()
#define cmpxchg64(p, o, n) cmpxchg(p, o, n)
#define try_cmpxchg(p, po, n) __atomic_compare_exchange_n(p, po, n, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)

static inline void __set_bit(unsigned long nr, volatile unsigned long *a) { a[BIT_WORD(nr)] |= BIT_MASK(nr); }
static inline void __clear_bit(unsigned long nr, volatile unsigned long *a) { a[BIT_WORD(nr)] &= ~BIT_MASK(nr); }
static inline void change_bit(unsigned long nr, volatile unsigned long *a) { __atomic_fetch_xor(&a[BIT_WORD(nr)], BIT_MASK(nr), __ATOMIC_SEQ_CST); }
static inline bool __test_and_set_bit(unsigned long nr, volatile unsigned long *a) { bool o = (a[BIT_WORD(nr)] & BIT_MASK(nr)) != 0; a[BIT_WORD(nr)] |= BIT_MASK(nr); return o; }
static inline bool __test_and_clear_bit(unsigned long nr, volatile unsigned long *a) { bool o = (a[BIT_WORD(nr)] & BIT_MASK(nr)) != 0; a[BIT_WORD(nr)] &= ~BIT_MASK(nr); return o; }
static inline void clear_bit_unlock(unsigned long nr, volatile unsigned long *a) { smp_mb(); clear_bit(nr, a); }
static inline bool test_and_set_bit_lock(unsigned long nr, volatile unsigned long *a) { return test_and_set_bit(nr, a); }

static inline unsigned int hweight8(unsigned int w) { return __builtin_popcount(w & 0xff); }
static inline unsigned int hweight16(unsigned int w) { return __builtin_popcount(w & 0xffff); }
static inline unsigned int hweight32(unsigned int w) { return __builtin_popcount(w); }
static inline unsigned long hweight64(u64 w) { return __builtin_popcountll(w); }
static inline unsigned long hweight_long(unsigned long w) { return __builtin_popcountl(w); }
static inline unsigned long __ffs(unsigned long w) { return __builtin_ctzl(w); }
static inline unsigned long __fls(unsigned long w) { return 63 - __builtin_clzl(w); }
static inline unsigned long ffz(unsigned long w) { return __builtin_ctzl(~w); }
static inline int ffs(int x) { return __builtin_ffs(x); }
static inline int fls(unsigned int x) { return x ? 32 - __builtin_clz(x) : 0; }
static inline int fls64(u64 x) { return x ? 64 - __builtin_clzll(x) : 0; }
static inline int fls_long(unsigned long x) { return fls64(x); }
static inline int __ilog2_u64(u64 n) { return fls64(n) - 1; }
/* Constant expressions for constant arguments (UVM sizes bit-fields with them). */
#define ilog2(n) (__builtin_constant_p(n) ? ((n) < 2 ? 0 : 63 - __builtin_clzll(n)) : __ilog2_u64((u64)(n)))
static inline bool is_power_of_2(unsigned long n) { return n != 0 && (n & (n - 1)) == 0; }
static inline unsigned long roundup_pow_of_two(unsigned long n) { return n <= 1 ? 1 : 1UL << fls_long(n - 1); }
static inline unsigned long rounddown_pow_of_two(unsigned long n) { return 1UL << (fls_long(n) - 1); }
#define order_base_2(n) ((n) > 1 ? ilog2((n) - 1) + 1 : 0)
static inline u64 div_u64(u64 a, u32 b) { return a / b; }
static inline s64 div_s64(s64 a, s32 b) { return a / b; }
static inline u64 div64_u64(u64 a, u64 b) { return a / b; }
static inline u64 div_u64_rem(u64 a, u32 b, u32 *rem) { *rem = a % b; return a / b; }

/* Bitmaps (out of line in uvm-os.c). */
unsigned long _find_next_bit(const unsigned long *a, unsigned long size, unsigned long start, unsigned long invert);
unsigned long find_last_bit(const unsigned long *a, unsigned long size);
static inline unsigned long find_next_bit(const unsigned long *a, unsigned long size, unsigned long off) { return _find_next_bit(a, size, off, 0); }
static inline unsigned long find_next_zero_bit(const unsigned long *a, unsigned long size, unsigned long off) { return _find_next_bit(a, size, off, ~0UL); }
static inline unsigned long find_first_bit(const unsigned long *a, unsigned long size) { return find_next_bit(a, size, 0); }
static inline unsigned long find_first_zero_bit(const unsigned long *a, unsigned long size) { return find_next_zero_bit(a, size, 0); }
#define for_each_set_bit(bit, addr, size) \
    for ((bit) = find_first_bit((addr), (size)); (bit) < (size); (bit) = find_next_bit((addr), (size), (bit) + 1))
#define for_each_set_bit_from(bit, addr, size) \
    for ((bit) = find_next_bit((addr), (size), (bit)); (bit) < (size); (bit) = find_next_bit((addr), (size), (bit) + 1))
#define for_each_clear_bit(bit, addr, size) \
    for ((bit) = find_first_zero_bit((addr), (size)); (bit) < (size); (bit) = find_next_zero_bit((addr), (size), (bit) + 1))
#define for_each_clear_bit_from(bit, addr, size) \
    for ((bit) = find_next_zero_bit((addr), (size), (bit)); (bit) < (size); (bit) = find_next_zero_bit((addr), (size), (bit) + 1))

#define BITMAP_FIRST_WORD_MASK(start) (~0UL << ((start) & (BITS_PER_LONG - 1)))
#define BITMAP_LAST_WORD_MASK(nbits) (~0UL >> (-(nbits) & (BITS_PER_LONG - 1)))
static inline void bitmap_zero(unsigned long *d, unsigned int n) { memset(d, 0, BITS_TO_LONGS(n) * sizeof(long)); }
static inline void bitmap_fill(unsigned long *d, unsigned int n) { memset(d, 0xff, BITS_TO_LONGS(n) * sizeof(long)); }
static inline void bitmap_copy(unsigned long *d, const unsigned long *s, unsigned int n) { memcpy(d, s, BITS_TO_LONGS(n) * sizeof(long)); }
bool bitmap_and(unsigned long *d, const unsigned long *a, const unsigned long *b, unsigned int n);
void bitmap_or(unsigned long *d, const unsigned long *a, const unsigned long *b, unsigned int n);
void bitmap_xor(unsigned long *d, const unsigned long *a, const unsigned long *b, unsigned int n);
bool bitmap_andnot(unsigned long *d, const unsigned long *a, const unsigned long *b, unsigned int n);
void bitmap_complement(unsigned long *d, const unsigned long *s, unsigned int n);
bool bitmap_equal(const unsigned long *a, const unsigned long *b, unsigned int n);
bool bitmap_intersects(const unsigned long *a, const unsigned long *b, unsigned int n);
bool bitmap_subset(const unsigned long *a, const unsigned long *b, unsigned int n);
bool bitmap_empty(const unsigned long *a, unsigned int n);
bool bitmap_full(const unsigned long *a, unsigned int n);
unsigned int bitmap_weight(const unsigned long *a, unsigned int n);
void bitmap_set(unsigned long *a, unsigned int start, unsigned int len);
void bitmap_clear(unsigned long *a, unsigned int start, unsigned int len);
void bitmap_shift_right(unsigned long *d, const unsigned long *s, unsigned int shift, unsigned int n);
void bitmap_shift_left(unsigned long *d, const unsigned long *s, unsigned int shift, unsigned int n);

/* Bob Jenkins' lookup3 hash, as Linux's jhash.h. */
#define JHASH_INITVAL 0xdeadbeef
static inline u32 rol32(u32 w, unsigned int s) { return (w << (s & 31)) | (w >> ((-s) & 31)); }
#define __jhash_mix(a, b, c) { \
    a -= c; a ^= rol32(c, 4); c += b; b -= a; b ^= rol32(a, 6); a += c; \
    c -= b; c ^= rol32(b, 8); b += a; a -= c; a ^= rol32(c, 16); c += b; \
    b -= a; b ^= rol32(a, 19); a += c; c -= b; c ^= rol32(b, 4); b += a; }
#define __jhash_final(a, b, c) { \
    c ^= b; c -= rol32(b, 14); a ^= c; a -= rol32(c, 11); b ^= a; b -= rol32(a, 25); \
    c ^= b; c -= rol32(b, 16); a ^= c; a -= rol32(c, 4); b ^= a; b -= rol32(a, 14); \
    c ^= b; c -= rol32(b, 24); }
static inline u32 jhash(const void *key, u32 length, u32 initval) {
    u32 a, b, c; const u8 *k = (const u8 *)key;
    a = b = c = JHASH_INITVAL + length + initval;
    while (length > 12) {
        u32 x[3]; memcpy(x, k, 12);
        a += x[0]; b += x[1]; c += x[2];
        __jhash_mix(a, b, c);
        length -= 12; k += 12;
    }
    switch (length) {
    case 12: c += (u32)k[11] << 24; fallthrough;
    case 11: c += (u32)k[10] << 16; fallthrough;
    case 10: c += (u32)k[9] << 8; fallthrough;
    case 9: c += k[8]; fallthrough;
    case 8: b += (u32)k[7] << 24; fallthrough;
    case 7: b += (u32)k[6] << 16; fallthrough;
    case 6: b += (u32)k[5] << 8; fallthrough;
    case 5: b += k[4]; fallthrough;
    case 4: a += (u32)k[3] << 24; fallthrough;
    case 3: a += (u32)k[2] << 16; fallthrough;
    case 2: a += (u32)k[1] << 8; fallthrough;
    case 1: a += k[0]; __jhash_final(a, b, c); break;
    case 0: break;
    }
    return c;
}
static inline u32 __jhash_nwords(u32 a, u32 b, u32 c, u32 initval) {
    a += initval; b += initval; c += initval;
    __jhash_final(a, b, c);
    return c;
}
static inline u32 jhash_2words(u32 a, u32 b, u32 initval) { return __jhash_nwords(a, b, 0, initval + JHASH_INITVAL + (2 << 2)); }
static inline u32 jhash_1word(u32 a, u32 initval) { return __jhash_nwords(a, 0, 0, initval + JHASH_INITVAL + (1 << 2)); }

void sort(void *base, size_t num, size_t size, int (*cmp)(const void *, const void *), void (*swap)(void *, void *, int));
static inline u32 get_random_u32(void) { u32 v; get_random_bytes(&v, sizeof v); return v; }
static inline u64 get_random_u64(void) { u64 v; get_random_bytes(&v, sizeof v); return v; }

/* ---------------- lists ---------------- */

struct list_head { struct list_head *next, *prev; };
struct hlist_head { struct hlist_node *first; };
struct hlist_node { struct hlist_node *next, **pprev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) { WRITE_ONCE(l->next, l); l->prev = l; }
static inline void __list_add(struct list_head *n, struct list_head *prev, struct list_head *next) {
    next->prev = n; n->next = next; n->prev = prev; WRITE_ONCE(prev->next, n);
}
static inline void list_add(struct list_head *n, struct list_head *h) { __list_add(n, h, h->next); }
static inline void list_add_tail(struct list_head *n, struct list_head *h) { __list_add(n, h->prev, h); }
static inline void __list_del(struct list_head *prev, struct list_head *next) { next->prev = prev; WRITE_ONCE(prev->next, next); }
#define LIST_POISON1 ((struct list_head *)0xdead000000000100UL)
#define LIST_POISON2 ((struct list_head *)0xdead000000000122UL)
static inline void __list_del_entry(struct list_head *e) { __list_del(e->prev, e->next); }
static inline void list_del(struct list_head *e) { __list_del_entry(e); e->next = LIST_POISON1; e->prev = LIST_POISON2; }
static inline void list_del_init(struct list_head *e) { __list_del_entry(e); INIT_LIST_HEAD(e); }
static inline void list_replace(struct list_head *old, struct list_head *n) {
    n->next = old->next; n->next->prev = n; n->prev = old->prev; n->prev->next = n;
}
static inline void list_replace_init(struct list_head *old, struct list_head *n) { list_replace(old, n); INIT_LIST_HEAD(old); }
static inline void list_move(struct list_head *e, struct list_head *h) { __list_del_entry(e); list_add(e, h); }
static inline void list_move_tail(struct list_head *e, struct list_head *h) { __list_del_entry(e); list_add_tail(e, h); }
static inline bool list_is_first(const struct list_head *e, const struct list_head *h) { return e->prev == h; }
static inline bool list_is_last(const struct list_head *e, const struct list_head *h) { return e->next == h; }
static inline bool list_is_head(const struct list_head *e, const struct list_head *h) { return e == h; }
static inline bool list_empty(const struct list_head *h) { return READ_ONCE(h->next) == h; }
static inline bool list_empty_careful(const struct list_head *h) { return h->next == h && h->prev == h; }
static inline bool list_is_singular(const struct list_head *h) { return !list_empty(h) && h->next == h->prev; }
static inline void __list_splice(const struct list_head *l, struct list_head *prev, struct list_head *next) {
    struct list_head *first = l->next, *last = l->prev;
    first->prev = prev; prev->next = first; last->next = next; next->prev = last;
}
static inline void list_splice(const struct list_head *l, struct list_head *h) { if (!list_empty(l)) __list_splice(l, h, h->next); }
static inline void list_splice_tail(struct list_head *l, struct list_head *h) { if (!list_empty(l)) __list_splice(l, h->prev, h); }
static inline void list_splice_init(struct list_head *l, struct list_head *h) { if (!list_empty(l)) { __list_splice(l, h, h->next); INIT_LIST_HEAD(l); } }
static inline void list_splice_tail_init(struct list_head *l, struct list_head *h) { if (!list_empty(l)) { __list_splice(l, h->prev, h); INIT_LIST_HEAD(l); } }
static inline void __list_cut_position(struct list_head *list, struct list_head *head, struct list_head *entry) {
    struct list_head *new_first = entry->next;
    list->next = head->next; list->next->prev = list; list->prev = entry; entry->next = list;
    head->next = new_first; new_first->prev = head;
}
static inline void list_cut_position(struct list_head *list, struct list_head *head, struct list_head *entry) {
    if (list_empty(head)) return;
    if (list_is_singular(head) && head->next != entry && head != entry) return;
    if (entry == head) INIT_LIST_HEAD(list); else __list_cut_position(list, head, entry);
}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_last_entry(ptr, type, member) list_entry((ptr)->prev, type, member)
#define list_first_entry_or_null(ptr, type, member) ({ struct list_head *__h = (ptr); struct list_head *__p = READ_ONCE(__h->next); __p != __h ? list_entry(__p, type, member) : NULL; })
#define list_next_entry(pos, member) list_entry((pos)->member.next, __typeof__(*(pos)), member)
#define list_prev_entry(pos, member) list_entry((pos)->member.prev, __typeof__(*(pos)), member)
#define list_entry_is_head(pos, head, member) (&(pos)->member == (head))
#define list_for_each(pos, head) for (pos = (head)->next; pos != (head); pos = pos->next)
#define list_for_each_safe(pos, n, head) for (pos = (head)->next, n = pos->next; pos != (head); pos = n, n = pos->next)
#define list_for_each_entry(pos, head, member) \
    for (pos = list_first_entry(head, __typeof__(*pos), member); !list_entry_is_head(pos, head, member); pos = list_next_entry(pos, member))
#define list_for_each_entry_reverse(pos, head, member) \
    for (pos = list_last_entry(head, __typeof__(*pos), member); !list_entry_is_head(pos, head, member); pos = list_prev_entry(pos, member))
#define list_for_each_entry_continue(pos, head, member) \
    for (pos = list_next_entry(pos, member); !list_entry_is_head(pos, head, member); pos = list_next_entry(pos, member))
#define list_for_each_entry_from(pos, head, member) \
    for (; !list_entry_is_head(pos, head, member); pos = list_next_entry(pos, member))
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = list_first_entry(head, __typeof__(*pos), member), n = list_next_entry(pos, member); \
         !list_entry_is_head(pos, head, member); pos = n, n = list_next_entry(n, member))
#define list_for_each_entry_safe_reverse(pos, n, head, member) \
    for (pos = list_last_entry(head, __typeof__(*pos), member), n = list_prev_entry(pos, member); \
         !list_entry_is_head(pos, head, member); pos = n, n = list_prev_entry(n, member))
#define list_for_each_entry_safe_from(pos, n, head, member) \
    for (n = list_next_entry(pos, member); !list_entry_is_head(pos, head, member); pos = n, n = list_next_entry(n, member))
#define list_for_each_entry_safe_continue(pos, n, head, member) \
    for (pos = list_next_entry(pos, member), n = list_next_entry(pos, member); \
         !list_entry_is_head(pos, head, member); pos = n, n = list_next_entry(n, member))
#define list_prepare_entry(pos, head, member) ((pos) ? : list_entry(head, __typeof__(*pos), member))
static inline size_t list_count_nodes(struct list_head *h) { size_t n = 0; struct list_head *p; list_for_each(p, h) n++; return n; }

/* ---------------- red-black trees (uvm-os.c) ---------------- */

struct rb_node { unsigned long __rb_parent_color; struct rb_node *rb_right, *rb_left; } __aligned(sizeof(long));
struct rb_root { struct rb_node *rb_node; };
struct rb_root_cached { struct rb_root rb_root; struct rb_node *rb_leftmost; };
#define RB_ROOT (struct rb_root) { NULL }
#define rb_parent(r) ((struct rb_node *)((r)->__rb_parent_color & ~3))
#define rb_entry(ptr, type, member) container_of(ptr, type, member)
#define rb_entry_safe(ptr, type, member) ({ __typeof__(ptr) ____ptr = (ptr); ____ptr ? rb_entry(____ptr, type, member) : NULL; })
#define RB_EMPTY_ROOT(root) (READ_ONCE((root)->rb_node) == NULL)
#define RB_EMPTY_NODE(node) ((node)->__rb_parent_color == (unsigned long)(node))
#define RB_CLEAR_NODE(node) ((node)->__rb_parent_color = (unsigned long)(node))
static inline void rb_link_node(struct rb_node *node, struct rb_node *parent, struct rb_node **rb_link) {
    node->__rb_parent_color = (unsigned long)parent;
    node->rb_left = node->rb_right = NULL;
    *rb_link = node;
}
void rb_insert_color(struct rb_node *node, struct rb_root *root);
void rb_erase(struct rb_node *node, struct rb_root *root);
struct rb_node *rb_next(const struct rb_node *node);
struct rb_node *rb_prev(const struct rb_node *node);
struct rb_node *rb_first(const struct rb_root *root);
struct rb_node *rb_last(const struct rb_root *root);

/* ---------------- radix tree (uvm-os.c): an index -> pointer map ---------------- */

struct radix_tree_root { struct rb_root rb; gfp_t gfp; };
#define RADIX_TREE_INIT(name, mask) { { NULL }, (mask) }
#define INIT_RADIX_TREE(root, mask) do { (root)->rb.rb_node = NULL; (root)->gfp = (mask); } while (0)
int radix_tree_insert(struct radix_tree_root *root, unsigned long index, void *item);
void *radix_tree_lookup(const struct radix_tree_root *root, unsigned long index);
void *radix_tree_delete(struct radix_tree_root *root, unsigned long index);
static inline bool radix_tree_empty(const struct radix_tree_root *root) { return root->rb.rb_node == NULL; }
/* Iteration: one slot at a time (`slot` points into the tree; *slot is the item). */
struct radix_tree_iter { unsigned long index, next_index; bool done; };
void **rk_radix_tree_next(const struct radix_tree_root *root, struct radix_tree_iter *iter, unsigned long start);
#define radix_tree_for_each_slot(slot, root, iter, start) \
    for ((iter)->next_index = (start), (iter)->done = false; ((slot) = rk_radix_tree_next(root, iter, (iter)->next_index)) != NULL; )
#define radix_tree_deref_slot(slot) (*(slot))

/* ---------------- CPUs and NUMA (one node) ---------------- */

struct cpumask { DECLARE_BITMAP(bits, NR_CPUS); };
typedef struct cpumask cpumask_t;
typedef struct cpumask cpumask_var_t[1];
#define cpumask_bits(m) ((m)->bits)
#define nr_cpu_ids ((unsigned int)NR_CPUS)
int rk_num_possible_cpus(void);
#define num_possible_cpus() rk_num_possible_cpus()
#define num_present_cpus() rk_num_possible_cpus()
const struct cpumask *rk_cpu_possible_mask(void);
#define cpu_possible_mask rk_cpu_possible_mask()
#define cpu_online_mask rk_cpu_possible_mask()
static inline void cpumask_set_cpu(unsigned int cpu, struct cpumask *m) { set_bit(cpu, m->bits); }
static inline void cpumask_clear_cpu(unsigned int cpu, struct cpumask *m) { clear_bit(cpu, m->bits); }
static inline bool cpumask_test_cpu(int cpu, const struct cpumask *m) { return test_bit(cpu, m->bits); }
static inline void cpumask_clear(struct cpumask *m) { bitmap_zero(m->bits, NR_CPUS); }
static inline void cpumask_copy(struct cpumask *d, const struct cpumask *s) { bitmap_copy(d->bits, s->bits, NR_CPUS); }
static inline bool cpumask_empty(const struct cpumask *m) { return bitmap_empty(m->bits, NR_CPUS); }
static inline unsigned int cpumask_weight(const struct cpumask *m) { return bitmap_weight(m->bits, NR_CPUS); }
static inline bool cpumask_subset(const struct cpumask *a, const struct cpumask *b) { return bitmap_subset(a->bits, b->bits, NR_CPUS); }
static inline unsigned int cpumask_first(const struct cpumask *m) { return find_first_bit(m->bits, NR_CPUS); }
static inline unsigned int cpumask_next(int n, const struct cpumask *m) { return find_next_bit(m->bits, NR_CPUS, n + 1); }
#define for_each_cpu(cpu, mask) for ((cpu) = -1; ((cpu) = cpumask_next((cpu), (mask))) < nr_cpu_ids; )
#define for_each_possible_cpu(cpu) for_each_cpu(cpu, cpu_possible_mask)
#define for_each_online_cpu(cpu) for_each_cpu(cpu, cpu_online_mask)
static inline bool zalloc_cpumask_var(cpumask_var_t *m, gfp_t f) { cpumask_clear(*m); return true; }
static inline bool alloc_cpumask_var(cpumask_var_t *m, gfp_t f) { return true; }
static inline void free_cpumask_var(cpumask_var_t m) { }
static inline int get_cpu(void) { return smp_processor_id(); }
static inline void put_cpu(void) { }
#define raw_smp_processor_id() smp_processor_id()
#define preempt_disable() barrier()
#define preempt_enable() barrier()
#define preempt_count() (in_atomic() ? 1 : 0)

/* NUMA: one node (0) with all memory and CPUs. */
typedef struct { DECLARE_BITMAP(bits, MAX_NUMNODES); } nodemask_t;
#define NODE_MASK_NONE ((nodemask_t) { { 0 } })
#define NODE_MASK_ALL ((nodemask_t) { { 1 } })
#define nodes_clear(m) bitmap_zero((m).bits, MAX_NUMNODES)
#define node_set(n, m) __set_bit(n, (m).bits)
#define node_clear(n, m) __clear_bit(n, (m).bits)
#define node_isset(n, m) test_bit(n, (m).bits)
#define node_test_and_set(n, m) __test_and_set_bit(n, (m).bits)
#define nodes_empty(m) bitmap_empty((m).bits, MAX_NUMNODES)
#define nodes_weight(m) bitmap_weight((m).bits, MAX_NUMNODES)
#define __nodes_weight(m, n) bitmap_weight((m)->bits, n)
#define first_node(m) ((int)find_first_bit((m).bits, MAX_NUMNODES))
#define next_node(n, m) ((int)find_next_bit((m).bits, MAX_NUMNODES, (n) + 1))
#define for_each_node_mask(node, mask) for ((node) = first_node(mask); (node) < MAX_NUMNODES; (node) = next_node((node), (mask)))
#define nr_node_ids 1
#define num_possible_nodes() 1
static inline unsigned long node_start_pfn(int nid) { return 0; }
static inline unsigned long node_end_pfn(int nid) { extern unsigned long rk_max_pfn(void); return rk_max_pfn() + 1; }
#define num_online_nodes() 1
#define node_possible_map NODE_MASK_ALL
#define node_online_map NODE_MASK_ALL
#define for_each_node(n) for ((n) = 0; (n) < 1; (n)++)
#define for_each_online_node(n) for_each_node(n)
#define for_each_node_state(n, s) for_each_node(n)
#define node_online(n) ((n) == 0)
#define node_possible(n) ((n) == 0)
#define node_state(n, s) ((n) == 0)
#define N_MEMORY 0
#define N_CPU 1
#define N_ONLINE 2
#define N_POSSIBLE 3
static inline int numa_node_id(void) { return 0; }
static inline int numa_mem_id(void) { return 0; }
static inline int cpu_to_node(int cpu) { return 0; }
static inline int page_to_nid(const struct page *p) { return 0; }
static inline int node_distance(int a, int b) { return a == b ? 10 : 20; }
#define cpumask_of_node(n) cpu_possible_mask
static inline int dev_to_node(struct device *d) { return NUMA_NO_NODE; }

/* Per-CPU variables: arrays indexed by CPU. */
#define DEFINE_PER_CPU(type, name) __typeof__(type) name[NR_CPUS]
#define DECLARE_PER_CPU(type, name) extern __typeof__(type) name[NR_CPUS]
#define per_cpu(var, cpu) ((var)[cpu])
#define per_cpu_ptr(var, cpu) (&(var)[cpu])
#define this_cpu_ptr(var) (&(var)[smp_processor_id()])
#define get_cpu_var(var) ((var)[smp_processor_id()])
#define put_cpu_var(var) do { } while (0)

/* ---------------- time ---------------- */

/* Timer ticks since boot (HZ per second): the kernel's tick counter itself, as in Linux
 * a variable (NVIDIA's headers use `jiffies` as a local variable name too). */
#undef jiffies
extern volatile unsigned long jiffies;

struct timespec64 { s64 tv_sec; long tv_nsec; };
#define NSEC_PER_MSEC_L 1000000L
#define USEC_PER_SEC 1000000L
#define MSEC_PER_SEC 1000L
#define USEC_PER_MSEC 1000L
u64 ktime_get_ns(void);
u64 ktime_get_real_ns(void);
static inline struct timespec64 ns_to_timespec64(s64 ns) { return (struct timespec64){ ns / (s64)NSEC_PER_SEC, ns % (s64)NSEC_PER_SEC }; }
static inline s64 timespec64_to_ns(const struct timespec64 *t) { return t->tv_sec * (s64)NSEC_PER_SEC + t->tv_nsec; }
static inline void ktime_get_raw_ts64(struct timespec64 *t) { *t = ns_to_timespec64(ktime_get_ns()); }
static inline void ktime_get_ts64(struct timespec64 *t) { *t = ns_to_timespec64(ktime_get_ns()); }
static inline void ktime_get_real_ts64(struct timespec64 *t) { *t = ns_to_timespec64(ktime_get_real_ns()); }
static inline struct timespec64 timespec64_add(struct timespec64 a, struct timespec64 b) { return ns_to_timespec64(timespec64_to_ns(&a) + timespec64_to_ns(&b)); }
static inline struct timespec64 timespec64_sub(struct timespec64 a, struct timespec64 b) { return ns_to_timespec64(timespec64_to_ns(&a) - timespec64_to_ns(&b)); }
static inline int timespec64_compare(const struct timespec64 *a, const struct timespec64 *b) { s64 d = timespec64_to_ns(a) - timespec64_to_ns(b); return d < 0 ? -1 : d > 0; }
static inline ktime_t ktime_get(void) { return ktime_get_ns(); }
static inline ktime_t ktime_get_raw(void) { return ktime_get_ns(); }
static inline u64 ktime_get_raw_ns(void) { return ktime_get_ns(); }
static inline s64 ktime_to_ns(ktime_t t) { return t; }
static inline s64 ktime_to_us(ktime_t t) { return t / 1000; }
static inline ktime_t ktime_sub(ktime_t a, ktime_t b) { return a - b; }
static inline ktime_t ktime_add_ns(ktime_t a, u64 b) { return a + b; }
static inline unsigned long msecs_to_jiffies(unsigned int m) { return DIV_ROUND_UP((u64)m * HZ, 1000); }
static inline unsigned long usecs_to_jiffies(unsigned int u) { return DIV_ROUND_UP((u64)u * HZ, 1000000); }
static inline unsigned long nsecs_to_jiffies(u64 n) { return DIV_ROUND_UP(n * HZ, NSEC_PER_SEC); }
static inline unsigned int jiffies_to_msecs(unsigned long j) { return j * (1000 / HZ); }
static inline unsigned int jiffies_to_usecs(unsigned long j) { return j * (1000000 / HZ); }
#define time_after(a, b) ((long)((b) - (a)) < 0)
#define time_before(a, b) time_after(b, a)
#define time_after_eq(a, b) ((long)((a) - (b)) >= 0)
#define time_before_eq(a, b) time_after_eq(b, a)
#define MAX_JIFFY_OFFSET ((LONG_MAX >> 1) - 1)

/* ---------------- tasks ---------------- */

/* What UVM reads of a task: rk_current() is the calling task's C view, kept by the
 * kernel for the task's lifetime. mm is its address space (NULL in a kernel thread),
 * pid the thread id, tgid the process id. */
#define PF_EXITING 0x00000004
#define PF_KTHREAD 0x00200000
#define PF_MEMALLOC 0x00000800
#define PF_MEMALLOC_NOIO 0x00080000
struct mm_struct;
/* The C view of a task (also what kthread_create returns): kept by the kernel for the
 * task's lifetime and refreshed by rk_current(). stack is NULL (kernel stacks are not
 * vmalloc'd, which is all UVM asks about them). */
struct task_struct {
    struct mm_struct *mm;
    pid_t pid, tgid;
    unsigned int flags;
    char comm[TASK_COMM_LEN];
    void *stack;
    void *rk;
};
_Static_assert(sizeof(struct task_struct) == 56 && __builtin_offsetof(struct task_struct, rk) == 48, "src/kc/mm.rs CTaskStruct");
struct task_struct *rk_current(void);
#define current rk_current()
#define get_current() rk_current()
#define THREAD_SIZE (64 * 1024)
#define TASK_RUNNING 0
#define TASK_INTERRUPTIBLE 1
#define TASK_UNINTERRUPTIBLE 2
#define TASK_KILLABLE TASK_UNINTERRUPTIBLE
bool rk_signal_pending(void);
bool rk_fatal_signal_pending(void);
static inline bool signal_pending(struct task_struct *t) { return rk_signal_pending(); }
static inline bool fatal_signal_pending(struct task_struct *t) { return rk_fatal_signal_pending(); }
static inline pid_t task_pid_vnr(struct task_struct *t) { return t->pid; }
static inline pid_t task_tgid_nr(struct task_struct *t) { return t->tgid; }
static inline pid_t task_tgid_vnr(struct task_struct *t) { return t->tgid; }
static inline pid_t task_pid_nr_ns(struct task_struct *t, int type, void *ns) { return t->pid; }
#define TASK_SIZE ((1UL << 47) - 0x1000)  /* end of user space: must equal process.rs USER_END */
#define KSTK_EIP(t) 0UL  /* the user instruction pointer: not tracked */
#define get_task_comm(buf, t) ({ memcpy(buf, (t)->comm, TASK_COMM_LEN); buf; })
static inline unsigned int memalloc_noreclaim_save(void) { return 0; }
static inline void memalloc_noreclaim_restore(unsigned int f) { }
static inline unsigned int memalloc_nofs_save(void) { return 0; }
static inline void memalloc_nofs_restore(unsigned int f) { }
/* Sleep (process context) for `timeout` jiffies after set_current_state: UVM only uses
 * it as a plain sleep. */
static inline void set_current_state(int s) { }
static inline void __set_current_state(int s) { }
static inline long schedule_timeout(long timeout) { msleep(jiffies_to_msecs(timeout)); return 0; }
static inline long schedule_timeout_interruptible(long t) { return schedule_timeout(t); }
static inline long schedule_timeout_uninterruptible(long t) { return schedule_timeout(t); }
static inline bool in_irq(void) { return in_interrupt(); }
static inline bool in_hardirq(void) { return in_interrupt(); }
static inline bool in_task(void) { return !in_interrupt(); }
bool rk_in_atomic(void);
#define might_sleep_if(c) do { if (c) might_sleep(); } while (0)
#define lockdep_assert_held(l) do { } while (0)
#define lockdep_assert_held_write(l) do { } while (0)
#define lockdep_assert_held_read(l) do { } while (0)
#define mutex_lock_nested(m, sub) mutex_lock(m)
#define down_read_nested(s, sub) down_read(s)
#define down_write_nested(s, sub) down_write(s)
#define SINGLE_DEPTH_NESTING 1
static inline bool rwsem_is_locked(struct rw_semaphore *s) { return READ_ONCE(s->count) != 0; }
static inline int down_read_killable(struct rw_semaphore *s) { down_read(s); return 0; }
static inline int down_read_interruptible(struct rw_semaphore *s) { down_read(s); return 0; }
#define DECLARE_RWSEM(name) struct rw_semaphore name = { { 0 }, 0, 0, { NULL } }
#define rcu_read_lock() do { } while (0)
#define rcu_read_unlock() do { } while (0)
#define synchronize_rcu() do { } while (0)

/* Kernel threads. */
struct task_struct *kthread_create_on_node(int (*fn)(void *), void *data, int node, const char *namefmt, ...) __printf(4, 5);
#define kthread_create(fn, data, namefmt, ...) kthread_create_on_node(fn, data, NUMA_NO_NODE, namefmt, ##__VA_ARGS__)
int set_cpus_allowed_ptr(struct task_struct *t, const struct cpumask *m);

/* ---------------- wait queues, completions, work ---------------- */

typedef struct { int dummy; } wait_queue_entry_t;
#define DECLARE_COMPLETION_ONSTACK(name) struct completion name; init_completion(&name)
#define wait_event_interruptible_timeout(wq, cond, timeout) ({                         \
    long __r = wait_event_interruptible_timeout_ns(wq, cond, (u64)jiffies_to_msecs(timeout) * NSEC_PER_MSEC); \
    __r == -ETIMEDOUT ? 0 : __r < 0 ? __r : 1; })
#define wait_event_timeout(wq, cond, timeout) ({                                       \
    long __r = wait_event_timeout_ns(wq, cond, (u64)jiffies_to_msecs(timeout) * NSEC_PER_MSEC); \
    __r == -ETIMEDOUT ? 0 : 1; })
#define wait_event_killable(wq, cond) ({ wait_event(wq, cond); 0; })
static inline unsigned long wait_for_completion_timeout(struct completion *c, unsigned long timeout) {
    return wait_for_completion_timeout_ms(c, jiffies_to_msecs(timeout)) == 0 ? 1 : 0;
}

/* Bit locks and waits (hashed wait queues, uvm-os.c). */
int wait_on_bit_lock(unsigned long *word, int bit, unsigned int mode);
void wake_up_bit(void *word, int bit);

/* Reader-writer spinlocks: here plain spinlocks (readers exclude each other too). */
typedef struct { spinlock_t l; } rwlock_t;
#define rwlock_init(x) spin_lock_init(&(x)->l)
#define read_lock(x) spin_lock(&(x)->l)
#define read_unlock(x) spin_unlock(&(x)->l)
#define write_lock(x) spin_lock(&(x)->l)
#define write_unlock(x) spin_unlock(&(x)->l)
#define read_lock_irqsave(x, f) spin_lock_irqsave(&(x)->l, f)
#define read_unlock_irqrestore(x, f) spin_unlock_irqrestore(&(x)->l, f)
#define write_lock_irqsave(x, f) spin_lock_irqsave(&(x)->l, f)
#define write_unlock_irqrestore(x, f) spin_unlock_irqrestore(&(x)->l, f)

struct workqueue_struct;
#define system_wq ((struct workqueue_struct *)0)
#define system_unbound_wq ((struct workqueue_struct *)0)
static inline bool queue_work(struct workqueue_struct *wq, struct work_struct *w) { return schedule_work(w); }
static inline bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *w, unsigned long delay) {
    return schedule_delayed_work_ms(w, jiffies_to_msecs(delay));
}
static inline bool schedule_delayed_work(struct delayed_work *w, unsigned long delay) { return queue_delayed_work(system_wq, w, delay); }

/* Linux's jiffies timers in UVM: mod_timer() takes an absolute jiffies value. */
static inline int mod_timer(struct timer_list *t, unsigned long expires) {
    long d = (long)(expires - jiffies);
    return mod_timer_ns(t, ktime_get_ns() + (d > 0 ? (u64)d * (NSEC_PER_SEC / HZ) : 0));
}

/* ---------------- memory ---------------- */

#define __GFP_NOMEMALLOC 0
#define __GFP_ACCOUNT 0
#define __GFP_NORETRY 0
#define __GFP_RETRY_MAYFAIL 0
#define __GFP_THISNODE 0
/* One object: put_page of its first page frees it all (src/kc/mm.rs). */
#define __GFP_COMP 0x4000u
#define __GFP_MOVABLE 0
#define __GFP_HIGHMEM 0
#define __GFP_RECLAIM 0
#define __GFP_DIRECT_RECLAIM 0
#define __GFP_KSWAPD_RECLAIM 0
#define __GFP_NOFAIL 0
#define __GFP_HARDWALL 0
#define GFP_HIGHUSER 0
#define GFP_HIGHUSER_MOVABLE 0
#define GFP_NOIO GFP_KERNEL
#define GFP_NOFS GFP_KERNEL
#define GFP_USER GFP_KERNEL
#define __GFP_DMA32 GFP_DMA32
#define gfpflags_allow_blocking(f) (((f) & GFP_ATOMIC) == 0)

static inline void *kmalloc_node(size_t size, gfp_t f, int node) { return kmalloc(size, f); }
static inline void *kzalloc_node(size_t size, gfp_t f, int node) { return kzalloc(size, f); }
static inline void *kvmalloc_node(size_t size, gfp_t f, int node) { return kvmalloc(size, f); }
static inline void *vmalloc_node(size_t size, int node) { return vmalloc(size); }
static inline void *vzalloc_node(size_t size, int node) { return vzalloc(size); }
static inline void *__vmalloc(size_t size, gfp_t f) { return vmalloc(size); }
static inline void kfree_sensitive(const void *p) { if (p) memset((void *)p, 0, ksize(p)); kfree(p); }
#define ZERO_SIZE_PTR ((void *)16)
#define ZERO_OR_NULL_PTR(x) ((unsigned long)(x) <= (unsigned long)ZERO_SIZE_PTR)
/* A direct-map (lowmem) address, as opposed to vmalloc/ioremap ones. */
bool rk_virt_addr_valid(const void *p);
#define virt_addr_valid(p) rk_virt_addr_valid((const void *)(p))
/* NVIDIA's NvU64 is unsigned long long; our u64 is unsigned long. */
#define dma_alloc_coherent(d, s, h, g) (dma_alloc_coherent)(d, s, (dma_addr_t *)(h), g)

/* Slab caches: kmalloc with a fixed size (and a zeroing variant). */
struct kmem_cache { size_t size; char name[32]; };
#define SLAB_HWCACHE_ALIGN 0
#define SLAB_ACCOUNT 0
struct kmem_cache *kmem_cache_create(const char *name, unsigned int size, unsigned int align, unsigned long flags, void (*ctor)(void *));
void kmem_cache_destroy(struct kmem_cache *c);
static inline void *kmem_cache_alloc(struct kmem_cache *c, gfp_t f) { return kmalloc(c->size, f); }
static inline void *kmem_cache_zalloc(struct kmem_cache *c, gfp_t f) { return kzalloc(c->size, f); }
static inline void *kmem_cache_alloc_node(struct kmem_cache *c, gfp_t f, int node) { return kmalloc(c->size, f); }
static inline void kmem_cache_free(struct kmem_cache *c, void *p) { kfree(p); }

/* struct page: the kernel's per-frame metadata (src/page.rs, 40 bytes), in one array
 * indexed by page frame number (Linux's vmemmap). Only the reference count and flags
 * are UVM's business; it never touches the fields itself. */
struct page {
    unsigned int _refcount;
    unsigned int flags;
    unsigned int _mapcount;
    unsigned int _pincount;
    unsigned long mapping;
    unsigned long index;
    unsigned int lru_prev, lru_next;
};
_Static_assert(sizeof(struct page) == 40, "struct page must match src/page.rs");
extern struct page *rk_vmemmap;
#define page_to_pfn(p) ((unsigned long)((p) - rk_vmemmap))
#define pfn_to_page(pfn) (rk_vmemmap + (pfn))
static inline phys_addr_t page_to_phys(const struct page *p) { return (phys_addr_t)page_to_pfn(p) << PAGE_SHIFT; }
static inline void *page_address(const struct page *p) { return phys_to_virt(page_to_phys(p)); }
static inline void *lowmem_page_address(const struct page *p) { return page_address(p); }
#define virt_to_page(addr) pfn_to_page(virt_to_phys((void *)(addr)) >> PAGE_SHIFT)
#define phys_to_page(pa) pfn_to_page((pa) >> PAGE_SHIFT)
bool rk_pfn_valid(unsigned long pfn);
#define pfn_valid(pfn) rk_pfn_valid(pfn)
struct page *vmalloc_to_page(const void *addr);
static inline void *kmap(struct page *p) { return page_address(p); }
static inline void kunmap(struct page *p) { }
static inline void *kmap_atomic(struct page *p) { return page_address(p); }
static inline void kunmap_atomic(void *addr) { }
static inline void *kmap_local_page(struct page *p) { return page_address(p); }
static inline void kunmap_local(void *addr) { }
static inline void clear_highpage(struct page *p) { memset(page_address(p), 0, PAGE_SIZE); }
static inline void memzero_page(struct page *p, unsigned int off, unsigned int len) { memset((char *)page_address(p) + off, 0, len); }
static inline void copy_highpage(struct page *to, struct page *from) { memcpy(page_address(to), page_address(from), PAGE_SIZE); }

/* 2^order contiguous frames, refcount 1 (GFP_DMA32: below 4 GiB, __GFP_ZERO: zeroed). */
struct page *alloc_pages(gfp_t gfp, unsigned int order);
#define alloc_page(gfp) alloc_pages(gfp, 0)
#define alloc_pages_node(node, gfp, order) alloc_pages(gfp, order)
#define __alloc_pages_node(node, gfp, order) alloc_pages(gfp, order)
void __free_pages(struct page *p, unsigned int order);
#define __free_page(p) __free_pages(p, 0)
void get_page(struct page *p);
void put_page(struct page *p);
static inline int page_count(const struct page *p) { return __atomic_load_n(&p->_refcount, __ATOMIC_ACQUIRE); }
static inline int page_ref_count(const struct page *p) { return page_count(p); }
static inline void set_page_count(struct page *p, int v) { __atomic_store_n(&p->_refcount, v, __ATOMIC_RELEASE); }
static inline void init_page_count(struct page *p) { set_page_count(p, 1); }
static inline int page_mapcount(const struct page *p) { return __atomic_load_n(&p->_mapcount, __ATOMIC_ACQUIRE); }
void lock_page(struct page *p);
void unlock_page(struct page *p);
int trylock_page(struct page *p);
bool set_page_dirty(struct page *p);
#define set_page_dirty_lock(p) set_page_dirty(p)
static inline bool PageHighMem(const struct page *p) { return false; }
static inline bool PageCompound(const struct page *p) { return false; }
static inline bool PageHuge(const struct page *p) { return false; }
static inline bool PageTransHuge(const struct page *p) { return false; }
static inline bool is_zone_device_page(const struct page *p) { return false; }
static inline bool is_device_private_page(const struct page *p) { return false; }
static inline bool is_device_coherent_page(const struct page *p) { return false; }
static inline struct page *compound_head(struct page *p) { return p; }
static inline unsigned int compound_order(struct page *p) { return 0; }
/* Pinned user pages (FOLL_LONGTERM pins in the kernel). */
#define FOLL_WRITE 0x01
#define FOLL_FORCE 0x10
#define FOLL_LONGTERM 0x10000
#define FOLL_NOWAIT 0x20
long pin_user_pages(unsigned long start, unsigned long nr_pages, unsigned int gup_flags, struct page **pages);
long pin_user_pages_remote(struct mm_struct *mm, unsigned long start, unsigned long nr_pages, unsigned int gup_flags, struct page **pages, int *locked);
long get_user_pages_remote(struct mm_struct *mm, unsigned long start, unsigned long nr_pages, unsigned int gup_flags, struct page **pages, int *locked);
long get_user_pages(unsigned long start, unsigned long nr_pages, unsigned int gup_flags, struct page **pages);
void unpin_user_page(struct page *p);
void unpin_user_pages(struct page **pages, unsigned long n);
void unpin_user_pages_dirty_lock(struct page **pages, unsigned long n, bool dirty);

/* Device memory that is not RAM (struct dev_pagemap): UVM's HMM/P2P only, compiled out. */
struct dev_pagemap;
static inline struct dev_pagemap *page_pgmap(const struct page *p) { return NULL; }
static inline struct dev_pagemap *get_dev_pagemap(unsigned long pfn, struct dev_pagemap *pgmap) { return NULL; }
static inline void put_dev_pagemap(struct dev_pagemap *pgmap) { }

/* Memory cgroups: none. */
struct mem_cgroup;

/* ---------------- address spaces, VMAs, faults ---------------- */

/* Linux's mm_struct, for C: the process's address space (an Mm in src/mm). It lives
 * while mm_users or mm_count references exist (mmget/mmgrab). mmap_lock is the Mm's
 * VMA lock (src/mm `Mm::vm`), which is exclusive: readers and writers alike take it. */
struct mm_struct {
    void *rk;                     /* the kernel's Mm */
    atomic_t mm_users, mm_count;
    struct rw_semaphore mmap_lock; /* unused: see mmap_read_lock */
    unsigned long flags;
};
_Static_assert(sizeof(struct mm_struct) == 56, "src/kc/mm.rs CMm");
void rk_mmap_lock(struct mm_struct *mm);
int rk_mmap_trylock(struct mm_struct *mm);
void rk_mmap_unlock(struct mm_struct *mm);
bool rk_mmap_locked(struct mm_struct *mm);
static inline void mmap_read_lock(struct mm_struct *mm) { rk_mmap_lock(mm); }
static inline int mmap_read_trylock(struct mm_struct *mm) { return rk_mmap_trylock(mm); }
static inline void mmap_read_unlock(struct mm_struct *mm) { rk_mmap_unlock(mm); }
static inline void mmap_write_lock(struct mm_struct *mm) { rk_mmap_lock(mm); }
static inline void mmap_write_unlock(struct mm_struct *mm) { rk_mmap_unlock(mm); }
static inline int mmap_read_lock_killable(struct mm_struct *mm) { rk_mmap_lock(mm); return 0; }
void mmget(struct mm_struct *mm);
bool mmget_not_zero(struct mm_struct *mm);
void mmput(struct mm_struct *mm);
void mmgrab(struct mm_struct *mm);
void mmdrop(struct mm_struct *mm);
#define mmput_async(mm) mmput(mm)

/* Linux's address_space as UVM uses it: a key for unmap_mapping_range. A file's
 * f_mapping names the VMAs mapping that file. */
struct address_space { void *rk; unsigned long flags; struct inode *host; const struct address_space_operations *a_ops; };
static inline void address_space_init_once(struct address_space *m) { memset(m, 0, sizeof *m); }
/* Unmap file range [holebegin, holebegin+holelen) (bytes, page granular; 0 = to the
 * end) from every VMA of every process that maps a file whose f_mapping is `m`. */
void unmap_mapping_range(struct address_space *m, loff_t holebegin, loff_t holelen, int even_cows);

struct vm_area_struct *find_vma(struct mm_struct *mm, unsigned long addr);
struct vm_area_struct *find_vma_intersection(struct mm_struct *mm, unsigned long start, unsigned long end);
struct vm_area_struct *vma_lookup(struct mm_struct *mm, unsigned long addr);
static inline unsigned long vma_pages(struct vm_area_struct *vma) { return (vma->vm_end - vma->vm_start) >> PAGE_SHIFT; }
static inline bool vma_is_anonymous(struct vm_area_struct *vma) { return vma->vm_ops == NULL && vma->vm_file == NULL; }
static inline bool is_vm_hugetlb_page(struct vm_area_struct *vma) { return false; }
static inline void vm_flags_set(struct vm_area_struct *vma, unsigned long f) { vma->vm_flags |= f; }
static inline void vm_flags_clear(struct vm_area_struct *vma, unsigned long f) { vma->vm_flags &= ~f; }
static inline void nv_vm_flags_set(struct vm_area_struct *vma, unsigned long f) { vm_flags_set(vma, f); }
static inline void nv_vm_flags_clear(struct vm_area_struct *vma, unsigned long f) { vm_flags_clear(vma, f); }
static inline pgprot_t vm_get_page_prot(unsigned long vm_flags) { return (pgprot_t){ (vm_flags & VM_WRITE) ? RK_PGPROT_WRITE : 0 }; }
/* Map RAM page `p` at `addr` of `vma` (mmap lock held), taking a page reference. */
int vm_insert_page(struct vm_area_struct *vma, unsigned long addr, struct page *p);
#define VM_MIXEDMAP 0x10000000UL
#define VM_WIPEONFORK 0x02000000UL
#define VM_HUGEPAGE 0x20000000UL
#define VM_NOHUGEPAGE 0x40000000UL
#define VM_LOCKED 0x2000UL
#define VM_GROWSDOWN 0x100UL
#define VM_SEQ_READ 0x8000UL
#define VM_RAND_READ 0x10000UL
#define PAGE_KERNEL ((pgprot_t){ 0 })
#define VM_MAP 0x4
/* vmap of struct pages (cache type from prot: PAGE_KERNEL = write-back). */
void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot);
#define pgprot_decrypted(p) (p)
#define pgprot_val(p) ((p).cache)
#define __pgprot(x) ((pgprot_t){ (x) })

#define FAULT_FLAG_WRITE 0x01
#define FAULT_FLAG_ALLOW_RETRY 0x04
#define FAULT_FLAG_REMOTE 0x80
#define VM_FAULT_OOM 0x000001
#define VM_FAULT_SIGBUS 0x000002
#define VM_FAULT_MAJOR 0x000004
#define VM_FAULT_NOPAGE 0x000100
#define VM_FAULT_LOCKED 0x000200
#define VM_FAULT_RETRY 0x000400
#define VM_FAULT_ERROR (VM_FAULT_OOM | VM_FAULT_SIGBUS)
static inline int vm_fault_to_errno(vm_fault_t f, int foll_flags) {
    return (f & VM_FAULT_OOM) ? -ENOMEM : (f & VM_FAULT_SIGBUS) ? -EFAULT : 0;
}
vm_fault_t handle_mm_fault(struct vm_area_struct *vma, unsigned long address, unsigned int flags, void *regs);

/* ---------------- DMA ---------------- */

static inline dma_addr_t dma_map_page(struct device *d, struct page *p, size_t off, size_t size, enum dma_data_direction dir) {
    return page_to_phys(p) + off;
}
static inline void dma_unmap_page(struct device *d, dma_addr_t a, size_t size, enum dma_data_direction dir) { }
static inline phys_addr_t dma_to_phys(struct device *d, dma_addr_t a) { return a; }
static inline dma_addr_t phys_to_dma(struct device *d, phys_addr_t p) { return p; }
static inline bool dma_capable(struct device *d, dma_addr_t a, size_t size, bool is_ram) { return true; }

/* Scatter-gather lists: plain arrays (no chaining), bus address = physical. */
struct scatterlist {
    unsigned long page_link;  /* struct page *, bit 1 = last */
    unsigned int offset, length;
    dma_addr_t dma_address;
    unsigned int dma_length;
};
struct sg_table { struct scatterlist *sgl; unsigned int nents, orig_nents; };
#define SG_END 0x2UL
static inline struct page *sg_page(struct scatterlist *sg) { return (struct page *)(sg->page_link & ~3UL); }
static inline bool sg_is_last(struct scatterlist *sg) { return sg->page_link & SG_END; }
static inline void sg_mark_end(struct scatterlist *sg) { sg->page_link |= SG_END; }
static inline void sg_set_page(struct scatterlist *sg, struct page *p, unsigned int len, unsigned int off) {
    sg->page_link = (unsigned long)p | (sg->page_link & SG_END); sg->offset = off; sg->length = len;
}
static inline struct scatterlist *sg_next(struct scatterlist *sg) { return sg_is_last(sg) ? NULL : sg + 1; }
#define sg_dma_address(sg) ((sg)->dma_address)
#define sg_dma_len(sg) ((sg)->dma_length)
#define for_each_sg(sglist, sg, nr, i) for ((i) = 0, (sg) = (sglist); (i) < (nr); (i)++, (sg) = sg_next(sg))
#define for_each_sgtable_sg(sgt, sg, i) for_each_sg((sgt)->sgl, sg, (sgt)->orig_nents, i)
int sg_alloc_table(struct sg_table *t, unsigned int nents, gfp_t gfp);
void sg_free_table(struct sg_table *t);
int dma_map_sg(struct device *d, struct scatterlist *sg, int nents, enum dma_data_direction dir);
static inline void dma_unmap_sg(struct device *d, struct scatterlist *sg, int nents, enum dma_data_direction dir) { }
static inline int dma_map_sgtable(struct device *d, struct sg_table *t, enum dma_data_direction dir, unsigned long attrs) {
    int n = dma_map_sg(d, t->sgl, t->orig_nents, dir);
    if (n <= 0) return -EINVAL;
    t->nents = n;
    return 0;
}
static inline void dma_unmap_sgtable(struct device *d, struct sg_table *t, enum dma_data_direction dir, unsigned long attrs) { }
/* Page-by-page iteration over DMA addresses. */
struct sg_page_iter { struct scatterlist *sg; unsigned int sg_pgoffset, __nents; int __pg_advance; };
struct sg_dma_page_iter { struct sg_page_iter base; };
void __sg_page_iter_start(struct sg_page_iter *piter, struct scatterlist *sglist, unsigned int nents, unsigned long pgoffset);
bool __sg_page_iter_dma_next(struct sg_dma_page_iter *dma_iter);
static inline dma_addr_t sg_page_iter_dma_address(struct sg_dma_page_iter *it) {
    return sg_dma_address(it->base.sg) + ((dma_addr_t)it->base.sg_pgoffset << PAGE_SHIFT);
}
#define for_each_sg_dma_page(sglist, dma_iter, dma_nents, pgoffset) \
    for (__sg_page_iter_start(&(dma_iter)->base, sglist, dma_nents, pgoffset); __sg_page_iter_dma_next(dma_iter);)
#define for_each_sgtable_dma_page(sgt, dma_iter, pgoffset) for_each_sg_dma_page((sgt)->sgl, dma_iter, (sgt)->nents, pgoffset)

/* ---------------- files, procfs, character devices ---------------- */

/* Linux-shaped file operations, as UVM writes them (fs.h has rust-os's own: cdev_add
 * in uvm-os.c bridges the two). */
#define file_operations linux_file_operations
struct inode;
struct linux_file_operations {
    void *owner;
    loff_t (*llseek)(struct file *, loff_t, int);
    ssize_t (*read)(struct file *, char __user *, size_t, loff_t *);
    ssize_t (*write)(struct file *, const char __user *, size_t, loff_t *);
    __poll_t (*poll)(struct file *, poll_table *);
    long (*unlocked_ioctl)(struct file *, unsigned int, unsigned long);
    long (*compat_ioctl)(struct file *, unsigned int, unsigned long);
    int (*mmap)(struct file *, struct vm_area_struct *);
    int (*open)(struct inode *, struct file *);
    int (*release)(struct inode *, struct file *);
};
struct address_space_operations;
struct inode { unsigned int i_rdev; struct address_space *i_mapping; };
struct cdev { const struct file_operations *ops; void *owner; unsigned int dev, count; };
typedef unsigned int dev_t;
#define MINORBITS 20
#define MAJOR(dev) ((unsigned int)((dev) >> MINORBITS))
#define MINOR(dev) ((unsigned int)((dev) & ((1U << MINORBITS) - 1)))
#define MKDEV(ma, mi) (((ma) << MINORBITS) | (mi))
static inline void cdev_init(struct cdev *c, const struct file_operations *fops) { c->ops = fops; }
int cdev_add(struct cdev *c, dev_t dev, unsigned int count);
void cdev_del(struct cdev *c);
int alloc_chrdev_region(dev_t *dev, unsigned int baseminor, unsigned int count, const char *name);
void unregister_chrdev_region(dev_t dev, unsigned int count);
static inline loff_t noop_llseek(struct file *f, loff_t off, int whence) { return f ? 0 : off; }

/* procfs (uvm-os.c): UVM's /proc/driver/nvidia-uvm tree. Entries are kept in memory;
 * they are not visible in /proc yet. seq_file output goes to a growing buffer. */
#define CONFIG_PROC_FS 1
#define NV_PROC_OPS_PRESENT 1
#define S_IFMT 00170000
#define S_IFREG 0100000
#define S_IFDIR 0040000
#define S_IFLNK 0120000
#define S_IXUGO 0111
struct proc_dir_entry;
struct proc_ops {
    int (*proc_open)(struct inode *, struct file *);
    ssize_t (*proc_read)(struct file *, char __user *, size_t, loff_t *);
    ssize_t (*proc_write)(struct file *, const char __user *, size_t, loff_t *);
    loff_t (*proc_lseek)(struct file *, loff_t, int);
    int (*proc_release)(struct inode *, struct file *);
};
struct proc_dir_entry *proc_mkdir_mode(const char *name, umode_t mode, struct proc_dir_entry *parent);
struct proc_dir_entry *proc_create_data(const char *name, umode_t mode, struct proc_dir_entry *parent, const struct proc_ops *ops, void *data);
struct proc_dir_entry *proc_symlink(const char *name, struct proc_dir_entry *parent, const char *dest);
void proc_remove(struct proc_dir_entry *e);
void *PDE_DATA(const struct inode *inode);
struct seq_file { char *buf; size_t size, count; loff_t index; void *private; int (*show)(struct seq_file *, void *); };
__printf(2, 3) void seq_printf(struct seq_file *m, const char *fmt, ...);
static inline void seq_puts(struct seq_file *m, const char *s) { seq_printf(m, "%s", s); }
int single_open(struct file *f, int (*show)(struct seq_file *, void *), void *data);
int single_release(struct inode *inode, struct file *f);
ssize_t seq_read(struct file *f, char __user *buf, size_t size, loff_t *ppos);
loff_t seq_lseek(struct file *f, loff_t off, int whence);

/* Module parameters: plain variables (no /sys/module): defaults only. */
#define module_param(name, type, perm)
#define module_param_named(name, var, type, perm)
#define module_param_array(name, type, nump, perm)
#define MODULE_PARM_DESC(name, desc)
#define MODULE_INFO(tag, info)
#define MODULE_VERSION(v)
#define MODULE_ALIAS_CHARDEV_MAJOR(m)
/* nvidia-uvm loads after nvidia (a device_initcall), and only if that came up: on
 * Linux the module depends on nvidia.ko. */
extern int rk_nv_rm_state;
#undef module_init
#define module_init(fn)                                                              \
    static int rk_uvm_module_init(void) {                                            \
        if (rk_nv_rm_state != 1) {                                                   \
            pr_info("nvidia-uvm: not loaded (no NVIDIA driver: state %d)\n", rk_nv_rm_state); \
            return 0;                                                                \
        }                                                                            \
        return fn();                                                                 \
    }                                                                                \
    late_initcall(rk_uvm_module_init)
#define S_IRUGO 0444
#define S_IWUGO 0222
#define S_IWUSR 0200
#define S_IRUSR 0400

/* ---------------- I/O ---------------- */

static inline void __iomem *ioremap_wt(phys_addr_t p, size_t n) { return ioremap(p, n); }

/* ---------------- misc ---------------- */

/* Unused by our build (would be CONFIG_ACPI paths). */
typedef void *acpi_handle;
struct iommu_domain;
static inline struct iommu_domain *iommu_get_domain_for_dev(struct device *d) { return NULL; }

static inline unsigned long totalram_pages(void) { extern unsigned long rk_totalram_pages(void); return rk_totalram_pages(); }

#endif
