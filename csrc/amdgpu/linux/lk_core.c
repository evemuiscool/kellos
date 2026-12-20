// SPDX-License-Identifier: GPL-2.0
/*
 * Starting the Linux side of the glue, and what belongs to no other file: per-CPU
 * areas, CPU identification, the FPU, user access from assembly, module parameters.
 *
 * kellos_linux_start() (called by csrc/amdgpu/shim.c in a kernel thread) sets up the
 * pieces in dependency order and then runs Linux's initcalls level by level, as
 * do_initcalls() would: dma-buf, the DRM core, then the PCI drivers, which probe.
 */
#include <linux/init.h>
#include <linux/moduleparam.h>
#include <linux/percpu.h>
#include <linux/kernel_stat.h>
#include <linux/context_tracking.h>
#include <linux/ktime.h>
#include <linux/slab.h>
#include <linux/radix-tree.h>
#include <linux/mm.h>
#include <linux/io.h>
#include <asm/cpu.h>
#include <asm/processor.h>
#include <asm/cpufeature.h>
#include <asm/current.h>
#include <asm/fpu/api.h>
#include <asm/set_memory.h>
#include <asm/topology.h>
#include "lk.h"

/* ---------------------------------------------------------------- per-CPU data */

/* Static per-CPU data only (nothing linked in calls alloc_percpu): the section
 * linux_percpu is CPU 0's copy, the others are copies of it as linked. */
extern char kellos_linux_percpu_start[], kellos_linux_percpu_end[];
unsigned long __per_cpu_offset[NR_CPUS] __read_mostly;
DEFINE_PER_CPU_ALIGNED(struct pcpu_hot, pcpu_hot);
DEFINE_PER_CPU_READ_MOSTLY(struct cpuinfo_x86, cpu_info);
DEFINE_PER_CPU(struct context_tracking, context_tracking);

void lk_percpu_init(void)
{
	unsigned long size = kellos_linux_percpu_end - kellos_linux_percpu_start;
	int cpu, n = kl_num_cpus();

	if (n > NR_CPUS)
		kl_panic("kellos: more CPUs than the Linux code was built for");
	for (cpu = 1; cpu < n; cpu++) {
		char *copy = kl_vmalloc(size);      /* page aligned: keeps any alignment */

		if (!copy)
			kl_panic("kellos: no memory for Linux per-CPU data");
		memcpy(copy, kellos_linux_percpu_start, size);
		__per_cpu_offset[cpu] = copy - kellos_linux_percpu_start;
	}
}

/* ---------------------------------------------------------------- the CPU */

struct cpuinfo_x86 boot_cpu_data __read_mostly;
unsigned int __num_cores_per_package __ro_after_init = 1;

void lk_cpu_init(void)
{
	struct cpuinfo_x86 *c = &boot_cpu_data;
	u32 a, b, cx, d, vendor[3], max, ext;
	int cpu, n = kl_num_cpus();

	cpuid(0, &max, &vendor[0], &vendor[2], &vendor[1]);
	memcpy(c->x86_vendor_id, vendor, 12);
	c->cpuid_level = max;
	c->x86_vendor = !memcmp(vendor, "AuthenticAMD", 12) ? X86_VENDOR_AMD :
			!memcmp(vendor, "HygonGenuine", 12) ? X86_VENDOR_HYGON :
			!memcmp(vendor, "GenuineIntel", 12) ? X86_VENDOR_INTEL : X86_VENDOR_UNKNOWN;
	cpuid(1, &a, &b, &cx, &d);
	c->x86 = x86_family(a);
	c->x86_model = x86_model(a);
	c->x86_stepping = x86_stepping(a);
	c->x86_capability[CPUID_1_EDX] = d;
	c->x86_capability[CPUID_1_ECX] = cx;
	c->x86_clflush_size = ((b >> 8) & 0xff) * 8;
	c->x86_cache_alignment = c->x86_clflush_size;
	if (max >= 7) {
		cpuid_count(7, 0, &a, &b, &cx, &d);
		c->x86_capability[CPUID_7_0_EBX] = b;
		c->x86_capability[CPUID_7_ECX] = cx;
		c->x86_capability[CPUID_7_EDX] = d;
	}
	c->x86_phys_bits = 36;
	c->x86_virt_bits = 48;
	ext = cpuid_eax(0x80000000);
	if (ext >= 0x80000001) {
		cpuid(0x80000001, &a, &b, &cx, &d);
		c->x86_capability[CPUID_8000_0001_EDX] = d;
		c->x86_capability[CPUID_8000_0001_ECX] = cx;
	}
	if (ext >= 0x80000008) {
		cpuid(0x80000008, &a, &b, &cx, &d);
		c->x86_phys_bits = a & 0xff;
		c->x86_virt_bits = (a >> 8) & 0xff;
		c->x86_capability[CPUID_8000_0008_EBX] = b;
	}
	/* Kellos saves FXSAVE state only, and turns these on for nobody. */
	clear_bit(X86_FEATURE_XSAVE, (unsigned long *)c->x86_capability);
	clear_bit(X86_FEATURE_OSXSAVE, (unsigned long *)c->x86_capability);
	clear_bit(X86_FEATURE_AVX, (unsigned long *)c->x86_capability);
	clear_bit(X86_FEATURE_AVX2, (unsigned long *)c->x86_capability);
	clear_bit(X86_FEATURE_AVX512F, (unsigned long *)c->x86_capability);
	clear_bit(X86_FEATURE_SMAP, (unsigned long *)c->x86_capability);
	clear_bit(X86_FEATURE_PCID, (unsigned long *)c->x86_capability);
	__num_cores_per_package = n;
	for (cpu = 0; cpu < n; cpu++) {
		struct cpuinfo_x86 *ci = &per_cpu(cpu_info, cpu);

		*ci = *c;
		ci->cpu_index = cpu;
		ci->topo.core_id = cpu;
	}
}

void kernel_fpu_begin_mask(unsigned int kfpu_mask)
{
	kl_kernel_fpu_begin();
	if (kfpu_mask & KFPU_MXCSR)
		asm volatile ("ldmxcsr %0" : : "m" ((u32){ MXCSR_DEFAULT }));
	if (kfpu_mask & KFPU_387)
		asm volatile ("fninit");
}

void kernel_fpu_end(void) { kl_kernel_fpu_end(); }

int set_pages_wb(struct page *page, int numpages)
{
	return kl_set_memory_cache(page_to_phys(page), numpages, KL_CACHE_WB);
}

/* ---------------------------------------------------------------- get_user, put_user */

/*
 * get_user() and put_user() call these with their own register convention and expect
 * every other register to survive:
 *   __get_user_N: user pointer in rax; returns 0/-EFAULT in eax, the value in rdx
 *   __put_user_N: user pointer in rcx, value in rax; returns 0/-EFAULT in ecx
 */
static __used unsigned long lk_get_user(const void *p, unsigned long n, long *err)
{
	unsigned long v = 0;

	*err = kl_copy_from_user(&v, p, n) ? -EFAULT : 0;
	return *err ? 0 : v;
}

static __used long lk_put_user(void *p, unsigned long v, unsigned long n)
{
	return kl_copy_to_user(p, &v, n) ? -EFAULT : 0;
}

#define LK_SAVE	 "push %rcx\n push %rsi\n push %rdi\n push %r8\n push %r9\n push %r10\n push %r11\n push %rbp\n mov %rsp, %rbp\n"
#define LK_REST	 "mov %rbp, %rsp\n pop %rbp\n pop %r11\n pop %r10\n pop %r9\n pop %r8\n pop %rdi\n pop %rsi\n pop %rcx\n"
#define LK_GET_USER(n)									\
asm(".pushsection .text\n .globl __get_user_" #n "\n .type __get_user_" #n ", @function\n"	\
    "__get_user_" #n ":\n" LK_SAVE							\
    "sub $16, %rsp\n and $-16, %rsp\n"							\
    "mov %rax, %rdi\n mov $" #n ", %esi\n mov %rsp, %rdx\n call lk_get_user\n"	\
    "mov %rax, %rdx\n mov (%rsp), %rax\n" LK_REST "ret\n .popsection")
LK_GET_USER(1);
LK_GET_USER(2);
LK_GET_USER(4);
LK_GET_USER(8);

#define LK_PUT_USER(n)									\
asm(".pushsection .text\n .globl __put_user_" #n "\n .type __put_user_" #n ", @function\n"	\
    "__put_user_" #n ":\n push %rax\n push %rdx\n" LK_SAVE				\
    "and $-16, %rsp\n"									\
    "mov %rcx, %rdi\n mov %rax, %rsi\n mov $" #n ", %edx\n call lk_put_user\n"	\
    LK_REST "mov %rax, %rcx\n pop %rdx\n pop %rax\n ret\n .popsection")
LK_PUT_USER(1);
LK_PUT_USER(2);
LK_PUT_USER(4);
LK_PUT_USER(8);

/* ---------------------------------------------------------------- odds and ends */

ktime_t ktime_add_safe(const ktime_t lhs, const ktime_t rhs)
{
	ktime_t res = ktime_add_unsafe(lhs, rhs);

	/* As Linux: KTIME_SEC_MAX rather than overflowing into the past. */
	if (res < 0 || res < lhs || res < rhs)
		res = ktime_set(KTIME_SEC_MAX, 0);
	return res;
}

/* Module parameters keep their defaults: nothing parses a command line for them. */
const struct kernel_param_ops param_ops_int = {}, param_ops_uint = {}, param_ops_hexint = {},
	param_ops_ulong = {}, param_ops_ullong = {}, param_ops_bool = {}, param_ops_bint = {},
	param_ops_charp = {}, param_ops_string = {};

/* ---------------------------------------------------------------- start */

/* Every .initcall section, sorted by level (tools/build-amdgpu.sh's link script). */
extern initcall_entry_t kellos_linux_initcalls_start[], kellos_linux_initcalls_end[];

int kellos_linux_start(void)
{
	initcall_entry_t *e;
	int failed = 0;

	lk_percpu_init();
	lk_cpu_init();
	lk_mem_init();
	radix_tree_init();            /* xarray and idr nodes (start_kernel does it) */
	lk_sched_init();
	lk_time_init();
	lk_wq_init();
	lk_rcu_init();
	lk_pci_init();
	for (e = kellos_linux_initcalls_start; e < kellos_linux_initcalls_end; e++) {
		int r = initcall_from_entry(e)();

		if (r && r != -ENODEV) {
			pr_err("kellos: Linux initcall %ps failed: %d\n", initcall_from_entry(e), r);
			failed++;
		}
	}
	return failed;
}
