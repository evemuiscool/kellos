/* The C runtime's own pieces: printk, panic, string duplication, kthread_run, and the
 * layout table src/kc checks at boot (so C and Rust agree on every shared struct). */
#include <rustos/kernel.h>
#include <rustos/pci.h>
#include <rustos/fs.h>

void rk_printk(int level, const char *msg, size_t len);
void rk_panic(const char *msg, size_t len) __noreturn;

int vprintk(const char *fmt, va_list ap) {
    char buf[512];
    int level = 6;
    if (fmt[0] == KERN_SOH[0] && fmt[1] >= '0' && fmt[1] <= '7') {
        level = fmt[1] - '0';
        fmt += 2;
    }
    int n = vscnprintf(buf, sizeof buf, fmt, ap);
    rk_printk(level, buf, (size_t)n);
    return n;
}

int printk(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vprintk(fmt, ap);
    va_end(ap);
    return n;
}

void panic(const char *fmt, ...) {
    char buf[512];
    va_list ap;
    va_start(ap, fmt);
    int n = vscnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    rk_panic(buf, (size_t)n);
}

char *kstrdup(const char *s, gfp_t flags) {
    if (!s) return NULL;
    return kmemdup(s, strlen(s) + 1, flags);
}

void *kmemdup(const void *p, size_t n, gfp_t flags) {
    void *d = kmalloc(n, flags);
    if (d) memcpy(d, p, n);
    return d;
}

static struct task_struct *vkthread(int (*fn)(void *), void *data, int cpu, const char *fmt, va_list ap) {
    char name[32];
    vscnprintf(name, sizeof name, fmt, ap);
    return rk_kthread_create(fn, data, name, cpu);
}

struct task_struct *kthread_run(int (*fn)(void *), void *data, const char *namefmt, ...) {
    va_list ap;
    va_start(ap, namefmt);
    struct task_struct *t = vkthread(fn, data, -1, namefmt, ap);
    va_end(ap);
    return t;
}

struct task_struct *kthread_run_on_cpu(int (*fn)(void *), void *data, int cpu, const char *namefmt, ...) {
    va_list ap;
    va_start(ap, namefmt);
    struct task_struct *t = vkthread(fn, data, cpu, namefmt, ap);
    va_end(ap);
    return t;
}

/* Keeps the kc_initcalls section (and its __start_/__stop_ symbols) present even when
 * no driver is linked in. */
static int rk_initcalls_anchor(void) { return 0; }
core_initcall(rk_initcalls_anchor);

/* Sizes and field offsets of everything Rust reads or writes (src/kc/mod.rs checks them). */
#define L(x) (u32)(x)
const u32 rk_c_layout[] = {
    L(sizeof(spinlock_t)), L(sizeof(wait_queue_head_t)),
    L(sizeof(struct rk_wait)), L(offsetof(struct rk_wait, deadline_ns)), L(offsetof(struct rk_wait, interruptible)),
    L(sizeof(struct timer_list)), L(offsetof(struct timer_list, function)),
    L(sizeof(struct work_struct)), L(offsetof(struct work_struct, func)),
    L(sizeof(struct delayed_work)), L(offsetof(struct delayed_work, rk)),
    L(sizeof(struct rk_initcall)),
    L(sizeof(struct device)), L(offsetof(struct device, name)), L(offsetof(struct device, rk)),
    L(sizeof(struct pci_dev)), L(offsetof(struct pci_dev, vendor)), L(offsetof(struct pci_dev, class)),
    L(offsetof(struct pci_dev, devfn)), L(offsetof(struct pci_dev, irq)), L(offsetof(struct pci_dev, resource)),
    L(offsetof(struct pci_dev, driver)), L(offsetof(struct pci_dev, rk)),
    L(sizeof(struct pci_device_id)), L(sizeof(struct pci_driver)), L(offsetof(struct pci_driver, rk)),
    L(sizeof(struct file)), L(offsetof(struct file, rk)),
    L(offsetof(struct file, f_op)),
    L(sizeof(struct vm_area_struct)), L(offsetof(struct vm_area_struct, vm_page_prot)), L(offsetof(struct vm_area_struct, rk)),
    L(offsetof(struct vm_area_struct, vm_mm)),
    L(sizeof(struct vm_operations_struct)), L(offsetof(struct vm_operations_struct, page_mkwrite)),
    L(sizeof(struct vm_fault)), L(offsetof(struct vm_fault, pfn)),
    L(sizeof(struct file_operations)), L(offsetof(struct file_operations, poll)),
    L(sizeof(poll_table)),
    0xC0FFEE,
};
