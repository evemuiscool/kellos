// SPDX-License-Identifier: GPL-2.0
/*
 * Time, delays and timers for Linux code on kellos.
 *
 * `jiffies` is kellos's tick count (interrupts::TICKS, exported under that name), and
 * HZ is 100 on both sides. A timer_list or hrtimer gets a kellos timer on its first
 * start, kept in a field the inline helpers never look at (entry.next, node.node.rb_left)
 * and freed by timer_delete_sync/hrtimer_cancel; callbacks run in softirq context, as
 * Linux's do. timer_pending() (inline) reads entry.pprev: non-NULL while armed.
 */
#include <linux/jiffies.h>
#include <linux/ktime.h>
#include <linux/timekeeping.h>
#include <linux/timer.h>
#include <linux/hrtimer.h>
#include <linux/delay.h>
#include <linux/irq_work.h>
#include <linux/llist.h>
#include <linux/time64.h>
#include "lk.h"

/* ---------------------------------------------------------------- clocks */

ktime_t ktime_get(void) { return kl_ktime_ns(); }
ktime_t ktime_get_raw(void) { return kl_ktime_ns(); }
u64 ktime_get_mono_fast_ns(void) { return kl_ktime_ns(); }
time64_t ktime_get_real_seconds(void) { return kl_ktime_real_ns() / NSEC_PER_SEC; }

ktime_t ktime_get_with_offset(enum tk_offsets offs)
{
	switch (offs) {
	case TK_OFFS_REAL: return kl_ktime_real_ns();
	case TK_OFFS_TAI: return kl_ktime_real_ns() + 37 * NSEC_PER_SEC;
	default: return kl_ktime_ns();
	}
}

struct timespec64 ns_to_timespec64(s64 nsec)
{
	struct timespec64 ts = { 0, 0 };
	s32 rem;

	if (likely(nsec > 0)) {
		ts.tv_sec = div_u64_rem(nsec, NSEC_PER_SEC, &rem);
		ts.tv_nsec = rem;
	} else if (nsec < 0) {
		ts.tv_sec = -div_u64_rem(-nsec - 1, NSEC_PER_SEC, &rem) - 1;
		ts.tv_nsec = NSEC_PER_SEC - rem - 1;
	}
	return ts;
}

unsigned long __msecs_to_jiffies(const unsigned int m)
{
	if ((int)m < 0)
		return MAX_JIFFY_OFFSET;
	return DIV_ROUND_UP(m, MSEC_PER_SEC / HZ);
}

unsigned int jiffies_to_msecs(const unsigned long j) { return (MSEC_PER_SEC / HZ) * j; }
unsigned int jiffies_to_usecs(const unsigned long j) { return (USEC_PER_SEC / HZ) * j; }
u64 nsecs_to_jiffies64(u64 n) { return div_u64(n, NSEC_PER_SEC / HZ); }
unsigned long nsecs_to_jiffies(u64 n) { return (unsigned long)nsecs_to_jiffies64(n); }

/* ---------------------------------------------------------------- delays */

void __udelay(unsigned long usecs) { kl_ndelay((kl_u64)usecs * 1000); }

/* udelay(n) passes n * 2^32/10^6, ndelay(n) n * 2^32/10^9: both are ns * 2^32 / 10^9. */
void __const_udelay(unsigned long xloops) { kl_ndelay(((kl_u64)xloops * NSEC_PER_SEC) >> 32); }

void msleep(unsigned int msecs) { kl_msleep(msecs); }
void usleep_range_state(unsigned long min, unsigned long max, unsigned int state) { kl_usleep(min, max); }

/* ---------------------------------------------------------------- timer_list */

static DEFINE_RAW_SPINLOCK(lk_timer_lock);
#define LK_ARMED ((struct hlist_node **)0x1ab)

static void lk_timer_fire(void *arg)
{
	struct timer_list *t = arg;
	unsigned long flags;

	raw_spin_lock_irqsave(&lk_timer_lock, flags);
	WRITE_ONCE(t->entry.pprev, NULL);
	raw_spin_unlock_irqrestore(&lk_timer_lock, flags);
	t->function(t);
}

void init_timer_key(struct timer_list *timer, void (*func)(struct timer_list *), unsigned int flags,
		    const char *name, struct lock_class_key *key)
{
	timer->entry.pprev = NULL;
	timer->entry.next = NULL;
	timer->function = func;
	timer->flags = flags;
}

int mod_timer(struct timer_list *timer, unsigned long expires)
{
	long delta = (long)(expires - jiffies);
	unsigned long flags;
	void *kt;
	int was;

	raw_spin_lock_irqsave(&lk_timer_lock, flags);
	kt = timer->entry.next;
	if (!kt) {
		kt = kl_timer_new(lk_timer_fire, timer);
		timer->entry.next = kt;
	}
	was = timer->entry.pprev != NULL;
	timer->expires = expires;
	WRITE_ONCE(timer->entry.pprev, LK_ARMED);
	kl_timer_arm(kt, delta > 0 ? (kl_u64)delta * (NSEC_PER_SEC / HZ) : 0);
	raw_spin_unlock_irqrestore(&lk_timer_lock, flags);
	return was;
}

void add_timer(struct timer_list *timer)
{
	mod_timer(timer, timer->expires);
}

int timer_delete(struct timer_list *timer)
{
	unsigned long flags;
	int was;

	raw_spin_lock_irqsave(&lk_timer_lock, flags);
	was = timer->entry.pprev != NULL;
	if (timer->entry.next)
		kl_timer_cancel(timer->entry.next);
	WRITE_ONCE(timer->entry.pprev, NULL);
	raw_spin_unlock_irqrestore(&lk_timer_lock, flags);
	return was;
}

int timer_delete_sync(struct timer_list *timer)
{
	int was = timer_delete(timer);
	void *kt = timer->entry.next;

	if (kt) {
		kl_timer_cancel_sync(kt);
		timer->entry.next = NULL;
		kl_timer_free(kt);
	}
	return was;
}

/* ---------------------------------------------------------------- hrtimers */

static struct hrtimer_cpu_base lk_hrtimer_cpu_base;
static struct hrtimer_clock_base lk_hrtimer_base = {
	.cpu_base = &lk_hrtimer_cpu_base,
	.get_time = ktime_get,
};

#define LK_HRT(t) ((t)->node.node.rb_left)

static void lk_hrtimer_fire(void *arg)
{
	struct hrtimer *t = arg;
	enum hrtimer_restart r;

	WRITE_ONCE(t->state, HRTIMER_STATE_INACTIVE);
	r = t->function(t);
	if (r == HRTIMER_RESTART) {
		s64 delta = ktime_sub(hrtimer_get_expires(t), ktime_get());

		WRITE_ONCE(t->state, HRTIMER_STATE_ENQUEUED);
		kl_timer_arm((void *)LK_HRT(t), delta > 0 ? delta : 0);
	}
}

void hrtimer_init(struct hrtimer *timer, clockid_t clock_id, enum hrtimer_mode mode)
{
	memset(timer, 0, sizeof(*timer));
	timer->base = &lk_hrtimer_base;
	timer->is_soft = !!(mode & HRTIMER_MODE_SOFT);
	timer->is_hard = !(mode & HRTIMER_MODE_SOFT);
}

void hrtimer_start_range_ns(struct hrtimer *timer, ktime_t tim, u64 range_ns, const enum hrtimer_mode mode)
{
	ktime_t now = ktime_get();
	s64 delta;

	if (mode & HRTIMER_MODE_REL)
		tim = ktime_add_safe(now, tim);
	hrtimer_set_expires_range_ns(timer, tim, range_ns);
	if (!LK_HRT(timer))
		LK_HRT(timer) = kl_timer_new(lk_hrtimer_fire, timer);
	delta = ktime_sub(tim, now);
	WRITE_ONCE(timer->state, HRTIMER_STATE_ENQUEUED);
	kl_timer_arm((void *)LK_HRT(timer), delta > 0 ? delta : 0);
}

int hrtimer_try_to_cancel(struct hrtimer *timer)
{
	int was;

	if (!LK_HRT(timer))
		return 0;
	was = kl_timer_cancel((void *)LK_HRT(timer));
	WRITE_ONCE(timer->state, HRTIMER_STATE_INACTIVE);
	return was;
}

int hrtimer_cancel(struct hrtimer *timer)
{
	void *kt = (void *)LK_HRT(timer);
	int was;

	if (!kt)
		return 0;
	was = kl_timer_cancel_sync(kt);
	WRITE_ONCE(timer->state, HRTIMER_STATE_INACTIVE);
	LK_HRT(timer) = NULL;
	kl_timer_free(kt);
	return was;
}

u64 hrtimer_forward(struct hrtimer *timer, ktime_t now, ktime_t interval)
{
	u64 orun = 1;
	ktime_t delta = ktime_sub(now, hrtimer_get_expires(timer));

	if (delta < 0)
		return 0;
	if (interval < 1000)
		interval = 1000;
	if (unlikely(delta >= interval)) {
		s64 incr = ktime_to_ns(interval);

		orun = ktime_divns(delta, incr);
		hrtimer_add_expires_ns(timer, incr * orun);
		if (hrtimer_get_expires_tv64(timer) > now)
			return orun;
		orun++;
	}
	hrtimer_add_expires(timer, interval);
	return orun;
}

/* ---------------------------------------------------------------- irq_work */

static LLIST_HEAD(lk_irq_work_list);
static void *lk_irq_work_timer;

static void lk_irq_work_run(void *unused)
{
	struct llist_node *list = llist_del_all(&lk_irq_work_list);
	struct irq_work *work, *tmp;

	llist_for_each_entry_safe(work, tmp, list, node.llist) {
		atomic_andnot(IRQ_WORK_CLAIMED, &work->node.a_flags);
		work->func(work);
	}
}

bool irq_work_queue(struct irq_work *work)
{
	if (atomic_fetch_or(IRQ_WORK_CLAIMED, &work->node.a_flags) & IRQ_WORK_PENDING)
		return false;
	if (llist_add(&work->node.llist, &lk_irq_work_list))
		kl_timer_arm(lk_irq_work_timer, 0);
	return true;
}

void lk_time_init(void)
{
	lk_irq_work_timer = kl_timer_new(lk_irq_work_run, NULL);
}
