/* Mutexes, semaphores and completions, built on the kernel's spinlocks and wait
 * queues (so every sleep goes through might_sleep and the scheduler's wait protocol). */
#include <rustos/kernel.h>

/* ---------------- mutex ---------------- */

/* owner: 0 free, else pid + 1 of the holder. */
static unsigned long me(void) { return (unsigned long)rk_current_pid() + 1; }

int mutex_trylock(struct mutex *m) {
    unsigned long free = 0;
    return __atomic_compare_exchange_n(&m->owner, &free, me(), false, __ATOMIC_ACQUIRE, __ATOMIC_RELAXED);
}

static void check_recursion(struct mutex *m) {
    if (unlikely(READ_ONCE(m->owner) == me())) panic("mutex %p locked recursively by pid %d", m, rk_current_pid());
}

void mutex_lock(struct mutex *m) {
    might_sleep();
    if (mutex_trylock(m)) return;
    check_recursion(m);
    wait_event(m->wq, mutex_trylock(m));
}

int mutex_lock_interruptible(struct mutex *m) {
    might_sleep();
    if (mutex_trylock(m)) return 0;
    check_recursion(m);
    return wait_event_interruptible(m->wq, mutex_trylock(m));
}

void mutex_unlock(struct mutex *m) {
    unsigned long o = READ_ONCE(m->owner);
    if (unlikely(o != me())) panic("mutex %p unlocked by pid %d, held by %ld", m, rk_current_pid(), (long)o - 1);
    __atomic_store_n(&m->owner, 0, __ATOMIC_RELEASE);
    wake_up_one(&m->wq);
}

bool mutex_is_locked(struct mutex *m) { return READ_ONCE(m->owner) != 0; }

void mutex_destroy(struct mutex *m) {
    WARN_ON(mutex_is_locked(m));
    rk_waitqueue_destroy(&m->wq);
}

/* ---------------- semaphore ---------------- */

static bool sem_take(struct semaphore *s) {
    unsigned long flags;
    bool ok = false;
    spin_lock_irqsave(&s->lock, flags);
    if (s->count) { s->count--; ok = true; }
    spin_unlock_irqrestore(&s->lock, flags);
    return ok;
}

void down(struct semaphore *s) { might_sleep(); wait_event(s->wq, sem_take(s)); }
int down_interruptible(struct semaphore *s) { might_sleep(); return wait_event_interruptible(s->wq, sem_take(s)); }
int down_trylock(struct semaphore *s) { return !sem_take(s); }
int down_timeout_ms(struct semaphore *s, unsigned int ms) {
    might_sleep();
    return (int)wait_event_timeout_ms(s->wq, sem_take(s), ms);
}

void up(struct semaphore *s) {
    unsigned long flags;
    spin_lock_irqsave(&s->lock, flags);
    s->count++;
    spin_unlock_irqrestore(&s->lock, flags);
    wake_up_one(&s->wq);
}

void sema_destroy(struct semaphore *s) { rk_waitqueue_destroy(&s->wq); }

/* ---------------- rw_semaphore ---------------- */

/* count: number of readers, or -1 while a writer holds it. */
static bool rw_take_read(struct rw_semaphore *s) {
    unsigned long flags;
    bool ok = false;
    spin_lock_irqsave(&s->lock, flags);
    if (s->count >= 0 && !s->writers_waiting) { s->count++; ok = true; }
    spin_unlock_irqrestore(&s->lock, flags);
    return ok;
}

static bool rw_take_write(struct rw_semaphore *s, bool waiting) {
    unsigned long flags;
    bool ok = false;
    spin_lock_irqsave(&s->lock, flags);
    if (s->count == 0) {
        s->count = -1;
        if (waiting) s->writers_waiting--;
        ok = true;
    }
    spin_unlock_irqrestore(&s->lock, flags);
    return ok;
}

void down_read(struct rw_semaphore *s) { might_sleep(); wait_event(s->wq, rw_take_read(s)); }
int down_read_trylock(struct rw_semaphore *s) { return rw_take_read(s); }

void up_read(struct rw_semaphore *s) {
    unsigned long flags;
    spin_lock_irqsave(&s->lock, flags);
    BUG_ON(s->count <= 0);
    bool last = --s->count == 0;
    spin_unlock_irqrestore(&s->lock, flags);
    if (last) wake_up_all(&s->wq);
}

void down_write(struct rw_semaphore *s) {
    might_sleep();
    if (rw_take_write(s, false)) return;
    unsigned long flags;
    spin_lock_irqsave(&s->lock, flags);
    s->writers_waiting++;
    spin_unlock_irqrestore(&s->lock, flags);
    wait_event(s->wq, rw_take_write(s, true));
}

int down_write_trylock(struct rw_semaphore *s) { return rw_take_write(s, false); }

void up_write(struct rw_semaphore *s) {
    unsigned long flags;
    spin_lock_irqsave(&s->lock, flags);
    BUG_ON(s->count != -1);
    s->count = 0;
    spin_unlock_irqrestore(&s->lock, flags);
    wake_up_all(&s->wq);
}

void downgrade_write(struct rw_semaphore *s) {
    unsigned long flags;
    spin_lock_irqsave(&s->lock, flags);
    BUG_ON(s->count != -1);
    s->count = 1;
    spin_unlock_irqrestore(&s->lock, flags);
    wake_up_all(&s->wq); /* other readers may join (unless a writer waits) */
}

void rwsem_destroy(struct rw_semaphore *s) { rk_waitqueue_destroy(&s->wq); }

/* ---------------- completion ---------------- */

#define COMPLETE_ALL UINT_MAX

bool try_wait_for_completion(struct completion *c) {
    unsigned long flags;
    bool ok = false;
    spin_lock_irqsave(&c->lock, flags);
    if (c->done) {
        if (c->done != COMPLETE_ALL) c->done--;
        ok = true;
    }
    spin_unlock_irqrestore(&c->lock, flags);
    return ok;
}

bool completion_done(struct completion *c) { return READ_ONCE(c->done) != 0; }

void complete(struct completion *c) {
    unsigned long flags;
    spin_lock_irqsave(&c->lock, flags);
    if (c->done != COMPLETE_ALL) c->done++;
    spin_unlock_irqrestore(&c->lock, flags);
    wake_up_one(&c->wq);
}

void complete_all(struct completion *c) {
    unsigned long flags;
    spin_lock_irqsave(&c->lock, flags);
    c->done = COMPLETE_ALL;
    spin_unlock_irqrestore(&c->lock, flags);
    wake_up_all(&c->wq);
}

void wait_for_completion(struct completion *c) { might_sleep(); wait_event(c->wq, try_wait_for_completion(c)); }

int wait_for_completion_interruptible(struct completion *c) {
    might_sleep();
    return wait_event_interruptible(c->wq, try_wait_for_completion(c));
}

long wait_for_completion_timeout_ms(struct completion *c, unsigned int ms) {
    might_sleep();
    return wait_event_timeout_ms(c->wq, try_wait_for_completion(c), ms);
}

void destroy_completion(struct completion *c) { rk_waitqueue_destroy(&c->wq); }
