// SPDX-License-Identifier: GPL-2.0
/*
 * printk, dev_printk, WARN and BUG for Linux code on kellos. Formatting is Linux's
 * own vsnprintf (lib/vsprintf.c, linked in); lines go to kellos's console and kernel
 * log. WARN_ON() traps with ud2 as on Linux: kellos's invalid-opcode handler asks
 * kellos_linux_report_bug(), which looks the address up in __bug_table (lib/bug.c).
 */
#include <linux/printk.h>
#include <linux/device.h>
#include <linux/bug.h>
#include <linux/ratelimit.h>
#include <linux/seq_file.h>
#include <linux/sysfs.h>
#include <linux/kallsyms.h>
#include <linux/random.h>
#include <linux/notifier.h>
#include <linux/reboot.h>
#include <linux/panic.h>
#include <linux/sched/debug.h>
#include <linux/trace_events.h>
#include <linux/fwnode.h>
#include <linux/property.h>
#include <linux/dcache.h>
#include <linux/siphash.h>
#include <asm/bug.h>
#include "lk.h"

int oops_in_progress;
enum system_states system_state __read_mostly = SYSTEM_RUNNING;
bool static_key_initialized __read_mostly = true;
int overflowuid = DEFAULT_OVERFLOWUID;
const struct trace_print_flags gfpflag_names[] = { { 0, NULL } };
const struct trace_print_flags pageflag_names[] = { { 0, NULL } };
const struct trace_print_flags vmaflag_names[] = { { 0, NULL } };

/* ---------------------------------------------------------------- printk */

int lk_vprintk(const char *fmt, va_list args)
{
	char buf[512];
	const char *text = buf;
	int level = LOGLEVEL_DEFAULT, kern, n;

	n = vscnprintf(buf, sizeof(buf), fmt, args);
	while ((kern = printk_get_level(text))) {
		if (kern >= '0' && kern <= '7')
			level = kern - '0';
		text += 2;
		n -= 2;
	}
	if (level == LOGLEVEL_DEFAULT)
		level = CONSOLE_LOGLEVEL_DEFAULT > 4 ? 4 : CONSOLE_LOGLEVEL_DEFAULT;
	if (level == LOGLEVEL_DEBUG)
		return n;      /* pr_debug & co.: off, as without dynamic debug */
	kl_printk(level, text, n);
	return n;
}

asmlinkage __visible int _printk(const char *fmt, ...)
{
	va_list args;
	int r;

	va_start(args, fmt);
	r = lk_vprintk(fmt, args);
	va_end(args);
	return r;
}

asmlinkage __visible int _printk_deferred(const char *fmt, ...)
{
	va_list args;
	int r;

	va_start(args, fmt);
	r = lk_vprintk(fmt, args);
	va_end(args);
	return r;
}

int __printk_ratelimit(const char *func)
{
	static DEFINE_RATELIMIT_STATE(rs, 5 * HZ, 10);

	return ___ratelimit(&rs, func);
}

/* ---------------------------------------------------------------- dev_printk */

const char *dev_driver_string(const struct device *dev)
{
	struct device_driver *drv = READ_ONCE(dev->driver);

	if (drv)
		return drv->name;
	if (dev->bus)
		return dev->bus->name;
	if (dev->class)
		return dev->class->name;
	return "";
}

static void lk_dev_vprintk(const char *level, const struct device *dev, const char *fmt, va_list args)
{
	struct va_format vaf;
	va_list aq;

	va_copy(aq, args);
	vaf.fmt = fmt;
	vaf.va = &aq;
	if (dev)
		_printk("%s%s %s: %pV", level, dev_driver_string(dev), dev_name(dev), &vaf);
	else
		_printk("%s(NULL device *): %pV", level, &vaf);
	va_end(aq);
}

void _dev_printk(const char *level, const struct device *dev, const char *fmt, ...)
{
	va_list args;

	va_start(args, fmt);
	lk_dev_vprintk(level, dev, fmt, args);
	va_end(args);
}

#define LK_DEV_LEVEL(func, kern)						\
void func(const struct device *dev, const char *fmt, ...)			\
{										\
	va_list args;								\
	va_start(args, fmt);							\
	lk_dev_vprintk(kern, dev, fmt, args);					\
	va_end(args);								\
}
LK_DEV_LEVEL(_dev_emerg, KERN_EMERG)
LK_DEV_LEVEL(_dev_alert, KERN_ALERT)
LK_DEV_LEVEL(_dev_crit, KERN_CRIT)
LK_DEV_LEVEL(_dev_err, KERN_ERR)
LK_DEV_LEVEL(_dev_warn, KERN_WARNING)
LK_DEV_LEVEL(_dev_notice, KERN_NOTICE)
LK_DEV_LEVEL(_dev_info, KERN_INFO)

int dev_err_probe(const struct device *dev, int err, const char *fmt, ...)
{
	va_list args;

	va_start(args, fmt);
	if (err != -EPROBE_DEFER)
		lk_dev_vprintk(KERN_ERR, dev, fmt, args);
	va_end(args);
	return err;
}

/* ---------------------------------------------------------------- WARN, BUG */

struct warn_args { const char *fmt; va_list args; };   /* kernel/panic.c's */

void dump_stack(void) { kl_dump_stack(); }
void dump_stack_lvl(const char *log_lvl) { kl_dump_stack(); }
void add_taint(unsigned flag, enum lockdep_ok lockdep_ok) { }

void __warn_printk(const char *fmt, ...)
{
	va_list args;

	pr_warn("------------[ cut here ]------------\n");
	va_start(args, fmt);
	lk_vprintk(fmt, args);
	va_end(args);
}

void __warn(const char *file, int line, void *caller, unsigned taint, struct pt_regs *regs, struct warn_args *args)
{
	if (file)
		pr_warn("WARNING: CPU: %d PID: %d at %s:%d %pS\n", kl_cpu_id(), kl_task_pid(), file, line, caller);
	else
		pr_warn("WARNING: CPU: %d PID: %d at %pS\n", kl_cpu_id(), kl_task_pid(), caller);
	if (args)
		lk_vprintk(args->fmt, args->args);
	kl_dump_stack();
	pr_warn("---[ end trace ]---\n");
}

void panic(const char *fmt, ...)
{
	static char buf[256];
	va_list args;

	va_start(args, fmt);
	vscnprintf(buf, sizeof(buf), fmt, args);
	va_end(args);
	kl_panic(buf);
}

__weak int is_valid_bugaddr(unsigned long addr)
{
	return *(const u16 *)addr == INSN_UD2;
}

/* From kellos's #UD handler, for an address in the Linux code: 1 for a WARN (continue
 * after the ud2), 0 for a BUG or anything else (kellos panics). */
int kellos_linux_report_bug(unsigned long ip)
{
	switch (report_bug(ip, NULL)) {
	case BUG_TRAP_TYPE_WARN:
		return 1;
	case BUG_TRAP_TYPE_BUG:
		pr_crit("kernel BUG at %pS\n", (void *)ip);
		return 0;
	default:
		return 0;
	}
}

void emergency_restart(void) { kl_panic("kellos: emergency_restart from Linux code"); }

void orderly_poweroff(bool force)
{
	pr_emerg("kellos: orderly_poweroff requested (thermal?) -- ignored\n");
}

/* ---------------------------------------------------------------- what vsprintf needs */

/* No symbol table here: %pS prints the address (kellos's backtraces are resolved
 * offline with addr2line). */
int sprint_symbol(char *buffer, unsigned long address) { return sprintf(buffer, "0x%lx", address); }
int sprint_symbol_build_id(char *buffer, unsigned long address) { return sprint_symbol(buffer, address); }
int sprint_symbol_no_offset(char *buffer, unsigned long address) { return sprint_symbol(buffer, address); }
int sprint_backtrace(char *buffer, unsigned long address) { return sprint_symbol(buffer, address); }
int sprint_backtrace_build_id(char *buffer, unsigned long address) { return sprint_symbol(buffer, address); }

char *file_path(struct file *f, char *buf, int buflen) { return ERR_PTR(-ENAMETOOLONG); }
char *d_path(const struct path *path, char *buf, int buflen) { return ERR_PTR(-ENAMETOOLONG); }
char *dynamic_dname(char *buffer, int buflen, const char *fmt, ...) { return ERR_PTR(-ENAMETOOLONG); }
char *mangle_path(char *s, const char *p, const char *esc) { return NULL; }
int get_cmdline(struct task_struct *task, char *buffer, int buflen) { return 0; }

const char *fwnode_get_name(const struct fwnode_handle *fwnode) { return NULL; }
const char *fwnode_get_name_prefix(const struct fwnode_handle *fwnode) { return ""; }
unsigned int fwnode_count_parents(const struct fwnode_handle *fwn) { return 0; }
struct fwnode_handle *fwnode_get_nth_parent(struct fwnode_handle *fwn, unsigned int depth) { return NULL; }
struct fwnode_handle *__dev_fwnode(struct device *dev) { return NULL; }

u64 siphash_1u64(const u64 first, const siphash_key_t *key) { return first ^ key->key[0]; }

void get_random_bytes(void *buf, size_t len) { kl_get_random_bytes(buf, len); }

int execute_with_initialized_rng(struct notifier_block *nb)
{
	nb->notifier_call(nb, 0, NULL);
	return 0;
}

/* ---------------------------------------------------------------- seq_file, sysfs text */

void seq_vprintf(struct seq_file *m, const char *f, va_list args)
{
	int len;

	if (m->count < m->size) {
		len = vsnprintf(m->buf + m->count, m->size - m->count, f, args);
		if (m->count + len < m->size) {
			m->count += len;
			return;
		}
	}
	m->count = m->size;
}

void seq_printf(struct seq_file *m, const char *f, ...)
{
	va_list args;

	va_start(args, f);
	seq_vprintf(m, f, args);
	va_end(args);
}

int seq_write(struct seq_file *seq, const void *data, size_t len)
{
	if (seq->count + len < seq->size) {
		memcpy(seq->buf + seq->count, data, len);
		seq->count += len;
		return 0;
	}
	seq->count = seq->size;
	return -1;
}

void __seq_puts(struct seq_file *m, const char *s) { seq_write(m, s, strlen(s)); }
void seq_putc(struct seq_file *m, char c) { seq_write(m, &c, 1); }

int sysfs_emit(char *buf, const char *fmt, ...)
{
	va_list args;
	int len;

	va_start(args, fmt);
	len = vscnprintf(buf, PAGE_SIZE, fmt, args);
	va_end(args);
	return len;
}

int sysfs_emit_at(char *buf, int at, const char *fmt, ...)
{
	va_list args;
	int len;

	if (at < 0 || at >= PAGE_SIZE)
		return 0;
	va_start(args, fmt);
	len = vscnprintf(buf + at, PAGE_SIZE - at, fmt, args);
	va_end(args);
	return len;
}
