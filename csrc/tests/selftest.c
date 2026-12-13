/* Self-tests of the C runtime and kernel API, called from tests/kernel_c.rs. Each
 * returns 0, or the line of the first failed check (after printing it). */
#include <kellos/kernel.h>
#include <kellos/fs.h>

/* Some cases below are deliberately odd formats (NULL %s, 0 flag with precision). */
#pragma GCC diagnostic ignored "-Wformat"
#pragma GCC diagnostic ignored "-Wformat-overflow"

#define CHECK(c)                                                                         \
    do {                                                                                 \
        if (!(c)) {                                                                      \
            pr_err("kc selftest %s:%d: CHECK(%s) failed\n", __func__, __LINE__, #c);     \
            return __LINE__;                                                             \
        }                                                                                \
    } while (0)
#define CHECK_STR(got, want)                                                             \
    do {                                                                                 \
        if (strcmp(got, want)) {                                                         \
            pr_err("kc selftest %s:%d: got \"%s\", want \"%s\"\n", __func__, __LINE__, got, want); \
            return __LINE__;                                                             \
        }                                                                                \
    } while (0)

/* ---------------- formatting ---------------- */

int kc_test_printf(void) {
    char b[160];
    snprintf(b, sizeof b, "%d|%5d|%-5d|%05d|%+d|% d|%i", 42, 42, 42, 42, 42, 42, -7);
    CHECK_STR(b, "42|   42|42   |00042|+42| 42|-7");
    snprintf(b, sizeof b, "%x|%X|%#x|%#o|%o|%08x|%#06x|%u", 255, 255, 255, 8, 8, 0xbeef, 0x1f, 3000000000u);
    CHECK_STR(b, "ff|FF|0xff|010|10|0000beef|0x001f|3000000000");
    snprintf(b, sizeof b, "%ld|%lu|%lld|%llx|%zu|%zd|%td", LONG_MIN, ULONG_MAX, LLONG_MIN, ULLONG_MAX, (size_t)123, (ssize_t)-5, (ptrdiff_t)-9);
    CHECK_STR(b, "-9223372036854775808|18446744073709551615|-9223372036854775808|ffffffffffffffff|123|-5|-9");
    snprintf(b, sizeof b, "%hhd|%hd|%hhu|%hx", 0x1ff, 0x18000, 0x1ff, 0x12345);
    CHECK_STR(b, "-1|-32768|255|2345");
    snprintf(b, sizeof b, "%s|%.3s|%10s|%-10s|%s|%.0s", "hello", "hello", "hi", "hi", (char *)NULL, "x");
    CHECK_STR(b, "hello|hel|        hi|hi        |(null)|");
    snprintf(b, sizeof b, "%c%c%%|%5c|%-3c|", 'a', 'b', 'z', 'q');
    CHECK_STR(b, "ab%|    z|q  |");
    snprintf(b, sizeof b, "%.0d|%.3d|%5.3d|%-5.3d|%.2x|%08.3d", 0, 7, 7, 7, 1, 5);
    CHECK_STR(b, "|007|  007|007  |01|     005");
    snprintf(b, sizeof b, "%*d|%-*d|%.*s|%*d", 4, 1, 4, 1, 2, "abc", -3, 9);
    CHECK_STR(b, "   1|1   |ab|9  ");
    snprintf(b, sizeof b, "%p|%p|%18p", (void *)0x1234, (void *)NULL, (void *)0xffffffff80000000UL);
    CHECK_STR(b, "0x1234|(null)|0xffffffff80000000");
    snprintf(b, sizeof b, "%d %d", INT_MIN, INT_MAX);
    CHECK_STR(b, "-2147483648 2147483647");
    /* Truncation: C99 return values, always NUL-terminated. */
    CHECK(snprintf(b, 4, "abcdef") == 6);
    CHECK_STR(b, "abc");
    CHECK(snprintf(NULL, 0, "%d", 12345) == 5);
    CHECK(scnprintf(b, 4, "abcdef") == 3);
    CHECK(scnprintf(b, 0, "abcdef") == 0);
    CHECK(sprintf(b, "%s-%d", "x", 1) == 3);
    CHECK_STR(b, "x-1");
    char *k = kasprintf(GFP_KERNEL, "%s/%s-%u", "driver/nvidia", "gpu", 12u);
    CHECK(k != NULL);
    CHECK_STR(k, "driver/nvidia/gpu-12");
    kfree(k);
    /* printk: levels stripped, long lines truncated, nothing crashes. */
    char big[700];
    memset(big, 'y', sizeof big - 1);
    big[sizeof big - 1] = 0;
    CHECK(printk(KERN_INFO "kc selftest: printk %s %d\n", "works", 1) > 0);
    CHECK(printk("%s\n", big) == 511);
    return 0;
}

/* ---------------- strings ---------------- */

int kc_test_string(void) {
    char b[32];
    CHECK(strlen("") == 0 && strlen("abc") == 3);
    CHECK(strnlen("abcdef", 3) == 3 && strnlen("ab", 5) == 2);
    CHECK(strcmp("abc", "abd") < 0 && strcmp("b", "a") > 0 && strcmp("x", "x") == 0);
    CHECK(strcmp("\xff", "a") > 0); /* compared as unsigned char */
    CHECK(strncmp("abcx", "abcy", 3) == 0 && strncmp("ab", "abc", 3) < 0);
    CHECK(strcasecmp("HeLLo", "hello") == 0 && strncasecmp("ABx", "aby", 2) == 0);
    const char *s = "a/b/c";
    CHECK(strchr(s, '/') == s + 1 && strrchr(s, '/') == s + 3 && strchr(s, 'z') == NULL);
    CHECK(strchr(s, 0) == s + 5);
    CHECK(strstr("hello world", "o w") != NULL && strstr("abc", "abd") == NULL && strstr("abc", "") != NULL);
    CHECK(strlcpy(b, "truncate me", 6) == 11);
    CHECK_STR(b, "trunc");
    CHECK(strscpy(b, "fits", sizeof b) == 4);
    CHECK(strscpy(b, "much too long for it", 5) == -E2BIG);
    CHECK_STR(b, "much");
    strcpy(b, "ab");
    strcat(b, "cd");
    strncat(b, "efgh", 2);
    CHECK_STR(b, "abcdef");
    CHECK(strlcat(b, "XYZ", 8) == 9);
    CHECK_STR(b, "abcdefX");
    char toks[] = "one,two,,three";
    char *p = toks, *t;
    int n = 0;
    while ((t = strsep(&p, ","))) n++;
    CHECK(n == 4);
    CHECK(strspn("aabbc", "ab") == 4 && strcspn("hello", "lo") == 2);
    const char *h = "hello";
    CHECK(strpbrk(h, "ol") == h + 2 && strpbrk(h, "xyz") == NULL);
    unsigned long ul;
    long l;
    unsigned int ui;
    int i;
    CHECK(kstrtoul("0x1f", 0, &ul) == 0 && ul == 31);
    CHECK(kstrtoul("017", 0, &ul) == 0 && ul == 15);
    CHECK(kstrtoul("42\n", 10, &ul) == 0 && ul == 42);
    CHECK(kstrtoul("12a", 10, &ul) == -EINVAL);
    CHECK(kstrtoul("", 10, &ul) == -EINVAL);
    CHECK(kstrtoul("99999999999999999999", 10, &ul) == -ERANGE);
    CHECK(kstrtol("-12", 10, &l) == 0 && l == -12);
    CHECK(kstrtol("-9223372036854775808", 10, &l) == 0 && l == LONG_MIN);
    CHECK(kstrtol("9223372036854775808", 10, &l) == -ERANGE);
    CHECK(kstrtouint("4294967296", 10, &ui) == -ERANGE);
    CHECK(kstrtoint("-2147483648", 10, &i) == 0 && i == INT_MIN);
    CHECK(simple_strtoul("ff zz", NULL, 16) == 255);
    char *end;
    CHECK(simple_strtol("-77x", &end, 10) == -77 && *end == 'x');
    /* mem* (from Rust's compiler_builtins) */
    char m[16] = "0123456789";
    memmove(m + 2, m, 8);
    CHECK(memcmp(m, "0101234567", 10) == 0);
    memmove(m, m + 2, 8);
    CHECK(memcmp(m, "01234567", 8) == 0);
    CHECK(memchr(m, '5', 10) == m + 5 && memchr(m, 'q', 10) == NULL);
    memset(m, 'z', 4);
    CHECK(memcmp(m, "zzzz4", 5) == 0 && memcmp("a", "b", 1) < 0);
    return 0;
}

/* ---------------- memory ---------------- */

int kc_test_alloc(void) {
    for (size_t sz = 1; sz <= 65536; sz = sz * 3 + 1) {
        u8 *p = kmalloc(sz, GFP_KERNEL);
        CHECK(p != NULL);
        CHECK(IS_ALIGNED((unsigned long)p, 16));
        CHECK(ksize(p) >= sz);
        memset(p, 0xab, sz);
        CHECK(p[0] == 0xab && p[sz - 1] == 0xab);
        kfree(p);
    }
    u8 *z = kzalloc(1000, GFP_ATOMIC);
    CHECK(z);
    for (int i = 0; i < 1000; i++) CHECK(z[i] == 0);
    for (int i = 0; i < 1000; i++) z[i] = (u8)i;
    z = krealloc(z, 5000, GFP_KERNEL);
    CHECK(z);
    for (int i = 0; i < 1000; i++) CHECK(z[i] == (u8)i);
    kfree(z);
    kfree(NULL);
    kfree(ERR_PTR(-ENOMEM));
    CHECK(kcalloc(SIZE_MAX / 2, 4, GFP_KERNEL) == NULL);
    int *arr = kcalloc(100, sizeof(int), GFP_KERNEL);
    CHECK(arr && arr[99] == 0);
    kfree(arr);
    char *dup = kstrdup("duplicate", GFP_KERNEL);
    CHECK(dup);
    CHECK_STR(dup, "duplicate");
    kfree(dup);

    /* vmalloc: zeroed, virtually contiguous, recognised by kvfree */
    size_t vsz = 1 << 20;
    u8 *v = vmalloc(vsz);
    CHECK(v && is_vmalloc_addr(v));
    for (size_t i = 0; i < vsz; i += 4096) CHECK(v[i] == 0);
    memset(v, 0x5a, vsz);
    CHECK(v[vsz - 1] == 0x5a);
    kvfree(v);
    void *kv = kvmalloc(256 * 1024, GFP_KERNEL);
    CHECK(kv && is_vmalloc_addr(kv));
    kvfree(kv);
    kv = kvzalloc(100, GFP_KERNEL);
    CHECK(kv && !is_vmalloc_addr(kv));
    kvfree(kv);

    /* pages: zeroed, physically contiguous, translatable both ways */
    CHECK(get_order(1) == 0 && get_order(4096) == 0 && get_order(4097) == 1 && get_order(16384) == 2 && get_order(16385) == 3);
    unsigned long pg = __get_free_pages(GFP_KERNEL | __GFP_ZERO, 2);
    CHECK(pg && IS_ALIGNED(pg, PAGE_SIZE));
    for (int i = 0; i < 4 * 4096; i += 512) CHECK(((u8 *)pg)[i] == 0);
    phys_addr_t pa = virt_to_phys((void *)pg);
    CHECK(pa && phys_to_virt(pa) == (void *)pg);
    CHECK(virt_to_phys((void *)(pg + 3 * 4096 + 5)) == pa + 3 * 4096 + 5);
    free_pages(pg, 2);
    unsigned long low = __get_free_pages(GFP_DMA32, 0);
    CHECK(low && virt_to_phys((void *)low) < (1ULL << 32));
    free_page(low);
    int on_stack = 5;
    CHECK(virt_to_phys(&on_stack) != 0);
    CHECK(virt_to_phys((void *)kc_test_alloc) != 0);
    CHECK(IS_ERR(ERR_PTR(-EINVAL)) && PTR_ERR(ERR_PTR(-EINVAL)) == -EINVAL && !IS_ERR(&on_stack) && IS_ERR_OR_NULL(NULL));
    return 0;
}

/* ---------------- atomics ---------------- */

int kc_test_atomic(void) {
    atomic_t a = ATOMIC_INIT(5);
    CHECK(atomic_read(&a) == 5);
    atomic_inc(&a);
    CHECK(atomic_add_return(4, &a) == 10);
    CHECK(atomic_fetch_add(1, &a) == 10 && atomic_read(&a) == 11);
    CHECK(atomic_cmpxchg(&a, 11, 20) == 11 && atomic_read(&a) == 20);
    CHECK(atomic_cmpxchg(&a, 11, 30) == 20 && atomic_read(&a) == 20);
    CHECK(atomic_xchg(&a, 1) == 20);
    CHECK(atomic_dec_and_test(&a) && atomic_read(&a) == 0);
    atomic64_t b = ATOMIC_INIT(1LL << 40);
    atomic64_add(1, &b);
    CHECK(atomic64_read(&b) == (1LL << 40) + 1);
    unsigned long bits[2] = { 0, 0 };
    set_bit(3, bits);
    set_bit(70, bits);
    CHECK(test_bit(3, bits) && test_bit(70, bits) && !test_bit(4, bits) && bits[1] == 1UL << 6);
    CHECK(test_and_clear_bit(70, bits) && !test_bit(70, bits) && !test_and_set_bit(5, bits) && test_bit(5, bits));
    clear_bit(3, bits);
    CHECK(bits[0] == 1UL << 5);
    unsigned long x = 7;
    CHECK(cmpxchg(&x, 7UL, 9UL) == 7 && x == 9 && xchg(&x, 1UL) == 9);
    CHECK(GENMASK(7, 4) == 0xf0 && BIT(63) == 1UL << 63 && lower_32_bits(0x123456789ULL) == 0x23456789 && upper_32_bits(0x123456789ULL) == 1);
    CHECK(ALIGN(13, 8) == 16 && DIV_ROUND_UP(9, 4) == 3 && min(3, 4) == 3 && max_t(int, -1, 2) == 2);
    return 0;
}

/* ---------------- threads and locks on every CPU ---------------- */

struct shared {
    spinlock_t lock;
    unsigned long counter;      /* under lock */
    struct mutex m;
    unsigned long mcounter;     /* under m */
    struct semaphore sem;       /* at most 2 holders */
    atomic_t in_sem, max_in_sem;
    struct rw_semaphore rw;
    atomic_t readers, writers, rw_violations;
    unsigned long wcounter;     /* under rw, written */
    struct completion done;
    atomic64_t cpus;            /* CPUs threads ran on */
    int iters;
};

static int hammer(void *arg) {
    struct shared *s = arg;
    for (int i = 0; i < s->iters; i++) {
        unsigned long flags;
        spin_lock_irqsave(&s->lock, flags);
        s->counter++;
        spin_unlock_irqrestore(&s->lock, flags);
        if (i % 64 == 0) {
            __atomic_fetch_or(&s->cpus.counter, 1LL << smp_processor_id(), __ATOMIC_SEQ_CST);
            mutex_lock(&s->m);
            unsigned long c = s->mcounter;
            if (i % 1024 == 0) msleep(1); /* sleeping holding a mutex is fine */
            s->mcounter = c + 1;
            mutex_unlock(&s->m);
            down(&s->sem);
            int n = atomic_inc_return(&s->in_sem);
            for (int m = atomic_read(&s->max_in_sem); n > m; m = atomic_read(&s->max_in_sem)) atomic_cmpxchg(&s->max_in_sem, m, n);
            cond_resched();
            atomic_dec(&s->in_sem);
            up(&s->sem);
            if (i % 256 == 0) {
                down_write(&s->rw);
                if (atomic_inc_return(&s->writers) != 1 || atomic_read(&s->readers)) atomic_inc(&s->rw_violations);
                s->wcounter++;
                cond_resched();
                atomic_dec(&s->writers);
                up_write(&s->rw);
            } else {
                down_read(&s->rw);
                atomic_inc(&s->readers);
                if (atomic_read(&s->writers)) atomic_inc(&s->rw_violations);
                cond_resched();
                atomic_dec(&s->readers);
                up_read(&s->rw);
            }
        }
    }
    complete(&s->done);
    /* Linger until stopped, like a service thread. */
    DECLARE_WAIT_QUEUE_HEAD(never);
    wait_event(never, kthread_should_stop());
    destroy_waitqueue_head(&never);
    return s->iters;
}

int kc_test_threads(int nthreads, int iters) {
    struct shared *s = kzalloc(sizeof *s, GFP_KERNEL);
    struct task_struct **t = kcalloc(nthreads, sizeof *t, GFP_KERNEL);
    CHECK(s && t);
    spin_lock_init(&s->lock);
    mutex_init(&s->m);
    sema_init(&s->sem, 2);
    init_rwsem(&s->rw);
    init_completion(&s->done);
    s->iters = iters;
    int cpus = num_online_cpus();
    CHECK(cpus >= 1);
    for (int i = 0; i < nthreads; i++) {
        t[i] = kthread_run_on_cpu(hammer, s, i % cpus, "kctest%d", i);
        CHECK(!IS_ERR(t[i]));
    }
    for (int i = 0; i < nthreads; i++) CHECK(wait_for_completion_timeout_ms(&s->done, 60000) == 0);
    for (int i = 0; i < nthreads; i++) CHECK(kthread_stop(t[i]) == iters);
    CHECK(s->counter == (unsigned long)nthreads * iters);
    CHECK(s->mcounter == (unsigned long)nthreads * DIV_ROUND_UP(iters, 64));
    CHECK(atomic_read(&s->max_in_sem) <= 2 && atomic_read(&s->in_sem) == 0);
    CHECK(atomic_read(&s->rw_violations) == 0);
    CHECK(s->wcounter == (unsigned long)nthreads * DIV_ROUND_UP(iters, 256));
    CHECK(down_write_trylock(&s->rw) && !down_read_trylock(&s->rw));
    up_write(&s->rw);
    CHECK(down_read_trylock(&s->rw) && down_read_trylock(&s->rw) && !down_write_trylock(&s->rw));
    up_read(&s->rw);
    up_read(&s->rw);
    CHECK(!mutex_is_locked(&s->m) && !spin_is_locked(&s->lock));
    int want = nthreads < cpus ? nthreads : cpus;
    CHECK(__builtin_popcountll(atomic64_read(&s->cpus)) == want);
    pr_info("kc selftest: %d threads x %d iterations on %d CPUs\n", nthreads, iters, want);
    mutex_destroy(&s->m);
    sema_destroy(&s->sem);
    rwsem_destroy(&s->rw);
    destroy_completion(&s->done);
    kfree(t);
    kfree(s);
    return 0;
}

/* ---------------- wait queues, completions, semaphores ---------------- */

struct ping { wait_queue_head_t wq, back; int flag; };

static int ponger(void *arg) {
    struct ping *p = arg;
    wait_event(p->wq, READ_ONCE(p->flag) == 1);
    WRITE_ONCE(p->flag, 2);
    wake_up(&p->back);
    return 0;
}

int kc_test_waitqueue(void) {
    struct ping p = { { NULL }, { NULL }, 0 };
    /* A timeout with the condition false. */
    u64 t0 = ktime_get_ns();
    CHECK(wait_event_timeout_ms(p.wq, p.flag == 9, 30) == -ETIMEDOUT);
    u64 dt = ktime_get_ns() - t0;
    CHECK(dt >= 30 * NSEC_PER_MSEC && dt < 2000 * NSEC_PER_MSEC);
    /* A condition already true never sleeps. */
    CHECK(wait_event_timeout_ms(p.wq, p.flag == 0, 1) == 0);
    /* Ping-pong with a thread. */
    struct task_struct *t = kthread_run(ponger, &p, "kcpong");
    CHECK(!IS_ERR(t));
    msleep(10);
    WRITE_ONCE(p.flag, 1);
    wake_up(&p.wq);
    CHECK(wait_event_timeout_ms(p.back, READ_ONCE(p.flag) == 2, 5000) == 0);
    CHECK(kthread_stop(t) == 0);
    CHECK(!waitqueue_active(&p.wq));
    destroy_waitqueue_head(&p.wq);
    destroy_waitqueue_head(&p.back);
    /* Waking a queue nobody ever waited on does nothing. */
    wait_queue_head_t fresh;
    init_waitqueue_head(&fresh);
    wake_up(&fresh);
    CHECK(fresh.q == NULL);

    struct completion c;
    init_completion(&c);
    CHECK(!completion_done(&c));
    CHECK(wait_for_completion_timeout_ms(&c, 20) == -ETIMEDOUT);
    complete(&c);
    CHECK(completion_done(&c));
    CHECK(wait_for_completion_timeout_ms(&c, 20) == 0);
    CHECK(!try_wait_for_completion(&c));
    complete_all(&c);
    CHECK(try_wait_for_completion(&c) && try_wait_for_completion(&c));
    wait_for_completion(&c);
    reinit_completion(&c);
    CHECK(!try_wait_for_completion(&c));
    destroy_completion(&c);

    struct semaphore s;
    sema_init(&s, 1);
    CHECK(down_trylock(&s) == 0);
    CHECK(down_trylock(&s) != 0);
    CHECK(down_timeout_ms(&s, 10) == -ETIMEDOUT);
    up(&s);
    CHECK(down_timeout_ms(&s, 10) == 0);
    up(&s);
    sema_destroy(&s);

    DEFINE_MUTEX(m);
    CHECK(mutex_trylock(&m) && mutex_is_locked(&m) && !mutex_trylock(&m));
    mutex_unlock(&m);
    CHECK(mutex_lock_interruptible(&m) == 0);
    mutex_unlock(&m);
    mutex_destroy(&m);
    return 0;
}

/* ---------------- timers, work, other CPUs ---------------- */

struct tw {
    struct timer_list timer;
    struct work_struct work;
    struct delayed_work dwork;
    struct completion done;
    u64 fired_at;
    bool timer_atomic, work_atomic;
    int runs;
};

static void tw_timer(struct timer_list *t) {
    struct tw *x = from_timer(x, t, timer);
    x->fired_at = ktime_get_ns();
    x->timer_atomic = in_atomic() && in_interrupt();
    x->runs++;
    complete(&x->done);
}

static void tw_work(struct work_struct *w) {
    struct tw *x = container_of(w, struct tw, work);
    x->work_atomic = in_atomic();
    msleep(1); /* work may sleep */
    x->runs++;
    complete(&x->done);
}

static void tw_dwork(struct work_struct *w) {
    struct tw *x = container_of(to_delayed_work(w), struct tw, dwork);
    x->fired_at = ktime_get_ns();
    x->runs++;
    complete(&x->done);
}

static void on_cpu(void *arg) {
    atomic64_t *mask = arg;
    if (!irqs_disabled()) return;
    __atomic_fetch_or(&mask->counter, 1LL << smp_processor_id(), __ATOMIC_SEQ_CST);
}

int kc_test_timer_work(void) {
    struct tw *x = kzalloc(sizeof *x, GFP_KERNEL);
    CHECK(x);
    init_completion(&x->done);
    timer_setup(&x->timer, tw_timer, 0);
    u64 t0 = ktime_get_ns();
    CHECK(!mod_timer_ms(&x->timer, 20));
    CHECK(timer_pending(&x->timer));
    CHECK(wait_for_completion_timeout_ms(&x->done, 5000) == 0);
    CHECK(x->fired_at - t0 >= 20 * NSEC_PER_MSEC);
    CHECK(x->timer_atomic);
    CHECK(!timer_pending(&x->timer));
    /* Deleted before it fires: never runs. */
    mod_timer_ms(&x->timer, 50);
    CHECK(timer_delete(&x->timer));
    CHECK(!timer_delete_sync(&x->timer));
    msleep(80);
    CHECK(x->runs == 1);
    timer_destroy(&x->timer);

    INIT_WORK(&x->work, tw_work);
    CHECK(schedule_work(&x->work));
    CHECK(wait_for_completion_timeout_ms(&x->done, 5000) == 0);
    CHECK(x->runs == 2 && !x->work_atomic);
    flush_scheduled_work();
    CHECK(!work_pending(&x->work));
    CHECK(!cancel_work_sync(&x->work));
    destroy_work(&x->work);

    INIT_DELAYED_WORK(&x->dwork, tw_dwork);
    t0 = ktime_get_ns();
    CHECK(schedule_delayed_work_ms(&x->dwork, 30));
    CHECK(wait_for_completion_timeout_ms(&x->done, 5000) == 0);
    CHECK(x->fired_at - t0 >= 30 * NSEC_PER_MSEC && x->runs == 3);
    /* Cancelled while waiting: never runs. */
    CHECK(schedule_delayed_work_ms(&x->dwork, 1000));
    CHECK(cancel_delayed_work_sync(&x->dwork));
    destroy_delayed_work(&x->dwork);
    CHECK(x->runs == 3);
    destroy_completion(&x->done);
    kfree(x);

    atomic64_t mask = ATOMIC_INIT(0);
    on_each_cpu(on_cpu, &mask, 1);
    CHECK(__builtin_popcountll(atomic64_read(&mask)) == num_online_cpus());
    CHECK(ktime_get_real_ns() > 1600000000ULL * NSEC_PER_SEC);
    u64 j = get_jiffies_64();
    msleep(50);
    CHECK(get_jiffies_64() > j);
    t0 = ktime_get_ns();
    udelay(500);
    CHECK(ktime_get_ns() - t0 >= 400 * NSEC_PER_USEC);
    return 0;
}

/* ---------------- user copies (kernel addresses work like set_fs(KERNEL_DS)) ---------------- */

int kc_test_user_copy(void) {
    char src[16] = "kernel buffer", dst[16];
    CHECK(copy_to_user(dst, src, sizeof src) == 0);
    CHECK_STR(dst, "kernel buffer");
    memset(dst, 'x', sizeof dst);
    CHECK(copy_from_user(dst, (void __user *)0x1000, 8) == 8); /* not user memory, not kernel */
    CHECK(dst[0] == 0 && dst[7] == 0 && dst[8] == 'x');         /* zero-filled */
    CHECK(copy_to_user((void __user *)0x1000, src, 4) == 4);
    CHECK(!access_ok((void __user *)0x1000, 4) && access_ok((void __user *)0x40000000UL, 4096));
    char s[8];
    CHECK(strncpy_from_user(s, "abc", sizeof s) == 3);
    CHECK_STR(s, "abc");
    CHECK(strncpy_from_user(s, "abcdefghij", 4) == 4 && memcmp(s, "abcd", 4) == 0);
    CHECK(strncpy_from_user(s, (const char __user *)0x1000, 4) == -EFAULT);
    int v = 0;
    CHECK(put_user(77, &v) == 0 && v == 77);
    int w = 0;
    CHECK(get_user(w, &v) == 0 && w == 77);
    CHECK(clear_user(&v, sizeof v) == 0 && v == 0);
    return 0;
}

/* ---------------- the stack protector (tests/kernel_c_canary.rs) ---------------- */

static __attribute__((noinline)) void smash(volatile char *p, int n) {
    for (int i = 0; i < n; i++) p[i] = 'A';
}

/* Overruns a local array: must end in __stack_chk_fail, never return. */
int kc_test_smash(int n) {
    char buf[16];
    smash(buf, n);
    return buf[0];
}

/* Sleeping holding a spinlock (tests/kernel_c_might_sleep.rs): must panic in might_sleep. */
int kc_test_sleep_under_spinlock(void) {
    static DEFINE_SPINLOCK(l);
    spin_lock(&l);
    msleep(1);
    spin_unlock(&l);
    return 0;
}
