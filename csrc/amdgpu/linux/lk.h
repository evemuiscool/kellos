/* SPDX-License-Identifier: GPL-2.0 */
/* Shared by the Linux side of the glue (csrc/amdgpu/linux/lk_*.c). */
#ifndef KELLOS_LK_H
#define KELLOS_LK_H

#include <linux/kernel.h>
#include <linux/sched.h>
#include <linux/mm_types.h>
#include <linux/completion.h>
#include "../kl.h"

/* Our part of every Linux task_struct (lk_sched.c): one per kellos task that runs
 * Linux code, made on its first `current`, and one per Linux kthread. */
struct lk_task {
	struct task_struct t;
	void *event;                    /* kl_event: what schedule() sleeps on */
	int kthread;                    /* made by kthread_create_on_node */
	int should_stop, started, exited, exit_code;
	int (*threadfn)(void *);
	void *data;
	struct completion exit_done;    /* kthread_stop waits on it */
	struct work_struct *current_work;
	struct pid *pid;
	struct signal_struct *signal;
};
static inline struct lk_task *lk_task(struct task_struct *t) { return container_of(t, struct lk_task, t); }

/* lk_core.c */
void lk_percpu_init(void);
void lk_cpu_init(void);

/* lk_mem.c */
void lk_mem_init(void);
struct page *lk_pfn_to_page(unsigned long pfn);          /* with its struct page backed */
void lk_populate_range(unsigned long phys, unsigned long len);

/* lk_sched.c */
void lk_sched_init(void);
void lk_rcu_init(void);

/* lk_wq.c */
void lk_wq_init(void);

/* lk_time.c */
void lk_time_init(void);

/* lk_pci.c */
void lk_pci_init(void);
void *lk_pci_kdev(struct device *dev);       /* kellos's pci_dev, or NULL */

/* lk_dev.c */
void lk_devres_release_all(struct device *dev);

/* lk_fs.c */
void lk_fs_device_added(struct device *dev);
void lk_fs_device_removed(struct device *dev);

/* lk_print.c */
int lk_vprintk(const char *fmt, va_list args);
int kellos_linux_report_bug(unsigned long ip);

#define LK_UNSUPPORTED(name) pr_warn_once("kellos: %s is not supported\n", name)

#endif
