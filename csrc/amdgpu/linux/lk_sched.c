// SPDX-License-Identifier: GPL-2.0
/*
 * Tasks, sleeping and locks for Linux code on kellos.
 *
 * Every kellos task that runs Linux code gets a Linux task_struct (struct lk_task) on
 * its first `current` (kellos_get_current, which Linux's get_current() calls with our
 * patch), kept in the kellos task's slot and freed with it. schedule() sleeps on the
 * task's kl_event until try_to_wake_up() signals it: the usual set-state, check,
 * schedule protocol of Linux's wait loops works unchanged (a wakeup that comes before
 * schedule() leaves the state TASK_RUNNING, and schedule() returns at once).
 *
 * Locks keep Linux's own memory formats, because the unlock paths are inlined into
 * Linux code: a spinlock is a qspinlock whose holder sets the locked byte, an rwlock a
 * qrwlock. The sleeping locks are ours, on top of schedule().
 *
 * RCU: the kernel is not preemptible and rcu_read_lock() sections never sleep, so a
 * grace period is every CPU having run a thread (kl_on_each_cpu). SRCU uses Linux's
 * per-CPU counters (the read side is inline-free) with a simple flip-and-drain.
 */
#include <linux/sched/task.h>
#include <linux/sched/signal.h>
#include <linux/sched/mm.h>
#include <linux/kthread.h>
#include <linux/wait.h>
#include <linux/swait.h>
#include <linux/completion.h>
#include <linux/mutex.h>
#include <linux/ww_mutex.h>
#include <linux/rwsem.h>
#include <linux/semaphore.h>
#include <linux/spinlock.h>
#include <linux/rcupdate.h>
#include <linux/srcu.h>
#include <linux/slab.h>
#include <linux/pid.h>
#include <linux/cred.h>
#include <linux/delay.h>
#include <linux/jiffies.h>
#include "lk.h"

/* ---------------------------------------------------------------- tasks */

static struct cred lk_root_cred = { .usage = ATOMIC_INIT(4) };
/* `current->mm` of user tasks: an identity. Its mmap lock always counts as write-locked,
 * as Linux asserts in mmap hooks, where kellos holds its own. */
static struct mm_struct lk_user_mm = {
	.mmap_lock.count = ATOMIC_LONG_INIT(RWSEM_WRITER_LOCKED),
};

static void lk_refresh(struct lk_task *lt)
{
	lt->t.pid = kl_task_pid();
	lt->t.tgid = kl_task_tgid();
	kl_task_comm(lt->t.comm, sizeof(lt->t.comm));
	if (kl_task_is_kthread() || lt->kthread) {
		lt->t.flags |= PF_KTHREAD;
		lt->t.mm = NULL;
	} else {
		lt->t.mm = lt->t.active_mm = &lk_user_mm;
	}
	if (lt->pid)
		lt->pid->numbers[0].nr = lt->t.tgid;
}

static struct lk_task *lk_alloc_task(int kthread, int refs)
{
	struct lk_task *lt = kzalloc(sizeof(*lt), GFP_ATOMIC);
	struct pid *pid = kzalloc(struct_size(pid, numbers, 1), GFP_ATOMIC);
	struct signal_struct *sig = kzalloc(sizeof(*sig), GFP_ATOMIC);

	if (!lt || !pid || !sig)
		kl_panic("kellos: out of memory for a Linux task_struct");
	refcount_set(&lt->t.usage, refs);
	lt->t.__state = TASK_RUNNING;
	lt->t.group_leader = &lt->t;
	lt->t.cred = lt->t.real_cred = &lk_root_cred;
	lt->t.stack = lt;          /* anything non-NULL: tasks with a NULL stack are dead */
	lt->event = kl_event_new();
	lt->kthread = kthread;
	init_completion(&lt->exit_done);
	refcount_set(&pid->count, 1);
	lt->pid = pid;
	lt->t.thread_pid = pid;
	sig->pids[PIDTYPE_PID] = sig->pids[PIDTYPE_TGID] = sig->pids[PIDTYPE_PGID] = sig->pids[PIDTYPE_SID] = pid;
	lt->signal = sig;
	lt->t.signal = sig;
	return lt;
}

void __put_task_struct(struct task_struct *t)
{
	struct lk_task *lt = lk_task(t);

	kl_event_free(lt->event);
	put_pid(lt->pid);
	kfree(lt->signal);
	kfree(lt);
}

/* The kellos task went away: drop its reference to its task_struct. */
static void lk_task_dtor(void *p)
{
	put_task_struct(&((struct lk_task *)p)->t);
}

struct task_struct *kellos_get_current(void)
{
	void **slot = kl_task_slot();
	struct lk_task *lt = *slot;

	if (unlikely(!lt)) {
		lt = lk_alloc_task(0, 1);
		lk_refresh(lt);
		*slot = lt;
	}
	/* signal_pending() is inline: it reads this flag. */
	if (kl_signal_pending())
		set_ti_thread_flag(&lt->t.thread_info, TIF_SIGPENDING);
	else if (test_ti_thread_flag(&lt->t.thread_info, TIF_SIGPENDING))
		clear_ti_thread_flag(&lt->t.thread_info, TIF_SIGPENDING);
	return &lt->t;
}

int kellos_cpu_id(void)
{
	return kl_cpu_id();
}

void put_pid(struct pid *pid)
{
	if (pid && refcount_dec_and_test(&pid->count))
		kfree(pid);
}

pid_t __task_pid_nr_ns(struct task_struct *task, enum pid_type type, struct pid_namespace *ns)
{
	return type == PIDTYPE_PID ? task->pid : task->tgid;
}

char *__get_task_comm(char *buf, size_t buf_size, struct task_struct *tsk)
{
	strscpy_pad(buf, tsk->comm, buf_size);
	return buf;
}

/* Everything runs as root for now: kellos's permission checks happened at open. */
bool capable(int cap) { return true; }
bool has_capability_noaudit(struct task_struct *t, int cap) { return true; }

void sched_set_fifo(struct task_struct *p) { }
void sched_set_fifo_low(struct task_struct *p) { }

/* ---------------------------------------------------------------- sleeping */

int wake_up_state(struct task_struct *p, unsigned int state)
{
	struct lk_task *lt = lk_task(p);

	if (lt->kthread && !READ_ONCE(lt->started))
		WRITE_ONCE(lt->started, 1);
	smp_mb();
	if (!(READ_ONCE(p->__state) & state))
		return 0;
	WRITE_ONCE(p->__state, TASK_RUNNING);
	kl_event_signal(lt->event);
	return 1;
}

int wake_up_process(struct task_struct *p)
{
	return wake_up_state(p, TASK_NORMAL);
}

static long lk_sleep(kl_u64 timeout_ns)
{
	struct task_struct *cur = current;
	unsigned int state = READ_ONCE(cur->__state);
	long r = 0;

	if (state != TASK_RUNNING)
		r = kl_event_wait(lk_task(cur)->event, !!(state & (TASK_INTERRUPTIBLE | TASK_WAKEKILL)), timeout_ns);
	__set_current_state(TASK_RUNNING);
	return r;
}

asmlinkage __visible void schedule(void)
{
	lk_sleep(0);
}

long schedule_timeout(long timeout)
{
	kl_u64 start, ns;
	long left;

	if (timeout == MAX_SCHEDULE_TIMEOUT) {
		schedule();
		return timeout;
	}
	if (timeout <= 0) {
		__set_current_state(TASK_RUNNING);
		return 0;
	}
	start = kl_ktime_ns();
	ns = jiffies_to_nsecs(timeout);
	if (lk_sleep(ns) == -ETIMEDOUT)
		return 0;
	left = timeout - (long)nsecs_to_jiffies(kl_ktime_ns() - start);
	return left > 0 ? left : 0;
}

int __cond_resched(void)
{
	kl_yield();
	return 1;
}

void yield(void)
{
	kl_yield();
}

/* ---------------------------------------------------------------- spinlocks */

static __always_inline void lk_spin(raw_spinlock_t *lock)
{
	for (;;) {
		int zero = 0;

		if (!atomic_read(&lock->raw_lock.val) &&
		    atomic_try_cmpxchg_acquire(&lock->raw_lock.val, &zero, _Q_LOCKED_VAL))
			return;
		kl_cpu_relax();
	}
}

void __lockfunc _raw_spin_lock(raw_spinlock_t *lock) { lk_spin(lock); }

void __lockfunc _raw_spin_lock_irq(raw_spinlock_t *lock)
{
	local_irq_disable();
	lk_spin(lock);
}

unsigned long __lockfunc _raw_spin_lock_irqsave(raw_spinlock_t *lock)
{
	unsigned long flags;

	local_irq_save(flags);
	lk_spin(lock);
	return flags;
}

void __lockfunc _raw_spin_unlock_irqrestore(raw_spinlock_t *lock, unsigned long flags)
{
	smp_store_release(&lock->raw_lock.locked, 0);
	local_irq_restore(flags);
}

void __lockfunc _raw_spin_lock_bh(raw_spinlock_t *lock)
{
	kl_local_bh_disable();
	lk_spin(lock);
}

void __lockfunc _raw_spin_unlock_bh(raw_spinlock_t *lock)
{
	smp_store_release(&lock->raw_lock.locked, 0);
	kl_local_bh_enable();
}

int __lockfunc _raw_spin_trylock(raw_spinlock_t *lock)
{
	int zero = 0;

	return atomic_try_cmpxchg_acquire(&lock->raw_lock.val, &zero, _Q_LOCKED_VAL);
}

void __lockfunc _raw_read_lock(rwlock_t *lock)
{
	struct qrwlock *l = &lock->raw_lock;

	for (;;) {
		if (!(atomic_add_return_acquire(_QR_BIAS, &l->cnts) & _QW_WMASK))
			return;
		atomic_sub(_QR_BIAS, &l->cnts);
		while (atomic_read(&l->cnts) & _QW_WMASK)
			kl_cpu_relax();
	}
}

void __lockfunc _raw_write_lock(rwlock_t *lock)
{
	struct qrwlock *l = &lock->raw_lock;

	for (;;) {
		int zero = 0;

		if (atomic_try_cmpxchg_acquire(&l->cnts, &zero, _QW_LOCKED))
			return;
		kl_cpu_relax();
	}
}

/* ---------------------------------------------------------------- wait queues */

void __init_waitqueue_head(struct wait_queue_head *wq_head, const char *name, struct lock_class_key *key)
{
	spin_lock_init(&wq_head->lock);
	INIT_LIST_HEAD(&wq_head->head);
}

void init_wait_entry(struct wait_queue_entry *wq_entry, int flags)
{
	wq_entry->flags = flags;
	wq_entry->private = current;
	wq_entry->func = autoremove_wake_function;
	INIT_LIST_HEAD(&wq_entry->entry);
}

int default_wake_function(wait_queue_entry_t *curr, unsigned mode, int wake_flags, void *key)
{
	return wake_up_state(curr->private, mode);
}

int autoremove_wake_function(struct wait_queue_entry *wq_entry, unsigned mode, int sync, void *key)
{
	int ret = default_wake_function(wq_entry, mode, sync, key);

	if (ret)
		list_del_init_careful(&wq_entry->entry);
	return ret;
}

static int __wake_up_common(struct wait_queue_head *wq_head, unsigned int mode, int nr_exclusive, int wake_flags, void *key)
{
	wait_queue_entry_t *curr, *next;

	curr = list_first_entry(&wq_head->head, wait_queue_entry_t, entry);
	list_for_each_entry_safe_from(curr, next, &wq_head->head, entry) {
		unsigned flags = curr->flags;
		int ret = curr->func(curr, mode, wake_flags, key);

		if (ret < 0)
			break;
		if (ret && (flags & WQ_FLAG_EXCLUSIVE) && !--nr_exclusive)
			break;
	}
	return nr_exclusive;
}

int __wake_up(struct wait_queue_head *wq_head, unsigned int mode, int nr_exclusive, void *key)
{
	unsigned long flags;
	int left;

	spin_lock_irqsave(&wq_head->lock, flags);
	left = __wake_up_common(wq_head, mode, nr_exclusive, 0, key);
	spin_unlock_irqrestore(&wq_head->lock, flags);
	return nr_exclusive - left;
}

void __wake_up_locked(struct wait_queue_head *wq_head, unsigned int mode, int nr)
{
	__wake_up_common(wq_head, mode, nr, 0, NULL);
}

void __wake_up_locked_key(struct wait_queue_head *wq_head, unsigned int mode, void *key)
{
	__wake_up_common(wq_head, mode, 1, 0, key);
}

long prepare_to_wait_event(struct wait_queue_head *wq_head, struct wait_queue_entry *wq_entry, int state)
{
	unsigned long flags;
	long ret = 0;

	spin_lock_irqsave(&wq_head->lock, flags);
	if (signal_pending_state(state, current)) {
		list_del_init(&wq_entry->entry);
		ret = -ERESTARTSYS;
	} else {
		if (list_empty(&wq_entry->entry)) {
			if (wq_entry->flags & WQ_FLAG_EXCLUSIVE)
				__add_wait_queue_entry_tail(wq_head, wq_entry);
			else
				__add_wait_queue(wq_head, wq_entry);
		}
		set_current_state(state);
	}
	spin_unlock_irqrestore(&wq_head->lock, flags);
	return ret;
}

void finish_wait(struct wait_queue_head *wq_head, struct wait_queue_entry *wq_entry)
{
	unsigned long flags;

	__set_current_state(TASK_RUNNING);
	if (!list_empty_careful(&wq_entry->entry)) {
		spin_lock_irqsave(&wq_head->lock, flags);
		list_del_init(&wq_entry->entry);
		spin_unlock_irqrestore(&wq_head->lock, flags);
	}
}

int do_wait_intr(wait_queue_head_t *wq, wait_queue_entry_t *wait)
{
	if (likely(list_empty(&wait->entry)))
		__add_wait_queue_entry_tail(wq, wait);
	set_current_state(TASK_INTERRUPTIBLE);
	if (signal_pending(current))
		return -ERESTARTSYS;
	spin_unlock(&wq->lock);
	schedule();
	spin_lock(&wq->lock);
	return 0;
}

/* ---------------------------------------------------------------- completions */

struct lk_waiter {
	struct list_head list;
	struct task_struct *task;
	int writer;
};

void __init_swait_queue_head(struct swait_queue_head *q, const char *name, struct lock_class_key *key)
{
	raw_spin_lock_init(&q->lock);
	INIT_LIST_HEAD(&q->task_list);
}

static void lk_wake_first(struct list_head *list)
{
	if (!list_empty(list))
		wake_up_process(list_first_entry(list, struct lk_waiter, list)->task);
}

static void lk_wake_all(struct list_head *list)
{
	struct lk_waiter *w;

	list_for_each_entry(w, list, list)
		wake_up_process(w->task);
}

void complete(struct completion *x)
{
	unsigned long flags;

	raw_spin_lock_irqsave(&x->wait.lock, flags);
	if (x->done != UINT_MAX)
		x->done++;
	lk_wake_first(&x->wait.task_list);
	raw_spin_unlock_irqrestore(&x->wait.lock, flags);
}

void complete_all(struct completion *x)
{
	unsigned long flags;

	raw_spin_lock_irqsave(&x->wait.lock, flags);
	x->done = UINT_MAX;
	lk_wake_all(&x->wait.task_list);
	raw_spin_unlock_irqrestore(&x->wait.lock, flags);
}

static long lk_wait_for_common(struct completion *x, long timeout, int state)
{
	struct lk_waiter w = { .task = current };

	raw_spin_lock_irq(&x->wait.lock);
	if (!x->done) {
		list_add_tail(&w.list, &x->wait.task_list);
		do {
			if (signal_pending_state(state, current)) {
				timeout = -ERESTARTSYS;
				break;
			}
			__set_current_state(state);
			raw_spin_unlock_irq(&x->wait.lock);
			timeout = schedule_timeout(timeout);
			raw_spin_lock_irq(&x->wait.lock);
		} while (!x->done && timeout);
		list_del(&w.list);
		__set_current_state(TASK_RUNNING);
		if (!x->done) {
			raw_spin_unlock_irq(&x->wait.lock);
			return timeout;
		}
	}
	if (x->done != UINT_MAX)
		x->done--;
	raw_spin_unlock_irq(&x->wait.lock);
	return timeout ?: 1;
}

void wait_for_completion(struct completion *x)
{
	lk_wait_for_common(x, MAX_SCHEDULE_TIMEOUT, TASK_UNINTERRUPTIBLE);
}

unsigned long wait_for_completion_timeout(struct completion *x, unsigned long timeout)
{
	return lk_wait_for_common(x, timeout, TASK_UNINTERRUPTIBLE);
}

int wait_for_completion_interruptible(struct completion *x)
{
	long t = lk_wait_for_common(x, MAX_SCHEDULE_TIMEOUT, TASK_INTERRUPTIBLE);

	return t == -ERESTARTSYS ? t : 0;
}

long wait_for_completion_interruptible_timeout(struct completion *x, unsigned long timeout)
{
	return lk_wait_for_common(x, timeout, TASK_INTERRUPTIBLE);
}

bool try_wait_for_completion(struct completion *x)
{
	unsigned long flags;
	bool ret = false;

	if (!READ_ONCE(x->done))
		return false;
	raw_spin_lock_irqsave(&x->wait.lock, flags);
	if (x->done) {
		if (x->done != UINT_MAX)
			x->done--;
		ret = true;
	}
	raw_spin_unlock_irqrestore(&x->wait.lock, flags);
	return ret;
}

/* ---------------------------------------------------------------- mutexes */

void __mutex_init(struct mutex *lock, const char *name, struct lock_class_key *key)
{
	atomic_long_set(&lock->owner, 0);
	raw_spin_lock_init(&lock->wait_lock);
	INIT_LIST_HEAD(&lock->wait_list);
}

bool mutex_is_locked(struct mutex *lock)
{
	return atomic_long_read(&lock->owner) != 0;
}

static __always_inline bool lk_mutex_try(struct mutex *lock)
{
	long zero = 0;

	return atomic_long_try_cmpxchg_acquire(&lock->owner, &zero, (long)current);
}

int mutex_trylock(struct mutex *lock)
{
	return lk_mutex_try(lock);
}

/* Sleep until the mutex is ours; `abort` (may be NULL) is asked again after each
 * wakeup, under the wait lock, and a non-zero answer gives up with it. */
static int lk_mutex_lock_slow(struct mutex *lock, unsigned int state, int (*abort)(void *), void *arg)
{
	struct lk_waiter w = { .task = current };
	int ret = 0;

	raw_spin_lock(&lock->wait_lock);
	list_add_tail(&w.list, &lock->wait_list);
	for (;;) {
		if (lk_mutex_try(lock))
			break;
		if (signal_pending_state(state, current)) {
			ret = -EINTR;
			break;
		}
		if (abort && (ret = abort(arg)))
			break;
		set_current_state(state);
		raw_spin_unlock(&lock->wait_lock);
		schedule();
		raw_spin_lock(&lock->wait_lock);
	}
	__set_current_state(TASK_RUNNING);
	list_del(&w.list);
	raw_spin_unlock(&lock->wait_lock);
	return ret;
}

void mutex_lock(struct mutex *lock)
{
	might_sleep();
	if (!lk_mutex_try(lock))
		lk_mutex_lock_slow(lock, TASK_UNINTERRUPTIBLE, NULL, NULL);
}

int mutex_lock_interruptible(struct mutex *lock)
{
	might_sleep();
	if (lk_mutex_try(lock))
		return 0;
	return lk_mutex_lock_slow(lock, TASK_INTERRUPTIBLE, NULL, NULL);
}

int mutex_lock_killable(struct mutex *lock)
{
	might_sleep();
	if (lk_mutex_try(lock))
		return 0;
	return lk_mutex_lock_slow(lock, TASK_KILLABLE, NULL, NULL);
}

void mutex_unlock(struct mutex *lock)
{
	atomic_long_set_release(&lock->owner, 0);
	raw_spin_lock(&lock->wait_lock);
	lk_wake_first(&lock->wait_list);
	raw_spin_unlock(&lock->wait_lock);
}

int atomic_dec_and_mutex_lock(atomic_t *cnt, struct mutex *lock)
{
	if (atomic_add_unless(cnt, -1, 1))
		return 0;
	mutex_lock(lock);
	if (!atomic_dec_and_test(cnt)) {
		mutex_unlock(lock);
		return 0;
	}
	return 1;
}

/*
 * Wound/wait mutexes, as wait-die: a context that already holds locks and wants one
 * held by an older context (smaller stamp) backs off with -EDEADLK; the caller drops
 * everything and retries (ww_mutex_lock_slow), so two contexts never wait for each
 * other in a cycle.
 */
struct lk_ww_check { struct ww_mutex *lock; struct ww_acquire_ctx *ctx; };

static int lk_ww_abort(void *p)
{
	struct lk_ww_check *c = p;
	struct ww_acquire_ctx *hold = READ_ONCE(c->lock->ctx);

	if (c->ctx && hold && hold != c->ctx && c->ctx->acquired > 0 &&
	    (long)(c->ctx->stamp - hold->stamp) > 0)
		return -EDEADLK;
	return 0;
}

static int lk_ww_lock(struct ww_mutex *lock, struct ww_acquire_ctx *ctx, unsigned int state)
{
	might_sleep();
	if (ctx && READ_ONCE(lock->ctx) == ctx)
		return -EALREADY;
	if (!lk_mutex_try(&lock->base)) {
		struct lk_ww_check c = { lock, ctx };
		int ret = lk_mutex_lock_slow(&lock->base, state, lk_ww_abort, &c);

		if (ret)
			return ret;
	}
	WRITE_ONCE(lock->ctx, ctx);
	if (ctx)
		ctx->acquired++;
	return 0;
}

int ww_mutex_lock(struct ww_mutex *lock, struct ww_acquire_ctx *ctx)
{
	return lk_ww_lock(lock, ctx, TASK_UNINTERRUPTIBLE);
}

int ww_mutex_lock_interruptible(struct ww_mutex *lock, struct ww_acquire_ctx *ctx)
{
	return lk_ww_lock(lock, ctx, TASK_INTERRUPTIBLE);
}

int ww_mutex_trylock(struct ww_mutex *lock, struct ww_acquire_ctx *ctx)
{
	if (!lk_mutex_try(&lock->base))
		return 0;
	WRITE_ONCE(lock->ctx, ctx);
	if (ctx)
		ctx->acquired++;
	return 1;
}

void ww_mutex_unlock(struct ww_mutex *lock)
{
	struct ww_acquire_ctx *ctx = lock->ctx;

	if (ctx) {
		ctx->acquired--;
		WRITE_ONCE(lock->ctx, NULL);
	}
	mutex_unlock(&lock->base);
}

/* ---------------------------------------------------------------- rwsems, semaphores */

/* count: readers holding it, or -1 for a writer; owner: writers waiting. */
void __init_rwsem(struct rw_semaphore *sem, const char *name, struct lock_class_key *key)
{
	atomic_long_set(&sem->count, 0);
	atomic_long_set(&sem->owner, 0);
	raw_spin_lock_init(&sem->wait_lock);
	INIT_LIST_HEAD(&sem->wait_list);
}

static bool lk_rwsem_can(struct rw_semaphore *sem, int writer)
{
	long c = atomic_long_read(&sem->count);

	return writer ? c == 0 : c >= 0 && !atomic_long_read(&sem->owner);
}

static void lk_rwsem_down(struct rw_semaphore *sem, int writer)
{
	struct lk_waiter w = { .task = current, .writer = writer };

	might_sleep();
	raw_spin_lock_irq(&sem->wait_lock);
	if (!lk_rwsem_can(sem, writer)) {
		list_add_tail(&w.list, &sem->wait_list);
		if (writer)
			atomic_long_inc(&sem->owner);
		do {
			set_current_state(TASK_UNINTERRUPTIBLE);
			raw_spin_unlock_irq(&sem->wait_lock);
			schedule();
			raw_spin_lock_irq(&sem->wait_lock);
		} while (writer ? atomic_long_read(&sem->count) != 0 : atomic_long_read(&sem->count) < 0);
		if (writer)
			atomic_long_dec(&sem->owner);
		list_del(&w.list);
		__set_current_state(TASK_RUNNING);
	}
	if (writer)
		atomic_long_set(&sem->count, -1);
	else
		atomic_long_inc(&sem->count);
	raw_spin_unlock_irq(&sem->wait_lock);
}

void down_read(struct rw_semaphore *sem) { lk_rwsem_down(sem, 0); }
void down_write(struct rw_semaphore *sem) { lk_rwsem_down(sem, 1); }

int down_read_trylock(struct rw_semaphore *sem)
{
	unsigned long flags;
	int ok;

	raw_spin_lock_irqsave(&sem->wait_lock, flags);
	ok = lk_rwsem_can(sem, 0);
	if (ok)
		atomic_long_inc(&sem->count);
	raw_spin_unlock_irqrestore(&sem->wait_lock, flags);
	return ok;
}

int down_write_trylock(struct rw_semaphore *sem)
{
	unsigned long flags;
	int ok;

	raw_spin_lock_irqsave(&sem->wait_lock, flags);
	ok = lk_rwsem_can(sem, 1);
	if (ok)
		atomic_long_set(&sem->count, -1);
	raw_spin_unlock_irqrestore(&sem->wait_lock, flags);
	return ok;
}

void up_read(struct rw_semaphore *sem)
{
	unsigned long flags;

	raw_spin_lock_irqsave(&sem->wait_lock, flags);
	if (atomic_long_dec_return(&sem->count) == 0)
		lk_wake_all(&sem->wait_list);
	raw_spin_unlock_irqrestore(&sem->wait_lock, flags);
}

void up_write(struct rw_semaphore *sem)
{
	unsigned long flags;

	raw_spin_lock_irqsave(&sem->wait_lock, flags);
	atomic_long_set(&sem->count, 0);
	lk_wake_all(&sem->wait_list);
	raw_spin_unlock_irqrestore(&sem->wait_lock, flags);
}

void down(struct semaphore *sem)
{
	struct lk_waiter w = { .task = current };
	unsigned long flags;

	raw_spin_lock_irqsave(&sem->lock, flags);
	if (!sem->count) {
		list_add_tail(&w.list, &sem->wait_list);
		do {
			set_current_state(TASK_UNINTERRUPTIBLE);
			raw_spin_unlock_irqrestore(&sem->lock, flags);
			schedule();
			raw_spin_lock_irqsave(&sem->lock, flags);
		} while (!sem->count);
		list_del(&w.list);
		__set_current_state(TASK_RUNNING);
	}
	sem->count--;
	raw_spin_unlock_irqrestore(&sem->lock, flags);
}

void up(struct semaphore *sem)
{
	unsigned long flags;

	raw_spin_lock_irqsave(&sem->lock, flags);
	sem->count++;
	lk_wake_first(&sem->wait_list);
	raw_spin_unlock_irqrestore(&sem->lock, flags);
}

/* ---------------------------------------------------------------- kthreads */

static int lk_kthread_entry(void *arg)
{
	struct lk_task *lt = arg;

	*kl_task_slot() = lt;
	for (;;) {
		set_current_state(TASK_UNINTERRUPTIBLE);
		if (READ_ONCE(lt->started))
			break;
		schedule();
	}
	__set_current_state(TASK_RUNNING);
	lt->exit_code = READ_ONCE(lt->should_stop) ? -EINTR : lt->threadfn(lt->data);
	WRITE_ONCE(lt->exited, 1);
	complete_all(&lt->exit_done);
	return 0;       /* the slot's destructor drops the thread's reference */
}

struct task_struct *kthread_create_on_node(int (*threadfn)(void *data), void *data, int node,
					   const char namefmt[], ...)
{
	struct lk_task *lt = lk_alloc_task(1, 2);   /* the caller's and the thread's */
	va_list args;
	int err;

	va_start(args, namefmt);
	vsnprintf(lt->t.comm, sizeof(lt->t.comm), namefmt, args);
	va_end(args);
	lt->t.flags = PF_KTHREAD;
	lt->threadfn = threadfn;
	lt->data = data;
	lt->t.__state = TASK_UNINTERRUPTIBLE;
	err = kl_thread_create(lk_kthread_entry, lt, lt->t.comm);
	if (err) {
		put_task_struct(&lt->t);
		put_task_struct(&lt->t);
		return ERR_PTR(err);
	}
	return &lt->t;
}

bool kthread_should_stop(void)
{
	return READ_ONCE(lk_task(current)->should_stop);
}

int kthread_stop(struct task_struct *k)
{
	struct lk_task *lt = lk_task(k);
	int ret;

	WRITE_ONCE(lt->should_stop, 1);
	wake_up_process(k);
	wait_for_completion(&lt->exit_done);
	ret = lt->exit_code;
	put_task_struct(k);
	return ret;
}

/* ---------------------------------------------------------------- RCU */

static void lk_noop(void *arg) { }

void synchronize_rcu(void)
{
	might_sleep();
	kl_on_each_cpu(lk_noop, NULL);
}

void synchronize_rcu_expedited(void) { synchronize_rcu(); }

static DEFINE_SPINLOCK(lk_rcu_lock);
static struct rcu_head *lk_rcu_head, **lk_rcu_tail = &lk_rcu_head;
static unsigned long lk_rcu_queued, lk_rcu_done;
static DECLARE_WAIT_QUEUE_HEAD(lk_rcu_wq);
static DECLARE_WAIT_QUEUE_HEAD(lk_rcu_done_wq);

void call_rcu(struct rcu_head *head, rcu_callback_t func)
{
	unsigned long flags;

	head->func = func;
	head->next = NULL;
	spin_lock_irqsave(&lk_rcu_lock, flags);
	*lk_rcu_tail = head;
	lk_rcu_tail = &head->next;
	lk_rcu_queued++;
	spin_unlock_irqrestore(&lk_rcu_lock, flags);
	wake_up(&lk_rcu_wq);
}

static int lk_rcu_thread(void *unused)
{
	for (;;) {
		struct rcu_head *list;
		unsigned long n = 0;

		wait_event(lk_rcu_wq, READ_ONCE(lk_rcu_head));
		spin_lock_irq(&lk_rcu_lock);
		list = lk_rcu_head;
		lk_rcu_head = NULL;
		lk_rcu_tail = &lk_rcu_head;
		spin_unlock_irq(&lk_rcu_lock);
		synchronize_rcu();
		while (list) {
			struct rcu_head *next = list->next;

			list->func(list);
			list = next;
			n++;
		}
		spin_lock_irq(&lk_rcu_lock);
		lk_rcu_done += n;
		spin_unlock_irq(&lk_rcu_lock);
		wake_up_all(&lk_rcu_done_wq);
	}
	return 0;
}

void rcu_barrier(void)
{
	unsigned long target;

	spin_lock_irq(&lk_rcu_lock);
	target = lk_rcu_queued;
	spin_unlock_irq(&lk_rcu_lock);
	wait_event(lk_rcu_done_wq, (long)(READ_ONCE(lk_rcu_done) - target) >= 0);
}

struct lk_kvfree_rcu { struct rcu_head head; void *ptr; };

static void lk_kvfree_cb(struct rcu_head *h)
{
	struct lk_kvfree_rcu *k = container_of(h, struct lk_kvfree_rcu, head);

	kvfree(k->ptr);
	kfree(k);
}

void kvfree_call_rcu(struct rcu_head *head, void *ptr)
{
	struct lk_kvfree_rcu *k = kmalloc(sizeof(*k), GFP_ATOMIC);

	if (!k) {
		synchronize_rcu();
		kvfree(ptr);
		return;
	}
	k->ptr = ptr;
	call_rcu(&k->head, lk_kvfree_cb);
}

void lk_rcu_init(void)
{
	struct task_struct *t = kthread_run(lk_rcu_thread, NULL, "linux-rcu");

	if (IS_ERR(t))
		kl_panic("kellos: cannot start the RCU thread");
}

/* SRCU: Linux's read side (per-CPU lock/unlock counts by index), our update side. */
int __srcu_read_lock(struct srcu_struct *ssp)
{
	int idx = READ_ONCE(ssp->srcu_idx) & 0x1;

	this_cpu_inc(ssp->sda->srcu_lock_count[idx].counter);
	smp_mb();
	return idx;
}

void __srcu_read_unlock(struct srcu_struct *ssp, int idx)
{
	smp_mb();
	this_cpu_inc(ssp->sda->srcu_unlock_count[idx].counter);
}

static bool lk_srcu_drained(struct srcu_struct *ssp, int idx)
{
	unsigned long locks = 0, unlocks = 0;
	int cpu, n = kl_num_cpus();

	for (cpu = 0; cpu < n; cpu++)
		unlocks += atomic_long_read(&per_cpu_ptr(ssp->sda, cpu)->srcu_unlock_count[idx]);
	smp_mb();
	for (cpu = 0; cpu < n; cpu++)
		locks += atomic_long_read(&per_cpu_ptr(ssp->sda, cpu)->srcu_lock_count[idx]);
	return locks == unlocks;
}

static DEFINE_MUTEX(lk_srcu_mutex);

void synchronize_srcu(struct srcu_struct *ssp)
{
	int idx;

	might_sleep();
	mutex_lock(&lk_srcu_mutex);
	idx = READ_ONCE(ssp->srcu_idx) & 0x1;
	while (!lk_srcu_drained(ssp, idx ^ 1))
		msleep(1);
	smp_mb();
	WRITE_ONCE(ssp->srcu_idx, ssp->srcu_idx + 1);
	smp_mb();
	while (!lk_srcu_drained(ssp, idx))
		msleep(1);
	mutex_unlock(&lk_srcu_mutex);
}

void lk_sched_init(void)
{
	kl_set_task_dtor(lk_task_dtor);
}

/* ---------------------------------------------------------------- wait queue entries */

void add_wait_queue(struct wait_queue_head *wq, struct wait_queue_entry *e)
{
	unsigned long flags;

	e->flags &= ~WQ_FLAG_EXCLUSIVE;
	spin_lock_irqsave(&wq->lock, flags);
	__add_wait_queue(wq, e);
	spin_unlock_irqrestore(&wq->lock, flags);
}

void remove_wait_queue(struct wait_queue_head *wq, struct wait_queue_entry *e)
{
	unsigned long flags;

	spin_lock_irqsave(&wq->lock, flags);
	__remove_wait_queue(wq, e);
	spin_unlock_irqrestore(&wq->lock, flags);
}
