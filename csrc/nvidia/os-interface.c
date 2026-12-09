/* rust-os glue for NVIDIA's resource manager: the os_* services RM calls (memory,
 * locks, time, strings, I/O, mappings). Semantics follow kernel-open/nvidia/
 * os-interface.c (MIT/GPL-2.0, NVIDIA); the implementation is ours. */
#include "nv-glue.h"
#include <rustos/fs.h>

NvU64 os_page_size     = PAGE_SIZE;
NvU64 os_max_page_size = PAGE_SIZE << 9;   /* NV_MAX_PAGE_ORDER: 2 MiB */
NvU64 os_page_mask     = ~(NvU64)(PAGE_SIZE - 1);
NvU8  os_page_shift    = PAGE_SHIFT;

/* No confidential computing, dma-buf or IMEX channels. */
NvBool os_cc_enabled = NV_FALSE;
NvBool os_cc_sev_snp_enabled = NV_FALSE;
NvBool os_cc_snp_vtom_enabled = NV_FALSE;
NvBool os_cc_tdx_enabled = NV_FALSE;
NvBool os_cc_sme_enabled = NV_FALSE;
NvBool os_dma_buf_enabled = NV_FALSE;
NvBool os_imex_channel_is_supported = NV_FALSE;

/* ---------------- memory ---------------- */

/* RM allocates large blocks (hundreds of KiB) and also allocates in interrupt
 * handlers. As on Linux: kmalloc up to 128 KiB, vmalloc above when we may sleep.
 * kvfree tells the two apart by address. */
#define KMALLOC_LIMIT (128 * 1024)

NV_STATUS NV_API_CALL os_alloc_mem(void **address, NvU64 size) {
    if (address == NULL) return NV_ERR_INVALID_ARGUMENT;
    *address = NULL;
    if (size > KMALLOC_LIMIT && !nv_may_sleep()) return NV_ERR_NO_MEMORY;
    *address = size <= KMALLOC_LIMIT ? kmalloc(size, GFP_KERNEL) : vmalloc(size);
    return *address ? NV_OK : NV_ERR_NO_MEMORY;
}

void NV_API_CALL os_free_mem(void *address) { kvfree(address); }

void *NV_API_CALL os_mem_copy(void *dst, const void *src, NvU32 length) { return memcpy(dst, src, length); }
void *NV_API_CALL os_mem_set(void *dst, NvU8 c, NvU32 length) { return memset(dst, c, length); }
NvS32 NV_API_CALL os_mem_cmp(const NvU8 *a, const NvU8 *b, NvU32 length) { return memcmp(a, b, length); }

NV_STATUS NV_API_CALL os_memcpy_from_user(void *to, const void *from, NvU32 n) {
    return copy_from_user(to, from, n) ? NV_ERR_INVALID_ADDRESS : NV_OK;
}

NV_STATUS NV_API_CALL os_memcpy_to_user(void *to, const void *from, NvU32 n) {
    return copy_to_user(to, from, n) ? NV_ERR_INVALID_ADDRESS : NV_OK;
}

/* User space is 0x4000_0000..0x80_0000_0000 (src/memory.rs). */
NvU64 NV_API_CALL os_get_max_user_va(void) { return 0x8000000000ULL; }

/* ---------------- strings ---------------- */

char *NV_API_CALL os_string_copy(char *dst, const char *src) { return strcpy(dst, src); }
NvU32 NV_API_CALL os_string_length(const char *str) { return strlen(str); }
NvU32 NV_API_CALL os_strtoul(const char *str, char **endp, NvU32 base) { return (NvU32)simple_strtoul(str, endp, base); }
NvS32 NV_API_CALL os_string_compare(const char *a, const char *b) { return strcmp(a, b); }

NvS32 NV_API_CALL os_snprintf(char *buf, NvU32 size, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, size, fmt, ap);
    va_end(ap);
    return n;
}

NvS32 NV_API_CALL os_vsnprintf(char *buf, NvU32 size, const char *fmt, va_list ap) { return vsnprintf(buf, size, fmt, ap); }

/* ---------------- locks ---------------- */

/* RM's "mutex" is a semaphore of one (it is released by other threads than the
 * taker, which a struct mutex forbids). */
NV_STATUS NV_API_CALL os_alloc_mutex(void **ppMutex) {
    struct semaphore *s = kmalloc(sizeof *s, GFP_KERNEL);
    if (!s) return NV_ERR_NO_MEMORY;
    sema_init(s, 1);
    *ppMutex = s;
    return NV_OK;
}

void NV_API_CALL os_free_mutex(void *pMutex) {
    if (!pMutex) return;
    sema_destroy(pMutex);
    kfree(pMutex);
}

NV_STATUS NV_API_CALL os_acquire_mutex(void *pMutex) {
    if (!nv_may_sleep()) return NV_ERR_INVALID_REQUEST;
    down(pMutex);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_cond_acquire_mutex(void *pMutex) {
    if (!nv_may_sleep()) return NV_ERR_INVALID_REQUEST;
    return down_trylock(pMutex) ? NV_ERR_TIMEOUT_RETRY : NV_OK;
}

void NV_API_CALL os_release_mutex(void *pMutex) { up(pMutex); }

void *NV_API_CALL os_alloc_semaphore(NvU32 initialValue) {
    struct semaphore *s = kmalloc(sizeof *s, GFP_KERNEL);
    if (s) sema_init(s, initialValue);
    return s;
}

void NV_API_CALL os_free_semaphore(void *pSema) {
    if (!pSema) return;
    sema_destroy(pSema);
    kfree(pSema);
}

NV_STATUS NV_API_CALL os_acquire_semaphore(void *pSema) {
    if (!nv_may_sleep()) return NV_ERR_INVALID_REQUEST;
    down(pSema);
    return NV_OK;
}

/* down_trylock never sleeps: allowed in any context. */
NV_STATUS NV_API_CALL os_cond_acquire_semaphore(void *pSema) {
    return down_trylock(pSema) ? NV_ERR_TIMEOUT_RETRY : NV_OK;
}

NV_STATUS NV_API_CALL os_release_semaphore(void *pSema) {
    up(pSema);
    return NV_OK;
}

NvBool NV_API_CALL os_semaphore_may_sleep(void) { return nv_may_sleep(); }

void *NV_API_CALL os_alloc_rwlock(void) {
    struct rw_semaphore *s = kmalloc(sizeof *s, GFP_KERNEL);
    if (s) init_rwsem(s);
    return s;
}

void NV_API_CALL os_free_rwlock(void *pRwLock) {
    if (!pRwLock) return;
    rwsem_destroy(pRwLock);
    kfree(pRwLock);
}

NV_STATUS NV_API_CALL os_acquire_rwlock_read(void *pRwLock) {
    if (!nv_may_sleep()) return NV_ERR_INVALID_REQUEST;
    down_read(pRwLock);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_acquire_rwlock_write(void *pRwLock) {
    if (!nv_may_sleep()) return NV_ERR_INVALID_REQUEST;
    down_write(pRwLock);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_cond_acquire_rwlock_read(void *pRwLock) {
    return down_read_trylock(pRwLock) ? NV_OK : NV_ERR_TIMEOUT_RETRY;
}

NV_STATUS NV_API_CALL os_cond_acquire_rwlock_write(void *pRwLock) {
    return down_write_trylock(pRwLock) ? NV_OK : NV_ERR_TIMEOUT_RETRY;
}

void NV_API_CALL os_release_rwlock_read(void *pRwLock) { up_read(pRwLock); }
void NV_API_CALL os_release_rwlock_write(void *pRwLock) { up_write(pRwLock); }

/* The interrupt state saved by acquire goes back on release; RM gets the old IF bit
 * as its "IRQL". */
typedef struct { spinlock_t lock; unsigned long flags; } os_spinlock_t;

NV_STATUS NV_API_CALL os_alloc_spinlock(void **ppSpinlock) {
    os_spinlock_t *l = kzalloc(sizeof *l, GFP_KERNEL);
    if (!l) return NV_ERR_NO_MEMORY;
    spin_lock_init(&l->lock);
    *ppSpinlock = l;
    return NV_OK;
}

void NV_API_CALL os_free_spinlock(void *pSpinlock) { kfree(pSpinlock); }

NvU64 NV_API_CALL os_acquire_spinlock(void *pSpinlock) {
    os_spinlock_t *l = pSpinlock;
    unsigned long flags;
    spin_lock_irqsave(&l->lock, flags);
    l->flags = flags;
    return flags & (1UL << 9); /* X86_EFLAGS_IF */
}

void NV_API_CALL os_release_spinlock(void *pSpinlock, NvU64 oldIrql) {
    os_spinlock_t *l = pSpinlock;
    unsigned long flags = l->flags;
    l->flags = 0;
    spin_unlock_irqrestore(&l->lock, flags);
}

/* ---------------- time ---------------- */

NV_STATUS NV_API_CALL os_get_system_time(NvU32 *seconds, NvU32 *useconds) {
    u64 ns = ktime_get_real_ns();
    *seconds = (NvU32)(ns / NSEC_PER_SEC);
    *useconds = (NvU32)(ns % NSEC_PER_SEC / NSEC_PER_USEC);
    return NV_OK;
}

/* Our monotonic clock is TSC-based: the "jiffies" and "high resolution" clocks of
 * Linux are the same clock here. */
NvU64 NV_API_CALL os_get_monotonic_time_ns(void) { return ktime_get_ns(); }
NvU64 NV_API_CALL os_get_monotonic_time_ns_hr(void) { return ktime_get_ns(); }
NvU64 NV_API_CALL os_get_monotonic_tick_resolution_ns(void) { return NSEC_PER_USEC; }

/* Busy-waits, like Linux's nv_sleep_us (udelay/mdelay). */
#define NV_MAX_ISR_DELAY_US 20000
#define NV_MAX_ISR_DELAY_MS (NV_MAX_ISR_DELAY_US / 1000)

NV_STATUS NV_API_CALL os_delay_us(NvU32 us) {
    if (in_interrupt() && us > NV_MAX_ISR_DELAY_US) return NV_ERR_GENERIC;
    /* Interrupts on while waiting where Linux would have them on: RM polls for its own
     * ISR's effects (osVerifySystemEnvironment's MSI test at init), and in a system
     * call on CPU 0 the MSI could not arrive otherwise. */
    rk_ndelay_irqs_on((u64)us * 1000);
    return NV_OK;
}

/* Sleeps when it may, else busy-waits (Linux's nv_sleep_ms). */
NV_STATUS NV_API_CALL os_delay(NvU32 ms) {
    if (in_interrupt() && ms > NV_MAX_ISR_DELAY_MS) return NV_ERR_GENERIC;
    if (nv_may_sleep()) msleep(ms);
    else rk_ndelay_irqs_on((u64)ms * 1000000);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_schedule(void) {
    if (!nv_may_sleep()) {
        nv_printf(NV_DBG_ERRORS, "NVRM: os_schedule: Attempted to yield the CPU while in atomic or interrupt context\n");
        return NV_ERR_ILLEGAL_ACTION;
    }
    msleep(1);
    return NV_OK;
}

NvU64 NV_API_CALL os_get_cpu_frequency(void) {
    u64 t0 = __builtin_ia32_rdtsc();
    mdelay(10);
    return (__builtin_ia32_rdtsc() - t0) * 100;
}

/* ---------------- processes and CPUs ---------------- */

NvU32 NV_API_CALL os_get_current_process(void) { return (NvU32)rk_current_pid(); }
void NV_API_CALL os_get_current_process_name(char *buf, NvU32 len) { rk_current_comm(buf, len); }
NvU32 NV_API_CALL os_get_current_process_flags(void) { return 0; } /* no 32-bit compat processes */

NV_STATUS NV_API_CALL os_get_current_thread(NvU64 *threadId) {
    *threadId = in_interrupt() ? 0 : (NvU64)rk_current_pid();
    return NV_OK;
}

/* Everyone is root in rust-os. */
NvBool NV_API_CALL os_is_administrator(void) { return NV_TRUE; }
NV_STATUS NV_API_CALL os_get_euid(NvU32 *pSecToken) { *pSecToken = 0; return NV_OK; }

NvBool NV_API_CALL os_check_access(RsAccessRight accessRight) {
    switch (accessRight) {
    case RS_ACCESS_PERFMON:
    case RS_ACCESS_NICE:
        return NV_TRUE;
    default:
        return NV_FALSE;
    }
}

NvBool NV_API_CALL os_is_init_ns(void) { return NV_TRUE; } /* no namespaces */

NvU32 NV_API_CALL os_get_cpu_number(void) { return (NvU32)smp_processor_id(); }
NvU32 NV_API_CALL os_get_cpu_count(void) { return (NvU32)num_online_cpus(); }

NvBool NV_API_CALL os_is_isr(void) { return in_interrupt(); }

/* ---------------- debugging ---------------- */

extern NvU32 cur_debuglevel;

void NV_API_CALL os_dbg_init(void) {
    NvU32 level;
    if (rm_read_registry_dword(NULL, NULL, "ResmanDebugLevel", &level) == NV_OK && level != (NvU32)~0)
        cur_debuglevel = level;
}

void NV_API_CALL os_dbg_set_level(NvU32 level) {
    nv_printf(NV_DBG_SETUP, "NVRM: Changing debuglevel from 0x%x to 0x%x\n", cur_debuglevel, level);
    cur_debuglevel = level;
}

/* Linux traps only when a kernel debugger is configured; we have none. */
void NV_API_CALL os_dbg_breakpoint(void) {}

void NV_API_CALL os_dump_stack(void) { dump_stack(); }

void NV_API_CALL os_bug_check(NvU32 bugCode, const char *bugCodeStr) {
    panic("NVRM: bug check 0x%x: %s", bugCode, bugCodeStr);
}

/* ---------------- platform ---------------- */

NV_STATUS NV_API_CALL os_get_version_info(os_version_info *info) {
    /* RM wants a Linux version; report the 6.x line it is developed against. */
    info->os_major_version = 6;
    info->os_minor_version = 0;
    info->os_build_number = 0;
    info->os_build_version_str = "rust-os";
    info->os_build_date_plus_str = NULL;
    return NV_OK;
}

NV_STATUS NV_API_CALL os_get_is_openrm(NvBool *bIsOpenRm) { *bIsOpenRm = NV_TRUE; return NV_OK; }
NvBool NV_API_CALL os_is_efi_enabled(void) { return rk_efi_booted(); }
NvBool NV_API_CALL os_is_vgx_hyper(void) { return NV_FALSE; }
NvBool NV_API_CALL os_is_grid_supported(void) { return NV_FALSE; }
NvU32 NV_API_CALL os_get_grid_csp_support(void) { return 0; }
NV_STATUS NV_API_CALL os_device_vm_present(void) { return NV_ERR_NOT_SUPPORTED; }
NvBool NV_API_CALL os_is_nvswitch_present(void) { return NV_FALSE; }
NV_STATUS NV_API_CALL os_get_tegra_platform(NvU32 *mode) { return NV_ERR_NOT_SUPPORTED; }

NV_STATUS NV_API_CALL os_get_random_bytes(NvU8 *bytes, NvU16 numBytes) {
    get_random_bytes(bytes, numBytes);
    return NV_OK;
}

/* ---------------- port I/O and mappings ---------------- */

void NV_API_CALL os_io_write_byte(NvU32 address, NvU8 value) { outb(value, (u16)address); }
void NV_API_CALL os_io_write_word(NvU32 address, NvU16 value) { outw(value, (u16)address); }
void NV_API_CALL os_io_write_dword(NvU32 address, NvU32 value) { outl(value, (u16)address); }
NvU8 NV_API_CALL os_io_read_byte(NvU32 address) { return inb((u16)address); }
NvU16 NV_API_CALL os_io_read_word(NvU32 address) { return inw((u16)address); }
NvU32 NV_API_CALL os_io_read_dword(NvU32 address) { return inl((u16)address); }

/* The legacy first megabyte (interrupt vectors, BIOS data area, VGA hole, option and
 * system ROMs): RM's VBIOS emulator maps it, cached, when the GPU is the boot display
 * (vbioscall.c). Linux hands out its direct mapping for the ISA range instead of an
 * ioremap; so do we, since our ioremap refuses the RAM in there. */
#define NV_LOW_MEG (1ULL << 20)

static bool nv_is_low_meg_mapping(const void *addr) {
    const u8 *base = phys_to_virt(0);
    return (const u8 *)addr >= base && (const u8 *)addr < base + NV_LOW_MEG;
}

void *NV_API_CALL os_map_kernel_space(NvU64 start, NvU64 size_bytes, NvU32 mode) {
    if (start + size_bytes <= NV_LOW_MEG && size_bytes != 0) {
        if (mode != NV_MEMORY_CACHED) {
            nv_printf(NV_DBG_ERRORS, "NVRM: os_map_kernel_space: won't map address 0x%llx UC!\n", start);
            return NULL;
        }
        return phys_to_virt(start);
    }
    if (!nv_may_sleep()) {
        nv_printf(NV_DBG_ERRORS, "NVRM: os_map_kernel_space: can't map 0x%llx, invalid context!\n", start);
        return NULL;
    }
    switch (mode) {
    case NV_MEMORY_CACHED: return ioremap_cache(start, size_bytes);
    case NV_MEMORY_WRITECOMBINED: return ioremap_wc(start, size_bytes);
    case NV_MEMORY_UNCACHED:
    case NV_MEMORY_DEFAULT: return ioremap(start, size_bytes);
    default:
        nv_printf(NV_DBG_ERRORS, "NVRM: os_map_kernel_space: unsupported mode!\n");
        return NULL;
    }
}

void NV_API_CALL os_unmap_kernel_space(void *addr, NvU64 size_bytes) {
    if (nv_is_low_meg_mapping(addr)) return;
    iounmap(addr);
}

/* x86 caches are coherent with PCIe DMA: nothing to flush (as Linux on x86). */
NV_STATUS NV_API_CALL os_flush_cpu_cache_all(void) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL os_flush_user_cache(void) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL os_flush_cpu_write_combine_buffer(void) { __asm__ __volatile__("sfence" ::: "memory"); }

/* ---------------- registry ---------------- */

/* Module parameters (nv-reg.h's NVreg_* defaults) into RM's registry. There is no
 * command line for them yet. */
NV_STATUS NV_API_CALL os_registry_init(void) {
    extern char *NVreg_RmMsg, *NVreg_RegistryDwords;
    extern nv_parm_t nv_parms[];
    if (NVreg_RmMsg) rm_write_registry_string(NULL, NULL, "RmMsg", NVreg_RmMsg, strlen(NVreg_RmMsg));
    rm_parse_option_string(NULL, NVreg_RegistryDwords);
    for (nv_parm_t *e = nv_parms; e->name; e++)
        rm_write_registry_dword(NULL, NULL, e->name, *e->data);
    return NV_OK;
}

/* ---------------- wait queues ---------------- */

/* RM's one-shot "wait until woken" objects: a completion, as on Linux. A wake-up
 * releases every waiter, present and future. */
struct os_wait_queue { struct completion q; };

NV_STATUS NV_API_CALL os_alloc_wait_queue(os_wait_queue **wq) {
    *wq = kmalloc(sizeof **wq, GFP_KERNEL);
    if (!*wq) return NV_ERR_NO_MEMORY;
    init_completion(&(*wq)->q);
    return NV_OK;
}

void NV_API_CALL os_free_wait_queue(os_wait_queue *wq) {
    if (!wq) return;
    destroy_completion(&wq->q);
    kfree(wq);
}

void NV_API_CALL os_wait_uninterruptible(os_wait_queue *wq) { wait_for_completion(&wq->q); }
void NV_API_CALL os_wait_interruptible(os_wait_queue *wq) { (void)wait_for_completion_interruptible(&wq->q); }
void NV_API_CALL os_wake_up(os_wait_queue *wq) { complete_all(&wq->q); }

/* ---------------- process identity ---------------- */

/* RM records which process allocated a client (for accounting and logs) with a
 * reference to its thread group. Linux holds a struct pid; we have one PID namespace
 * and no PID reuse while RM can see it, so the number itself will do. */
struct nv_pid_info { pid_t tgid; };

void *NV_API_CALL os_get_pid_info(void) {
    struct nv_pid_info *p = kmalloc(sizeof *p, GFP_KERNEL);
    if (p) p->tgid = rk_current_pid();
    return p;
}

void NV_API_CALL os_put_pid_info(void *pid_info) { kfree(pid_info); }

NV_STATUS NV_API_CALL os_find_ns_pid(void *pid_info, NvU32 *ns_pid) {
    if (pid_info == NULL || ns_pid == NULL) return NV_ERR_INVALID_ARGUMENT;
    *ns_pid = (NvU32)((struct nv_pid_info *)pid_info)->tgid;
    return *ns_pid ? NV_OK : NV_ERR_OBJECT_NOT_FOUND;
}
