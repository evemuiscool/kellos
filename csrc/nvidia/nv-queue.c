/* rust-os glue for NVIDIA's resource manager: deferred work and timers.
 *
 * - Kernel-thread queues (Linux's nv_kthread_q, nv-kthread-q.c): one thread per queue
 *   running items in FIFO order. RM's work items (os_queue_work_item) go to the GPU's
 *   queue (nv->queue) or the driver-wide one; nv-gpu.c also runs the interrupt bottom
 *   halves on queues of their own.
 * - The RC (robust channel) timer: rm_run_rc_callback once a second while a GPU is up
 *   (nv_start_rc_timer / nv_stop_rc_timer).
 * - Nano timers: one-shot RM timer events (nv_create_nano_timer and friends).
 *
 * Timer callbacks run in softirq context, as Linux's do. */
#include "nv-glue.h"

/* ---------------- kernel-thread queues ---------------- */

struct os_work_queue nv_global_queue;

static int nvq_thread(void *arg) {
    struct os_work_queue *q = arg;
    for (;;) {
        unsigned long flags;
        (void)wait_event_interruptible(q->wq, READ_ONCE(q->head) != NULL || kthread_should_stop());

        spin_lock_irqsave(&q->lock, flags);
        nvq_item_t *it = q->head;
        if (it) {
            q->head = it->next;
            if (!q->head) q->tail = NULL;
            it->next = NULL;
            /* Cleared before the run, so the item can queue itself again (as Linux's). */
            it->queued = NV_FALSE;
        }
        spin_unlock_irqrestore(&q->lock, flags);

        if (!it) {
            if (kthread_should_stop()) return 0;
            continue;
        }
        it->fn(it->arg); /* may free `it` (os_queue_work_item's items do) */

        spin_lock_irqsave(&q->lock, flags);
        q->done++;
        spin_unlock_irqrestore(&q->lock, flags);
        wake_up_all(&q->done_wq);
    }
}

int nvq_init(struct os_work_queue *q, const char *name) {
    spin_lock_init(&q->lock);
    q->head = q->tail = NULL;
    init_waitqueue_head(&q->wq);
    init_waitqueue_head(&q->done_wq);
    q->queued = q->done = 0;
    q->unload_flush = NV_FALSE;
    struct task_struct *t = kthread_run(nvq_thread, q, "%s", name);
    if (IS_ERR(t)) {
        q->thread = NULL;
        return PTR_ERR(t);
    }
    q->thread = t;
    return 0;
}

NvBool nvq_schedule(struct os_work_queue *q, nvq_item_t *it) {
    unsigned long flags;
    NvBool added = NV_FALSE;
    spin_lock_irqsave(&q->lock, flags);
    if (!it->queued) {
        it->queued = NV_TRUE;
        it->next = NULL;
        if (q->tail) q->tail->next = it;
        else q->head = it;
        q->tail = it;
        q->queued++;
        added = NV_TRUE;
    }
    spin_unlock_irqrestore(&q->lock, flags);
    if (added) wake_up(&q->wq);
    return added;
}

static bool nvq_done_past(struct os_work_queue *q, u64 mark) {
    unsigned long flags;
    spin_lock_irqsave(&q->lock, flags);
    bool r = q->done >= mark;
    spin_unlock_irqrestore(&q->lock, flags);
    return r;
}

void nvq_flush(struct os_work_queue *q) {
    if (!q->thread) return;
    unsigned long flags;
    spin_lock_irqsave(&q->lock, flags);
    u64 mark = q->queued;
    spin_unlock_irqrestore(&q->lock, flags);
    /* Items run in order, so once `mark` items are done, ours are. */
    wait_event(q->done_wq, nvq_done_past(q, mark));
}

void nvq_stop(struct os_work_queue *q) {
    if (!q->thread) return;
    nvq_flush(q);
    kthread_stop(q->thread);
    q->thread = NULL;
    destroy_waitqueue_head(&q->wq);
    destroy_waitqueue_head(&q->done_wq);
}

/* ---------------- RM work items ---------------- */

typedef struct {
    nvq_item_t item;
    void *data;
} os_queue_data_t;

static void os_execute_work_item(void *arg) {
    os_queue_data_t *oqd = arg;
    rm_execute_work_item(NULL, oqd->data);
    kfree(oqd);
}

NV_STATUS NV_API_CALL os_queue_work_item(struct os_work_queue *queue, void *data) {
    struct os_work_queue *q = queue ? queue : &nv_global_queue;
    if (!q->thread) {
        nv_printf(NV_DBG_ERRORS, "NVRM: queue is not enabled\n");
        return NV_ERR_NOT_READY;
    }
    /* Atomic: RM may queue from an interrupt or with spinlocks held. */
    os_queue_data_t *oqd = kmalloc(sizeof *oqd, GFP_ATOMIC);
    if (!oqd) return NV_ERR_NO_MEMORY;
    nvq_item_init(&oqd->item, os_execute_work_item, oqd);
    oqd->data = data;
    nvq_schedule(q, &oqd->item);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_flush_work_queue(struct os_work_queue *queue, NvBool is_unload) {
    struct os_work_queue *q = queue ? queue : &nv_global_queue;
    if (!nv_may_sleep()) {
        nv_printf(NV_DBG_ERRORS, "NVRM: os_flush_work_queue: attempted to execute passive work from an atomic or interrupt context.\n");
        return NV_ERR_ILLEGAL_ACTION;
    }
    q->unload_flush = is_unload;
    nvq_flush(q);
    q->unload_flush = NV_FALSE;
    return NV_OK;
}

NvBool NV_API_CALL os_is_queue_flush_ongoing(struct os_work_queue *queue) {
    struct os_work_queue *q = queue ? queue : &nv_global_queue;
    return q->unload_flush;
}

/* ---------------- RC timer ---------------- */

static void nvidia_rc_timer_callback(struct timer_list *t) {
    nv_dev_t *d = container_of(t, nv_dev_t, rc_timer);
    nv_state_t *nv = &d->nv_state;

    if (nv_check_gpu_state(nv) == NV_ERR_GPU_IS_LOST) {
        nv_printf(NV_DBG_INFO, "NVRM: GPU is lost, skipping device timer callbacks\n");
        return;
    }
    if (rm_run_rc_callback(NULL, nv) == NV_OK)
        mod_timer_ms(&d->rc_timer, 1000);
}

NvS32 NV_API_CALL nv_start_rc_timer(nv_state_t *nv) {
    nv_dev_t *d = nv_dev_of(nv);
    if (nv->rc_timer_enabled) return -1;
    nv_printf(NV_DBG_INFO, "NVRM: initializing rc timer\n");
    if (!d->rc_timer.rk) timer_setup(&d->rc_timer, nvidia_rc_timer_callback, 0);
    nv->rc_timer_enabled = 1;
    mod_timer_ms(&d->rc_timer, 1000);
    nv_printf(NV_DBG_INFO, "NVRM: rc timer initialized\n");
    return 0;
}

NvS32 NV_API_CALL nv_stop_rc_timer(nv_state_t *nv) {
    nv_dev_t *d = nv_dev_of(nv);
    if (!nv->rc_timer_enabled) return -1;
    nv_printf(NV_DBG_INFO, "NVRM: stopping rc timer\n");
    nv->rc_timer_enabled = 0;
    timer_delete_sync(&d->rc_timer);
    nv_printf(NV_DBG_INFO, "NVRM: rc timer stopped\n");
    return 0;
}

/* ---------------- nano timers ---------------- */

struct nv_nano_timer {
    struct timer_list timer;
    nv_state_t *nv;
    void *pTmrEvent;
};

static void nv_nano_timer_callback(struct timer_list *t) {
    nv_nano_timer_t *nt = container_of(t, nv_nano_timer_t, timer);
    if (rm_run_nano_timer_callback(NULL, nt->nv, nt->pTmrEvent) != NV_OK)
        nv_printf(NV_DBG_ERRORS, "NVRM: Error in service of callback \n");
}

void NV_API_CALL nv_create_nano_timer(nv_state_t *nv, void *pTmrEvent, nv_nano_timer_t **pnv_nstimer) {
    nv_nano_timer_t *nt = kzalloc(sizeof *nt, GFP_KERNEL);
    if (!nt) {
        nv_printf(NV_DBG_ERRORS, "NVRM: Not able to create timer object \n");
        return;
    }
    nt->nv = nv;
    nt->pTmrEvent = pTmrEvent;
    timer_setup(&nt->timer, nv_nano_timer_callback, 0);
    *pnv_nstimer = nt;
}

void NV_API_CALL nv_start_nano_timer(nv_state_t *nv, nv_nano_timer_t *nt, NvU64 time_ns) {
    mod_timer_ns(&nt->timer, ktime_get_ns() + time_ns);
}

void NV_API_CALL nv_cancel_nano_timer(nv_state_t *nv, nv_nano_timer_t *nt) {
    timer_delete_sync(&nt->timer);
}

void NV_API_CALL nv_destroy_nano_timer(nv_state_t *nv, nv_nano_timer_t *nt) {
    timer_destroy(&nt->timer); /* delete_sync + free the kernel object */
    kfree(nt);
}
