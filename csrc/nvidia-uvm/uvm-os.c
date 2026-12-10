/*
 * rust-os: the out-of-line half of uvm-os.h, the Linux kernel API as nvidia-uvm uses
 * it: bitmaps, red-black trees, the radix tree, sort, bit locks, slab caches, procfs and
 * seq_file, character-device registration and vmap of struct pages.
 *
 * Linux's algorithms where UVM depends on their behaviour (the red-black tree is the
 * classic one with the parent pointer and colour in one word, so RB_EMPTY_NODE /
 * RB_CLEAR_NODE work as in Linux); simple ones elsewhere (the radix tree is a red-black
 * tree of index -> item, procfs entries live only in memory).
 */
#include <uvm-os.h>

/* ---------------- bitmaps ---------------- */

unsigned long _find_next_bit(const unsigned long *a, unsigned long size, unsigned long start, unsigned long invert) {
    if (start >= size) return size;
    unsigned long w = (a[BIT_WORD(start)] ^ invert) & BITMAP_FIRST_WORD_MASK(start);
    start = round_down(start, BITS_PER_LONG);
    while (!w) {
        start += BITS_PER_LONG;
        if (start >= size) return size;
        w = a[BIT_WORD(start)] ^ invert;
    }
    return min(start + __ffs(w), size);
}

unsigned long find_last_bit(const unsigned long *a, unsigned long size) {
    if (size) {
        unsigned long mask = BITMAP_LAST_WORD_MASK(size);
        unsigned long idx = (size - 1) / BITS_PER_LONG;
        do {
            unsigned long w = a[idx] & mask;
            if (w) return idx * BITS_PER_LONG + __fls(w);
            mask = ~0UL;
        } while (idx--);
    }
    return size;
}

#define BITMAP_WORDS(n) BITS_TO_LONGS(n)
/* The last word's bits past n are not part of the bitmap. */
#define LAST_MASK(n) BITMAP_LAST_WORD_MASK(n)

bool bitmap_and(unsigned long *d, const unsigned long *a, const unsigned long *b, unsigned int n) {
    unsigned long res = 0;
    unsigned int k, w = n / BITS_PER_LONG;
    for (k = 0; k < w; k++) res |= (d[k] = a[k] & b[k]);
    if (n % BITS_PER_LONG) res |= (d[k] = a[k] & b[k] & LAST_MASK(n));
    return res != 0;
}

void bitmap_or(unsigned long *d, const unsigned long *a, const unsigned long *b, unsigned int n) {
    for (unsigned int k = 0; k < BITMAP_WORDS(n); k++) d[k] = a[k] | b[k];
}

void bitmap_xor(unsigned long *d, const unsigned long *a, const unsigned long *b, unsigned int n) {
    for (unsigned int k = 0; k < BITMAP_WORDS(n); k++) d[k] = a[k] ^ b[k];
}

bool bitmap_andnot(unsigned long *d, const unsigned long *a, const unsigned long *b, unsigned int n) {
    unsigned long res = 0;
    unsigned int k, w = n / BITS_PER_LONG;
    for (k = 0; k < w; k++) res |= (d[k] = a[k] & ~b[k]);
    if (n % BITS_PER_LONG) res |= (d[k] = a[k] & ~b[k] & LAST_MASK(n));
    return res != 0;
}

void bitmap_complement(unsigned long *d, const unsigned long *s, unsigned int n) {
    for (unsigned int k = 0; k < BITMAP_WORDS(n); k++) d[k] = ~s[k];
}

bool bitmap_equal(const unsigned long *a, const unsigned long *b, unsigned int n) {
    unsigned int k, w = n / BITS_PER_LONG;
    for (k = 0; k < w; k++) if (a[k] != b[k]) return false;
    if (n % BITS_PER_LONG && ((a[k] ^ b[k]) & LAST_MASK(n))) return false;
    return true;
}

bool bitmap_intersects(const unsigned long *a, const unsigned long *b, unsigned int n) {
    unsigned int k, w = n / BITS_PER_LONG;
    for (k = 0; k < w; k++) if (a[k] & b[k]) return true;
    if (n % BITS_PER_LONG && ((a[k] & b[k]) & LAST_MASK(n))) return true;
    return false;
}

bool bitmap_subset(const unsigned long *a, const unsigned long *b, unsigned int n) {
    unsigned int k, w = n / BITS_PER_LONG;
    for (k = 0; k < w; k++) if (a[k] & ~b[k]) return false;
    if (n % BITS_PER_LONG && ((a[k] & ~b[k]) & LAST_MASK(n))) return false;
    return true;
}

bool bitmap_empty(const unsigned long *a, unsigned int n) {
    unsigned int k, w = n / BITS_PER_LONG;
    for (k = 0; k < w; k++) if (a[k]) return false;
    if (n % BITS_PER_LONG && (a[k] & LAST_MASK(n))) return false;
    return true;
}

bool bitmap_full(const unsigned long *a, unsigned int n) {
    unsigned int k, w = n / BITS_PER_LONG;
    for (k = 0; k < w; k++) if (~a[k]) return false;
    if (n % BITS_PER_LONG && (~a[k] & LAST_MASK(n))) return false;
    return true;
}

unsigned int bitmap_weight(const unsigned long *a, unsigned int n) {
    unsigned int k, w = n / BITS_PER_LONG, r = 0;
    for (k = 0; k < w; k++) r += hweight_long(a[k]);
    if (n % BITS_PER_LONG) r += hweight_long(a[k] & LAST_MASK(n));
    return r;
}

void bitmap_set(unsigned long *a, unsigned int start, unsigned int len) {
    for (unsigned int i = start; i < start + len; i++) __set_bit(i, a);
}

void bitmap_clear(unsigned long *a, unsigned int start, unsigned int len) {
    for (unsigned int i = start; i < start + len; i++) __clear_bit(i, a);
}

/* d = s >> shift (towards bit 0), over n bits. d may be s. */
void bitmap_shift_right(unsigned long *d, const unsigned long *s, unsigned int shift, unsigned int n) {
    unsigned int words = BITS_TO_LONGS(n), off = shift / BITS_PER_LONG, rem = shift % BITS_PER_LONG;
    unsigned long mask = LAST_MASK(n);
    for (unsigned int k = 0; k + off < words; k++) {
        unsigned long upper, lower;
        upper = (!rem || off + k + 1 >= words) ? 0 : s[off + k + 1];
        if (off + k + 1 == words - 1) upper &= mask;
        upper = rem ? upper << (BITS_PER_LONG - rem) : 0;
        lower = s[off + k];
        if (off + k == words - 1) lower &= mask;
        lower >>= rem;
        d[k] = lower | upper;
    }
    if (off) memset(&d[words - off], 0, off * sizeof(unsigned long));
}

/* d = s << shift (away from bit 0), over n bits. d may be s. */
void bitmap_shift_left(unsigned long *d, const unsigned long *s, unsigned int shift, unsigned int n) {
    int k;
    unsigned int words = BITS_TO_LONGS(n), off = shift / BITS_PER_LONG, rem = shift % BITS_PER_LONG;
    for (k = words - off - 1; k >= 0; k--) {
        unsigned long upper, lower;
        lower = (rem && k > 0) ? s[k - 1] >> (BITS_PER_LONG - rem) : 0;
        upper = s[k] << rem;
        d[k + off] = lower | upper;
    }
    if (off) memset(d, 0, off * sizeof(unsigned long));
}

/* ---------------- red-black trees (Linux's lib/rbtree.c algorithm) ---------------- */

#define RB_RED 0
#define RB_BLACK 1
#define __rb_color(pc) ((pc) & 1)
#define __rb_is_black(pc) __rb_color(pc)
#define rb_color(rb) __rb_color((rb)->__rb_parent_color)
#define rb_is_red(rb) (!rb_color(rb))
#define rb_is_black(rb) rb_color(rb)
#define __rb_parent(pc) ((struct rb_node *)((pc) & ~3UL))

static inline void rb_set_parent(struct rb_node *rb, struct rb_node *p) { rb->__rb_parent_color = rb_color(rb) | (unsigned long)p; }
static inline void rb_set_parent_color(struct rb_node *rb, struct rb_node *p, int color) { rb->__rb_parent_color = (unsigned long)p | color; }
static inline void rb_set_black(struct rb_node *rb) { rb->__rb_parent_color |= RB_BLACK; }
static inline struct rb_node *rb_red_parent(struct rb_node *red) { return (struct rb_node *)red->__rb_parent_color; }

static inline void __rb_change_child(struct rb_node *old, struct rb_node *new, struct rb_node *parent, struct rb_root *root) {
    if (parent) {
        if (parent->rb_left == old) WRITE_ONCE(parent->rb_left, new);
        else WRITE_ONCE(parent->rb_right, new);
    } else {
        WRITE_ONCE(root->rb_node, new);
    }
}

/* new takes old's place and colour; old gets parent `new` and `color`. */
static inline void __rb_rotate_set_parents(struct rb_node *old, struct rb_node *new, struct rb_root *root, int color) {
    struct rb_node *parent = rb_parent(old);
    new->__rb_parent_color = old->__rb_parent_color;
    rb_set_parent_color(old, new, color);
    __rb_change_child(old, new, parent, root);
}

void rb_insert_color(struct rb_node *node, struct rb_root *root) {
    struct rb_node *parent = rb_red_parent(node), *gparent, *tmp;
    for (;;) {
        if (!parent) {
            rb_set_parent_color(node, NULL, RB_BLACK);
            break;
        }
        if (rb_is_black(parent)) break;
        gparent = rb_red_parent(parent);
        tmp = gparent->rb_right;
        if (parent != tmp) { /* parent == gparent->rb_left */
            if (tmp && rb_is_red(tmp)) { /* uncle red: recolour */
                rb_set_parent_color(tmp, gparent, RB_BLACK);
                rb_set_parent_color(parent, gparent, RB_BLACK);
                node = gparent;
                parent = rb_parent(node);
                rb_set_parent_color(node, parent, RB_RED);
                continue;
            }
            tmp = parent->rb_right;
            if (node == tmp) { /* left rotate at parent */
                tmp = node->rb_left;
                WRITE_ONCE(parent->rb_right, tmp);
                WRITE_ONCE(node->rb_left, parent);
                if (tmp) rb_set_parent_color(tmp, parent, RB_BLACK);
                rb_set_parent_color(parent, node, RB_RED);
                parent = node;
                tmp = node->rb_right;
            }
            /* right rotate at gparent */
            WRITE_ONCE(gparent->rb_left, tmp);
            WRITE_ONCE(parent->rb_right, gparent);
            if (tmp) rb_set_parent_color(tmp, gparent, RB_BLACK);
            __rb_rotate_set_parents(gparent, parent, root, RB_RED);
            break;
        } else {
            tmp = gparent->rb_left;
            if (tmp && rb_is_red(tmp)) {
                rb_set_parent_color(tmp, gparent, RB_BLACK);
                rb_set_parent_color(parent, gparent, RB_BLACK);
                node = gparent;
                parent = rb_parent(node);
                rb_set_parent_color(node, parent, RB_RED);
                continue;
            }
            tmp = parent->rb_left;
            if (node == tmp) {
                tmp = node->rb_right;
                WRITE_ONCE(parent->rb_left, tmp);
                WRITE_ONCE(node->rb_right, parent);
                if (tmp) rb_set_parent_color(tmp, parent, RB_BLACK);
                rb_set_parent_color(parent, node, RB_RED);
                parent = node;
                tmp = node->rb_left;
            }
            WRITE_ONCE(gparent->rb_right, tmp);
            WRITE_ONCE(parent->rb_left, gparent);
            if (tmp) rb_set_parent_color(tmp, gparent, RB_BLACK);
            __rb_rotate_set_parents(gparent, parent, root, RB_RED);
            break;
        }
    }
}

/* Unlink `node`; returns the parent of a black leaf that was removed (rebalance from
 * there), or NULL if no rebalance is needed. */
static struct rb_node *__rb_erase(struct rb_node *node, struct rb_root *root) {
    struct rb_node *child = node->rb_right, *tmp = node->rb_left;
    struct rb_node *parent, *rebalance;
    unsigned long pc;

    if (!tmp) {
        /* At most one child (the right one): it must be red if present. */
        pc = node->__rb_parent_color;
        parent = __rb_parent(pc);
        __rb_change_child(node, child, parent, root);
        if (child) {
            child->__rb_parent_color = pc;
            rebalance = NULL;
        } else {
            rebalance = __rb_is_black(pc) ? parent : NULL;
        }
    } else if (!child) {
        /* Only a left child (red), node black. */
        tmp->__rb_parent_color = pc = node->__rb_parent_color;
        parent = __rb_parent(pc);
        __rb_change_child(node, tmp, parent, root);
        rebalance = NULL;
    } else {
        struct rb_node *successor = child, *child2;
        tmp = child->rb_left;
        if (!tmp) {
            /* The successor is node's right child. */
            parent = successor;
            child2 = successor->rb_right;
        } else {
            /* The successor is the leftmost node of the right subtree. */
            do {
                parent = successor;
                successor = tmp;
                tmp = tmp->rb_left;
            } while (tmp);
            child2 = successor->rb_right;
            WRITE_ONCE(parent->rb_left, child2);
            WRITE_ONCE(successor->rb_right, child);
            rb_set_parent(child, successor);
        }
        tmp = node->rb_left;
        WRITE_ONCE(successor->rb_left, tmp);
        rb_set_parent(tmp, successor);

        pc = node->__rb_parent_color;
        tmp = __rb_parent(pc);
        __rb_change_child(node, successor, tmp, root);

        if (child2) {
            rb_set_parent_color(child2, parent, RB_BLACK);
            rebalance = NULL;
        } else {
            rebalance = rb_is_black(successor) ? parent : NULL;
        }
        successor->__rb_parent_color = pc;
    }
    return rebalance;
}

static void ____rb_erase_color(struct rb_node *parent, struct rb_root *root) {
    struct rb_node *node = NULL, *sibling, *tmp1, *tmp2;
    for (;;) {
        sibling = parent->rb_right;
        if (node != sibling) { /* node == parent->rb_left */
            if (rb_is_red(sibling)) {
                /* left rotate at parent */
                tmp1 = sibling->rb_left;
                WRITE_ONCE(parent->rb_right, tmp1);
                WRITE_ONCE(sibling->rb_left, parent);
                rb_set_parent_color(tmp1, parent, RB_BLACK);
                __rb_rotate_set_parents(parent, sibling, root, RB_RED);
                sibling = tmp1;
            }
            tmp1 = sibling->rb_right;
            if (!tmp1 || rb_is_black(tmp1)) {
                tmp2 = sibling->rb_left;
                if (!tmp2 || rb_is_black(tmp2)) {
                    /* sibling's children black: recolour sibling red */
                    rb_set_parent_color(sibling, parent, RB_RED);
                    if (rb_is_red(parent)) {
                        rb_set_black(parent);
                    } else {
                        node = parent;
                        parent = rb_parent(node);
                        if (parent) continue;
                    }
                    break;
                }
                /* right rotate at sibling */
                tmp1 = tmp2->rb_right;
                WRITE_ONCE(sibling->rb_left, tmp1);
                WRITE_ONCE(tmp2->rb_right, sibling);
                WRITE_ONCE(parent->rb_right, tmp2);
                if (tmp1) rb_set_parent_color(tmp1, sibling, RB_BLACK);
                tmp1 = sibling;
                sibling = tmp2;
            }
            /* left rotate at parent + colour flips */
            tmp2 = sibling->rb_left;
            WRITE_ONCE(parent->rb_right, tmp2);
            WRITE_ONCE(sibling->rb_left, parent);
            rb_set_parent_color(tmp1, sibling, RB_BLACK);
            if (tmp2) rb_set_parent(tmp2, parent);
            __rb_rotate_set_parents(parent, sibling, root, RB_BLACK);
            break;
        } else {
            sibling = parent->rb_left;
            if (rb_is_red(sibling)) {
                tmp1 = sibling->rb_right;
                WRITE_ONCE(parent->rb_left, tmp1);
                WRITE_ONCE(sibling->rb_right, parent);
                rb_set_parent_color(tmp1, parent, RB_BLACK);
                __rb_rotate_set_parents(parent, sibling, root, RB_RED);
                sibling = tmp1;
            }
            tmp1 = sibling->rb_left;
            if (!tmp1 || rb_is_black(tmp1)) {
                tmp2 = sibling->rb_right;
                if (!tmp2 || rb_is_black(tmp2)) {
                    rb_set_parent_color(sibling, parent, RB_RED);
                    if (rb_is_red(parent)) {
                        rb_set_black(parent);
                    } else {
                        node = parent;
                        parent = rb_parent(node);
                        if (parent) continue;
                    }
                    break;
                }
                tmp1 = tmp2->rb_left;
                WRITE_ONCE(sibling->rb_right, tmp1);
                WRITE_ONCE(tmp2->rb_left, sibling);
                WRITE_ONCE(parent->rb_left, tmp2);
                if (tmp1) rb_set_parent_color(tmp1, sibling, RB_BLACK);
                tmp1 = sibling;
                sibling = tmp2;
            }
            tmp2 = sibling->rb_right;
            WRITE_ONCE(parent->rb_left, tmp2);
            WRITE_ONCE(sibling->rb_right, parent);
            rb_set_parent_color(tmp1, sibling, RB_BLACK);
            if (tmp2) rb_set_parent(tmp2, parent);
            __rb_rotate_set_parents(parent, sibling, root, RB_BLACK);
            break;
        }
    }
}

void rb_erase(struct rb_node *node, struct rb_root *root) {
    struct rb_node *rebalance = __rb_erase(node, root);
    if (rebalance) ____rb_erase_color(rebalance, root);
}

struct rb_node *rb_first(const struct rb_root *root) {
    struct rb_node *n = root->rb_node;
    if (!n) return NULL;
    while (n->rb_left) n = n->rb_left;
    return n;
}

struct rb_node *rb_last(const struct rb_root *root) {
    struct rb_node *n = root->rb_node;
    if (!n) return NULL;
    while (n->rb_right) n = n->rb_right;
    return n;
}

struct rb_node *rb_next(const struct rb_node *node) {
    struct rb_node *parent;
    if (RB_EMPTY_NODE(node)) return NULL;
    if (node->rb_right) {
        node = node->rb_right;
        while (node->rb_left) node = node->rb_left;
        return (struct rb_node *)node;
    }
    while ((parent = rb_parent(node)) && node == parent->rb_right) node = parent;
    return parent;
}

struct rb_node *rb_prev(const struct rb_node *node) {
    struct rb_node *parent;
    if (RB_EMPTY_NODE(node)) return NULL;
    if (node->rb_left) {
        node = node->rb_left;
        while (node->rb_right) node = node->rb_right;
        return (struct rb_node *)node;
    }
    while ((parent = rb_parent(node)) && node == parent->rb_left) node = parent;
    return parent;
}

/* ---------------- radix tree: an rb-tree of index -> item ---------------- */

struct radix_tree_node { struct rb_node rb; unsigned long index; void *item; };

static struct radix_tree_node *rt_find(const struct radix_tree_root *root, unsigned long index, bool ceil) {
    struct rb_node *n = root->rb.rb_node;
    struct radix_tree_node *best = NULL;
    while (n) {
        struct radix_tree_node *e = rb_entry(n, struct radix_tree_node, rb);
        if (index < e->index) { if (ceil) best = e; n = n->rb_left; }
        else if (index > e->index) n = n->rb_right;
        else return e;
    }
    return best;
}

#define RT_ROOT(r) (&(r)->rb)

int radix_tree_insert(struct radix_tree_root *root, unsigned long index, void *item) {
    struct rb_node **link = &RT_ROOT(root)->rb_node, *parent = NULL;
    while (*link) {
        struct radix_tree_node *e = rb_entry(*link, struct radix_tree_node, rb);
        parent = *link;
        if (index < e->index) link = &(*link)->rb_left;
        else if (index > e->index) link = &(*link)->rb_right;
        else return -EEXIST;
    }
    struct radix_tree_node *n = kmalloc(sizeof *n, root->gfp & GFP_ATOMIC);
    if (!n) return -ENOMEM;
    n->index = index;
    n->item = item;
    rb_link_node(&n->rb, parent, link);
    rb_insert_color(&n->rb, RT_ROOT(root));
    return 0;
}

void *radix_tree_lookup(const struct radix_tree_root *root, unsigned long index) {
    struct radix_tree_node *e = rt_find(root, index, false);
    return e ? e->item : NULL;
}

void *radix_tree_delete(struct radix_tree_root *root, unsigned long index) {
    struct radix_tree_node *e = rt_find(root, index, false);
    if (!e) return NULL;
    void *item = e->item;
    rb_erase(&e->rb, RT_ROOT(root));
    kfree(e);
    return item;
}

void **rk_radix_tree_next(const struct radix_tree_root *root, struct radix_tree_iter *iter, unsigned long start) {
    if (iter->done) return NULL;
    struct radix_tree_node *e = rt_find(root, start, true);
    if (!e) return NULL;
    iter->index = e->index;
    iter->next_index = e->index + 1;
    iter->done = iter->next_index == 0;
    return &e->item;
}

/* ---------------- sort (heapsort, as Linux's lib/sort.c) ---------------- */

static void generic_swap(void *a, void *b, int size) {
    char *x = a, *y = b;
    while (size--) { char t = *x; *x++ = *y; *y++ = t; }
}

void sort(void *base, size_t num, size_t size, int (*cmp)(const void *, const void *), void (*swap_fn)(void *, void *, int)) {
    char *b = base;
    if (!swap_fn) swap_fn = generic_swap;
    if (num < 2) return;
    /* heapify */
    for (size_t i = num / 2; i-- > 0;) {
        size_t r = i;
        for (;;) {
            size_t c = 2 * r + 1;
            if (c >= num) break;
            if (c + 1 < num && cmp(b + c * size, b + (c + 1) * size) < 0) c++;
            if (cmp(b + r * size, b + c * size) >= 0) break;
            swap_fn(b + r * size, b + c * size, size);
            r = c;
        }
    }
    /* sort */
    for (size_t n = num - 1; n > 0; n--) {
        swap_fn(b, b + n * size, size);
        size_t r = 0;
        for (;;) {
            size_t c = 2 * r + 1;
            if (c >= n) break;
            if (c + 1 < n && cmp(b + c * size, b + (c + 1) * size) < 0) c++;
            if (cmp(b + r * size, b + c * size) >= 0) break;
            swap_fn(b + r * size, b + c * size, size);
            r = c;
        }
    }
}

/* ---------------- rate limiting ---------------- */

int ___ratelimit(struct ratelimit_state *rs, const char *func) {
    unsigned long flags, now = jiffies;
    int ok;
    if (!rs->interval) return 1;
    spin_lock_irqsave(&rs->lock, flags);
    if (!rs->begin || time_after(now, rs->begin + rs->interval)) {
        rs->begin = now;
        rs->printed = 0;
    }
    ok = rs->printed < rs->burst;
    if (ok) rs->printed++;
    spin_unlock_irqrestore(&rs->lock, flags);
    return ok;
}

/* ---------------- bit locks and waits ---------------- */

/* Waiters on a bit sleep on one of these queues, picked by the word's address (as
 * Linux's bit_wait_table); a wake-up wakes every waiter on the queue and each re-tests
 * its own bit. Static, so never destroyed. */
#define BIT_WAIT_QUEUES 64
static wait_queue_head_t bit_wait_table[BIT_WAIT_QUEUES];

static wait_queue_head_t *bit_waitqueue(void *word, int bit) {
    return &bit_wait_table[jhash_2words((u32)(unsigned long)word, (u32)((unsigned long)word >> 32) ^ bit, 0) % BIT_WAIT_QUEUES];
}

int wait_on_bit_lock(unsigned long *word, int bit, unsigned int mode) {
    wait_queue_head_t *wq = bit_waitqueue(word, bit);
    while (test_and_set_bit(bit, word))
        wait_event(*wq, !test_bit(bit, word));
    return 0;
}

void wake_up_bit(void *word, int bit) {
    wake_up_all(bit_waitqueue(word, bit));
}

/* ---------------- slab caches ---------------- */

struct kmem_cache *kmem_cache_create(const char *name, unsigned int size, unsigned int align, unsigned long flags, void (*ctor)(void *)) {
    BUG_ON(ctor != NULL);
    BUG_ON(align > 16); /* kmalloc's alignment */
    struct kmem_cache *c = kzalloc(sizeof *c, GFP_KERNEL);
    if (!c) return NULL;
    c->size = size;
    snprintf(c->name, sizeof c->name, "%s", name);
    return c;
}

void kmem_cache_destroy(struct kmem_cache *c) { kfree(c); }

/* ---------------- vmap of struct pages ---------------- */

void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot) {
    u64 *phys = kmalloc_array(count, sizeof(u64), GFP_KERNEL);
    if (!phys) return NULL;
    for (unsigned int i = 0; i < count; i++) phys[i] = page_to_phys(pages[i]);
    void *p = rk_vmap(phys, count, prot.cache & RK_PGPROT_CACHE_MASK);
    kfree(phys);
    return p;
}

/* ---------------- procfs and seq_file ---------------- */

/* An entry of UVM's /proc/driver/nvidia-uvm tree. Not visible in /proc yet: the tree
 * is kept so UVM's own bookkeeping (create/remove) works. */
struct proc_dir_entry {
    char name[48];
    umode_t mode;
    struct proc_dir_entry *parent;
    struct list_head children, sibling;
    const struct proc_ops *ops;
    void *data;
};
static DEFINE_SPINLOCK(proc_lock);

static struct proc_dir_entry *proc_new(const char *name, umode_t mode, struct proc_dir_entry *parent, const struct proc_ops *ops, void *data) {
    struct proc_dir_entry *e = kzalloc(sizeof *e, GFP_KERNEL);
    if (!e) return NULL;
    snprintf(e->name, sizeof e->name, "%s", name);
    e->mode = mode;
    e->parent = parent;
    e->ops = ops;
    e->data = data;
    INIT_LIST_HEAD(&e->children);
    INIT_LIST_HEAD(&e->sibling);
    if (parent) {
        spin_lock(&proc_lock);
        list_add_tail(&e->sibling, &parent->children);
        spin_unlock(&proc_lock);
    }
    return e;
}

struct proc_dir_entry *proc_mkdir_mode(const char *name, umode_t mode, struct proc_dir_entry *parent) {
    return proc_new(name, S_IFDIR | mode, parent, NULL, NULL);
}

struct proc_dir_entry *proc_create_data(const char *name, umode_t mode, struct proc_dir_entry *parent, const struct proc_ops *ops, void *data) {
    return proc_new(name, S_IFREG | mode, parent, ops, data);
}

struct proc_dir_entry *proc_symlink(const char *name, struct proc_dir_entry *parent, const char *dest) {
    return proc_new(name, S_IFLNK | 0777, parent, NULL, NULL);
}

void proc_remove(struct proc_dir_entry *e) {
    if (!e) return;
    for (;;) {
        spin_lock(&proc_lock);
        struct proc_dir_entry *c = list_first_entry_or_null(&e->children, struct proc_dir_entry, sibling);
        spin_unlock(&proc_lock);
        if (!c) break;
        proc_remove(c);
    }
    spin_lock(&proc_lock);
    list_del(&e->sibling);
    spin_unlock(&proc_lock);
    kfree(e);
}

/* inode of a procfs file: the entry's data. (Unused until the tree is in /proc.) */
void *PDE_DATA(const struct inode *inode) { return NULL; }

void seq_printf(struct seq_file *m, const char *fmt, ...) {
    va_list ap;
    for (;;) {
        size_t room = m->size - m->count;
        va_start(ap, fmt);
        int n = vsnprintf(m->buf ? m->buf + m->count : NULL, room, fmt, ap);
        va_end(ap);
        if (n < 0) return;
        if ((size_t)n < room) { m->count += n; return; }
        size_t size = max(m->size * 2, m->count + n + 1 + 256);
        char *b = krealloc(m->buf, size, GFP_KERNEL);
        if (!b) return;
        m->buf = b;
        m->size = size;
    }
}

int single_open(struct file *f, int (*show)(struct seq_file *, void *), void *data) {
    struct seq_file *m = kzalloc(sizeof *m, GFP_KERNEL);
    if (!m) return -ENOMEM;
    m->show = show;
    m->private = data;
    f->private_data = m;
    return 0;
}

int single_release(struct inode *inode, struct file *f) {
    struct seq_file *m = f->private_data;
    if (m) { kfree(m->buf); kfree(m); }
    f->private_data = NULL;
    return 0;
}

ssize_t seq_read(struct file *f, char __user *buf, size_t size, loff_t *ppos) {
    struct seq_file *m = f->private_data;
    if (!m->index) { /* produce the whole file on the first read */
        m->count = 0;
        int ret = m->show(m, m->private);
        if (ret < 0) return ret;
        m->index = 1;
    }
    if (*ppos >= (loff_t)m->count) return 0;
    size_t n = min(size, m->count - (size_t)*ppos);
    if (copy_to_user(buf, m->buf + *ppos, n)) return -EFAULT;
    *ppos += n;
    return n;
}

loff_t seq_lseek(struct file *f, loff_t off, int whence) {
    struct seq_file *m = f->private_data;
    if (whence != 0 || off < 0) return -EINVAL;
    if (off == 0) m->index = 0;
    return off;
}

/* ---------------- character devices ---------------- */

/* UVM registers Linux-style (alloc_chrdev_region + cdev_add with Linux-shaped file
 * operations); rust-os's register_chrdev takes its own operations. One major is
 * registered per region with the bridge below, which finds the cdev of the file's
 * minor and calls its operations with a Linux inode. Device nodes: minor 0 of a
 * region is /dev/<name>, minor N > 0 is /dev/<name>-tools for N == 1 (UVM's tools
 * node) and /dev/<name>N otherwise. */
#define CHRDEV_REGIONS 4
#define CHRDEV_MINORS 4
static struct chrdev_region {
    unsigned int major, baseminor, count;
    char name[32];
    struct cdev *cdev[CHRDEV_MINORS];
} regions[CHRDEV_REGIONS];
static DEFINE_SPINLOCK(region_lock);
static struct address_space bridge_inode_mapping;

static const struct linux_file_operations *bridge_fops_of(struct file *f) {
    const struct linux_file_operations *ops = NULL;
    spin_lock(&region_lock);
    for (int i = 0; i < CHRDEV_REGIONS; i++) {
        struct chrdev_region *r = &regions[i];
        if (r->major == f->major && f->minor >= r->baseminor && f->minor < r->baseminor + r->count &&
            f->minor - r->baseminor < CHRDEV_MINORS && r->cdev[f->minor - r->baseminor])
            ops = r->cdev[f->minor - r->baseminor]->ops;
    }
    spin_unlock(&region_lock);
    return ops;
}

static int bridge_open(struct file *f) {
    const struct linux_file_operations *ops = bridge_fops_of(f);
    if (!ops) return -ENXIO;
    struct inode inode = { MKDEV(f->major, f->minor), &bridge_inode_mapping };
    f->f_op = ops;
    return ops->open ? ops->open(&inode, f) : 0;
}

static int bridge_release(struct file *f) {
    const struct linux_file_operations *ops = f->f_op;
    struct inode inode = { MKDEV(f->major, f->minor), &bridge_inode_mapping };
    return ops && ops->release ? ops->release(&inode, f) : 0;
}

static ssize_t bridge_read(struct file *f, char __user *buf, size_t n, loff_t *pos) {
    const struct linux_file_operations *ops = f->f_op;
    return ops->read ? ops->read(f, buf, n, pos) : -EINVAL;
}

static ssize_t bridge_write(struct file *f, const char __user *buf, size_t n, loff_t *pos) {
    const struct linux_file_operations *ops = f->f_op;
    return ops->write ? ops->write(f, buf, n, pos) : -EINVAL;
}

static long bridge_ioctl(struct file *f, unsigned int cmd, unsigned long arg) {
    const struct linux_file_operations *ops = f->f_op;
    return ops->unlocked_ioctl ? ops->unlocked_ioctl(f, cmd, arg) : -ENOTTY;
}

static int bridge_mmap(struct file *f, struct vm_area_struct *vma) {
    const struct linux_file_operations *ops = f->f_op;
    return ops->mmap ? ops->mmap(f, vma) : -ENODEV;
}

static __poll_t bridge_poll(struct file *f, poll_table *pt) {
    const struct linux_file_operations *ops = f->f_op;
    return ops->poll ? ops->poll(f, pt) : (POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM);
}

#undef file_operations
static const struct file_operations bridge_fops = {
    .open = bridge_open,
    .release = bridge_release,
    .read = bridge_read,
    .write = bridge_write,
    .unlocked_ioctl = bridge_ioctl,
    .mmap = bridge_mmap,
    .poll = bridge_poll,
};
#define file_operations linux_file_operations

int alloc_chrdev_region(dev_t *dev, unsigned int baseminor, unsigned int count, const char *name) {
    struct chrdev_region *r = NULL;
    spin_lock(&region_lock);
    for (int i = 0; i < CHRDEV_REGIONS; i++)
        if (!regions[i].major && !regions[i].name[0]) { r = &regions[i]; snprintf(r->name, sizeof r->name, "%s", name); break; }
    spin_unlock(&region_lock);
    if (!r) return -EBUSY;
    int major = register_chrdev(0, r->name, &bridge_fops);
    if (major < 0) {
        r->name[0] = 0;
        return major;
    }
    r->baseminor = baseminor;
    r->count = count;
    smp_store_release(&r->major, major);
    *dev = MKDEV(major, baseminor);
    return 0;
}

void unregister_chrdev_region(dev_t dev, unsigned int count) {
    for (int i = 0; i < CHRDEV_REGIONS; i++) {
        struct chrdev_region *r = &regions[i];
        if (r->major == MAJOR(dev)) {
            unregister_chrdev(r->major, r->name);
            spin_lock(&region_lock);
            memset(r, 0, sizeof *r);
            spin_unlock(&region_lock);
        }
    }
}

static void cdev_node_name(struct chrdev_region *r, unsigned int minor, char *buf, size_t len) {
    unsigned int n = minor - r->baseminor;
    if (n == 0) snprintf(buf, len, "%s", r->name);
    else if (n == 1) snprintf(buf, len, "%s-tools", r->name);
    else snprintf(buf, len, "%s%u", r->name, n);
}

int cdev_add(struct cdev *c, dev_t dev, unsigned int count) {
    struct chrdev_region *r = NULL;
    for (int i = 0; i < CHRDEV_REGIONS; i++)
        if (regions[i].major == MAJOR(dev)) r = &regions[i];
    if (!r || MINOR(dev) < r->baseminor || MINOR(dev) + count > r->baseminor + min(r->count, (unsigned int)CHRDEV_MINORS))
        return -EINVAL;
    c->dev = dev;
    c->count = count;
    for (unsigned int m = MINOR(dev); m < MINOR(dev) + count; m++) {
        spin_lock(&region_lock);
        r->cdev[m - r->baseminor] = c;
        spin_unlock(&region_lock);
        char name[48];
        cdev_node_name(r, m, name, sizeof name);
        int rc = rk_devfs_create(name, r->major, m, 0666);
        if (rc < 0) pr_warn("nvidia-uvm: /dev/%s: error %d\n", name, rc);
    }
    return 0;
}

void cdev_del(struct cdev *c) {
    for (int i = 0; i < CHRDEV_REGIONS; i++) {
        struct chrdev_region *r = &regions[i];
        if (r->major != MAJOR(c->dev)) continue;
        for (unsigned int m = MINOR(c->dev); m < MINOR(c->dev) + c->count; m++) {
            char name[48];
            cdev_node_name(r, m, name, sizeof name);
            rk_devfs_remove(name);
            spin_lock(&region_lock);
            r->cdev[m - r->baseminor] = NULL;
            spin_unlock(&region_lock);
        }
    }
}

/* ---------------- kernel threads ---------------- */

struct task_struct *rk_kthread_create_stopped(int (*fn)(void *), void *data, const char *name, int cpu);

/* Made stopped, as on Linux: it runs once wake_up_process (or kthread_stop) is called.
 * One NUMA node: `node` only picks among all CPUs. */
struct task_struct *kthread_create_on_node(int (*fn)(void *), void *data, int node, const char *namefmt, ...) {
    char name[32];
    va_list ap;
    va_start(ap, namefmt);
    vscnprintf(name, sizeof name, namefmt, ap);
    va_end(ap);
    return rk_kthread_create_stopped(fn, data, name, -1);
}
