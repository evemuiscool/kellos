// SPDX-License-Identifier: GPL-2.0
/*
 * Workqueues and kthread workers for Linux code on kellos.
 *
 * A workqueue is a list of work items and its own worker threads (one for ordered
 * queues, else up to four). The pending bit lives where Linux keeps it (work->data
 * bit 0, read inline by work_pending()), and a work item is on at most one list,
 * through work->entry. One global lock covers every queue. Each worker publishes the
 * item it runs and when it took it (a generation number), so flush_work() can wait for
 * exactly the runs that had started or were queued when it was called, even for items
 * that queue themselves again.
 */
#include <linux/workqueue.h>
#include <linux/kthread.h>
#include <linux/slab.h>
#include <linux/wait.h>
#include "lk.h"

#define LK_WQ_THREADS 4

struct lk_worker {
	struct list_head node;           /* lk_workers */
	struct workqueue_struct *wq;
	struct task_struct *task;
	struct work_struct *cur;         /* running, or NULL */
	unsigned long gen;               /* when it took `cur` */
};

struct workqueue_struct {
	char name[32];
	struct list_head list;           /* queued items */
	int nthreads;
	struct lk_worker workers[LK_WQ_THREADS];
	wait_queue_head_t more;
};

static DEFINE_RAW_SPINLOCK(lk_wq_lock);
static LIST_HEAD(lk_workers);
static unsigned long lk_wq_gen;
static DECLARE_WAIT_QUEUE_HEAD(lk_wq_done);

struct workqueue_struct *system_wq __ro_after_init;
struct workqueue_struct *system_highpri_wq __ro_after_init;
struct workqueue_struct *system_long_wq __ro_after_init;
struct workqueue_struct *system_unbound_wq __ro_after_init;
struct workqueue_struct *system_percpu_wq __ro_after_init;

static int lk_worker_fn(void *arg)
{
	struct lk_worker *w = arg;
	struct workqueue_struct *wq = w->wq;

	for (;;) {
		struct work_struct *work;

		wait_event(wq->more, !list_empty_careful(&wq->list) || kthread_should_stop());
		raw_spin_lock_irq(&lk_wq_lock);
		if (list_empty(&wq->list)) {
			raw_spin_unlock_irq(&lk_wq_lock);
			if (kthread_should_stop())
				return 0;
			continue;
		}
		work = list_first_entry(&wq->list, struct work_struct, entry);
		list_del_init(&work->entry);
		w->cur = work;
		w->gen = ++lk_wq_gen;
		clear_bit(WORK_STRUCT_PENDING_BIT, work_data_bits(work));
		raw_spin_unlock_irq(&lk_wq_lock);

		lk_task(current)->current_work = work;
		work->func(work);
		lk_task(current)->current_work = NULL;

		raw_spin_lock_irq(&lk_wq_lock);
		w->cur = NULL;
		raw_spin_unlock_irq(&lk_wq_lock);
		wake_up_all(&lk_wq_done);
	}
}

__printf(1, 4)
struct workqueue_struct *alloc_workqueue(const char *fmt, unsigned int flags, int max_active, ...)
{
	struct workqueue_struct *wq = kzalloc(sizeof(*wq), GFP_KERNEL);
	va_list args;
	int i;

	if (!wq)
		return NULL;
	va_start(args, max_active);
	vsnprintf(wq->name, sizeof(wq->name), fmt, args);
	va_end(args);
	INIT_LIST_HEAD(&wq->list);
	init_waitqueue_head(&wq->more);
	wq->nthreads = (flags & __WQ_ORDERED) || max_active == 1 ? 1 : min(LK_WQ_THREADS, max(1, kl_num_cpus()));
	for (i = 0; i < wq->nthreads; i++) {
		struct lk_worker *w = &wq->workers[i];
		unsigned long irqf;

		w->wq = wq;
		w->task = kthread_create(lk_worker_fn, w, "kworker/%s", wq->name);
		if (IS_ERR(w->task)) {
			wq->nthreads = i;
			destroy_workqueue(wq);
			return NULL;
		}
		raw_spin_lock_irqsave(&lk_wq_lock, irqf);
		list_add(&w->node, &lk_workers);
		raw_spin_unlock_irqrestore(&lk_wq_lock, irqf);
		wake_up_process(w->task);
	}
	return wq;
}

/* `work` is pending (its bit set by the caller): put it on wq's list. */
static void lk_enqueue(struct workqueue_struct *wq, struct work_struct *work)
{
	unsigned long flags;

	raw_spin_lock_irqsave(&lk_wq_lock, flags);
	if (list_empty(&work->entry))
		list_add_tail(&work->entry, &wq->list);
	raw_spin_unlock_irqrestore(&lk_wq_lock, flags);
	wake_up(&wq->more);
}

bool queue_work_on(int cpu, struct workqueue_struct *wq, struct work_struct *work)
{
	if (test_and_set_bit(WORK_STRUCT_PENDING_BIT, work_data_bits(work)))
		return false;
	lk_enqueue(wq, work);
	return true;
}

bool queue_work_node(int node, struct workqueue_struct *wq, struct work_struct *work)
{
	return queue_work_on(WORK_CPU_UNBOUND, wq, work);
}

void delayed_work_timer_fn(struct timer_list *t)
{
	struct delayed_work *dwork = from_timer(dwork, t, timer);

	lk_enqueue(dwork->wq, &dwork->work);
}

static void lk_queue_delayed(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay)
{
	if (!delay) {
		lk_enqueue(wq, &dwork->work);
		return;
	}
	dwork->wq = wq;
	dwork->cpu = WORK_CPU_UNBOUND;
	mod_timer(&dwork->timer, jiffies + delay);
}

bool queue_delayed_work_on(int cpu, struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay)
{
	if (test_and_set_bit(WORK_STRUCT_PENDING_BIT, work_data_bits(&dwork->work)))
		return false;
	lk_queue_delayed(wq, dwork, delay);
	return true;
}

/* Take a queued item off its list; whether it was pending. */
static bool lk_unqueue(struct work_struct *work)
{
	unsigned long flags;
	bool was;

	raw_spin_lock_irqsave(&lk_wq_lock, flags);
	list_del_init(&work->entry);
	was = test_and_clear_bit(WORK_STRUCT_PENDING_BIT, work_data_bits(work));
	raw_spin_unlock_irqrestore(&lk_wq_lock, flags);
	return was;
}

bool mod_delayed_work_on(int cpu, struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay)
{
	bool was = timer_delete(&dwork->timer);

	was |= lk_unqueue(&dwork->work);
	set_bit(WORK_STRUCT_PENDING_BIT, work_data_bits(&dwork->work));
	lk_queue_delayed(wq, dwork, delay);
	return was;
}

/* Some worker runs `work` and took it no later than generation `gen`. */
static bool lk_running(struct work_struct *work, unsigned long gen)
{
	struct lk_worker *w;
	unsigned long flags;
	bool busy = false;

	raw_spin_lock_irqsave(&lk_wq_lock, flags);
	list_for_each_entry(w, &lk_workers, node)
		if (w->cur == work && (long)(gen - w->gen) >= 0)
			busy = true;
	raw_spin_unlock_irqrestore(&lk_wq_lock, flags);
	return busy;
}

static unsigned long lk_gen(void)
{
	unsigned long flags, g;

	raw_spin_lock_irqsave(&lk_wq_lock, flags);
	g = lk_wq_gen;
	raw_spin_unlock_irqrestore(&lk_wq_lock, flags);
	return g;
}

bool flush_work(struct work_struct *work)
{
	bool queued = !list_empty_careful(&work->entry);

	might_sleep();
	if (queued)
		wait_event(lk_wq_done, list_empty_careful(&work->entry));
	if (!lk_running(work, lk_gen()))
		return queued;
	wait_event(lk_wq_done, !lk_running(work, lk_gen()));
	return true;
}

bool flush_delayed_work(struct delayed_work *dwork)
{
	if (timer_delete_sync(&dwork->timer))
		lk_enqueue(dwork->wq, &dwork->work);
	return flush_work(&dwork->work);
}

bool cancel_work(struct work_struct *work)
{
	return lk_unqueue(work);
}

bool cancel_work_sync(struct work_struct *work)
{
	bool was = false;

	do {
		was |= lk_unqueue(work);
		wait_event(lk_wq_done, !lk_running(work, lk_gen()));
	} while (work_pending(work));
	return was;
}

bool cancel_delayed_work(struct delayed_work *dwork)
{
	bool was = timer_delete(&dwork->timer);

	return lk_unqueue(&dwork->work) || was;
}

bool cancel_delayed_work_sync(struct delayed_work *dwork)
{
	bool was = false;

	do {
		was |= timer_delete_sync(&dwork->timer);
		was |= cancel_work_sync(&dwork->work);
	} while (timer_pending(&dwork->timer) || work_pending(&dwork->work));
	return was;
}

static bool lk_wq_idle(struct workqueue_struct *wq)
{
	unsigned long flags;
	bool idle;
	int i;

	raw_spin_lock_irqsave(&lk_wq_lock, flags);
	idle = list_empty(&wq->list);
	for (i = 0; i < wq->nthreads; i++)
		if (wq->workers[i].cur)
			idle = false;
	raw_spin_unlock_irqrestore(&lk_wq_lock, flags);
	return idle;
}

void __flush_workqueue(struct workqueue_struct *wq)
{
	might_sleep();
	wait_event(lk_wq_done, lk_wq_idle(wq));
}

void drain_workqueue(struct workqueue_struct *wq)
{
	__flush_workqueue(wq);
}

void destroy_workqueue(struct workqueue_struct *wq)
{
	int i;

	__flush_workqueue(wq);
	for (i = 0; i < wq->nthreads; i++) {
		unsigned long flags;

		kthread_stop(wq->workers[i].task);
		raw_spin_lock_irqsave(&lk_wq_lock, flags);
		list_del(&wq->workers[i].node);
		raw_spin_unlock_irqrestore(&lk_wq_lock, flags);
	}
	kfree(wq);
}

struct work_struct *current_work(void)
{
	return lk_task(current)->current_work;
}

void lk_wq_init(void)
{
	system_wq = alloc_workqueue("events", 0, 0);
	system_highpri_wq = alloc_workqueue("events_highpri", WQ_HIGHPRI, 0);
	system_long_wq = alloc_workqueue("events_long", 0, 0);
	system_unbound_wq = alloc_workqueue("events_unbound", WQ_UNBOUND, 0);
	system_percpu_wq = system_wq;
	if (!system_wq || !system_highpri_wq || !system_long_wq || !system_unbound_wq)
		kl_panic("kellos: cannot make the system workqueues");
}

/* ---------------------------------------------------------------- kthread workers */

static DECLARE_WAIT_QUEUE_HEAD(lk_kw_done);

static int lk_kthread_worker_fn(void *arg)
{
	struct kthread_worker *worker = arg;

	for (;;) {
		struct kthread_work *work = NULL;

		set_current_state(TASK_INTERRUPTIBLE);
		if (kthread_should_stop()) {
			__set_current_state(TASK_RUNNING);
			return 0;
		}
		raw_spin_lock_irq(&worker->lock);
		if (!list_empty(&worker->work_list)) {
			work = list_first_entry(&worker->work_list, struct kthread_work, node);
			list_del_init(&work->node);
		}
		worker->current_work = work;
		raw_spin_unlock_irq(&worker->lock);
		if (!work) {
			schedule();
			continue;
		}
		__set_current_state(TASK_RUNNING);
		work->func(work);
		raw_spin_lock_irq(&worker->lock);
		worker->current_work = NULL;
		raw_spin_unlock_irq(&worker->lock);
		wake_up_all(&lk_kw_done);
	}
}

struct kthread_worker *kthread_create_worker(unsigned int flags, const char namefmt[], ...)
{
	struct kthread_worker *worker = kzalloc(sizeof(*worker), GFP_KERNEL);
	char name[TASK_COMM_LEN];
	va_list args;

	if (!worker)
		return ERR_PTR(-ENOMEM);
	va_start(args, namefmt);
	vsnprintf(name, sizeof(name), namefmt, args);
	va_end(args);
	raw_spin_lock_init(&worker->lock);
	INIT_LIST_HEAD(&worker->work_list);
	INIT_LIST_HEAD(&worker->delayed_work_list);
	worker->flags = flags;
	worker->task = kthread_create(lk_kthread_worker_fn, worker, "%s", name);
	if (IS_ERR(worker->task)) {
		void *err = worker->task;

		kfree(worker);
		return err;
	}
	wake_up_process(worker->task);
	return worker;
}

bool kthread_queue_work(struct kthread_worker *worker, struct kthread_work *work)
{
	unsigned long flags;
	bool queued = false;

	raw_spin_lock_irqsave(&worker->lock, flags);
	if (list_empty(&work->node) && !work->canceling) {
		list_add_tail(&work->node, &worker->work_list);
		work->worker = worker;
		queued = true;
	}
	raw_spin_unlock_irqrestore(&worker->lock, flags);
	if (queued)
		wake_up_process(worker->task);
	return queued;
}

static bool lk_kw_busy(struct kthread_worker *worker, struct kthread_work *work)
{
	unsigned long flags;
	bool busy;

	raw_spin_lock_irqsave(&worker->lock, flags);
	busy = !list_empty(&work->node) || worker->current_work == work;
	raw_spin_unlock_irqrestore(&worker->lock, flags);
	return busy;
}

void kthread_flush_work(struct kthread_work *work)
{
	struct kthread_worker *worker = READ_ONCE(work->worker);

	if (worker)
		wait_event(lk_kw_done, !lk_kw_busy(worker, work));
}

static bool lk_kw_idle(struct kthread_worker *worker)
{
	unsigned long flags;
	bool idle;

	raw_spin_lock_irqsave(&worker->lock, flags);
	idle = list_empty(&worker->work_list) && !worker->current_work;
	raw_spin_unlock_irqrestore(&worker->lock, flags);
	return idle;
}

void kthread_flush_worker(struct kthread_worker *worker)
{
	wait_event(lk_kw_done, lk_kw_idle(worker));
}

bool kthread_cancel_work_sync(struct kthread_work *work)
{
	struct kthread_worker *worker = READ_ONCE(work->worker);
	unsigned long flags;
	bool was;

	if (!worker)
		return false;
	raw_spin_lock_irqsave(&worker->lock, flags);
	was = !list_empty(&work->node);
	list_del_init(&work->node);
	work->canceling++;
	raw_spin_unlock_irqrestore(&worker->lock, flags);
	wait_event(lk_kw_done, !lk_kw_busy(worker, work));
	raw_spin_lock_irqsave(&worker->lock, flags);
	work->canceling--;
	raw_spin_unlock_irqrestore(&worker->lock, flags);
	return was;
}

void kthread_destroy_worker(struct kthread_worker *worker)
{
	kthread_flush_worker(worker);
	kthread_stop(worker->task);
	kfree(worker);
}
