// SPDX-License-Identifier: GPL-2.0-only
/*
 * Coverage hooks for kcov (src/kcov.rs, docs/syzkaller.md).
 *
 * With KELLOS_KCOV the compilers put a call to __sanitizer_cov_trace_pc() into every
 * basic block and to __sanitizer_cov_trace_*cmp*() before every comparison. These are
 * in C because rustc has no way to leave one function uninstrumented, and an
 * instrumented hook would call itself.
 *
 * The hooks run everywhere: before the GDT is loaded, in interrupt handlers, inside
 * every lock. They touch only this CPU's slot and the buffer it points to.
 */
#ifdef KELLOS_KCOV

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long u64;

/* The hooks must not be instrumented, nor carry stack canaries (they are hot). */
#define HOOK __attribute__((no_sanitize_coverage, no_stack_protector, used))
#define HOOK_INLINE static inline __attribute__((always_inline, no_sanitize_coverage))

enum { KCOV_OFF = 0, KCOV_PC = 1, KCOV_CMP = 2 };
#define KCOV_CMP_CONST 1
#define KCOV_CMP_SIZE(n) ((n) << 1)

/* Layout shared with src/kcov.rs (struct Slot). */
struct kcov_slot {
	u32 mode;
	u64 *area;
	u64 size;		/* in u64s, with the count in area[0] */
	const u32 *irq_depth;	/* this CPU's counters (sync/percpu.rs) */
	const u32 *softirq_depth;
} __attribute__((aligned(64)));

struct kcov_slot kcov_slots[64];

#define CPU_SELECTOR 0x38	/* gdt::CPU_SELECTOR; src/kcov.rs checks it */

/* percpu::cpu_id(): 0 until this CPU has its own GDT. */
HOOK_INLINE struct kcov_slot *this_slot(void)
{
	u32 id = 0;

	asm("lsl %1, %0" : "+r"(id) : "r"((u32)CPU_SELECTOR) : "cc");
	return &kcov_slots[id & 63];
}

/* Only what the task itself does counts, not the interrupts that hit it. */
HOOK_INLINE int tracing(const struct kcov_slot *s, u32 mode)
{
	return __builtin_expect(__atomic_load_n(&s->mode, __ATOMIC_RELAXED) == mode, 0) &&
	       !__atomic_load_n(s->irq_depth, __ATOMIC_RELAXED) &&
	       !__atomic_load_n(s->softirq_depth, __ATOMIC_RELAXED);
}

HOOK void __sanitizer_cov_trace_pc(void)
{
	struct kcov_slot *s = this_slot();
	u64 n;

	if (!tracing(s, KCOV_PC))
		return;
	/* User space can write area[0]: read it once and check it. */
	n = __atomic_load_n(&s->area[0], __ATOMIC_RELAXED);
	if (n >= s->size - 1)
		return;
	/* The count first: an interrupt in between must not write the same entry. */
	__atomic_store_n(&s->area[0], n + 1, __ATOMIC_RELAXED);
	__atomic_store_n(&s->area[n + 1], (u64)__builtin_return_address(0), __ATOMIC_RELAXED);
}

HOOK_INLINE void trace_cmp(u64 type, u64 a, u64 b, u64 ip)
{
	struct kcov_slot *s = this_slot();
	u64 n, *rec;

	if (!tracing(s, KCOV_CMP))
		return;
	n = __atomic_load_n(&s->area[0], __ATOMIC_RELAXED);
	if (n >= (s->size - 1) / 4)
		return;
	__atomic_store_n(&s->area[0], n + 1, __ATOMIC_RELAXED);
	rec = &s->area[1 + n * 4];
	rec[0] = type;
	rec[1] = a;
	rec[2] = b;
	rec[3] = ip;
}

#define RET ((u64)__builtin_return_address(0))
#define CMP(name, type, flags) \
	HOOK void __sanitizer_cov_trace_##name(type a, type b) { trace_cmp(flags, a, b, RET); }

CMP(cmp1, u8, KCOV_CMP_SIZE(0))
CMP(cmp2, u16, KCOV_CMP_SIZE(1))
CMP(cmp4, u32, KCOV_CMP_SIZE(2))
CMP(cmp8, u64, KCOV_CMP_SIZE(3))
CMP(const_cmp1, u8, KCOV_CMP_SIZE(0) | KCOV_CMP_CONST)
CMP(const_cmp2, u16, KCOV_CMP_SIZE(1) | KCOV_CMP_CONST)
CMP(const_cmp4, u32, KCOV_CMP_SIZE(2) | KCOV_CMP_CONST)
CMP(const_cmp8, u64, KCOV_CMP_SIZE(3) | KCOV_CMP_CONST)

/* cases: [count, bits of the value, case 0, case 1, ...] */
HOOK void __sanitizer_cov_trace_switch(u64 val, u64 *cases)
{
	u64 i, type, ip = RET;

	switch (cases[1]) {
	case 8: type = KCOV_CMP_SIZE(0); break;
	case 16: type = KCOV_CMP_SIZE(1); break;
	case 32: type = KCOV_CMP_SIZE(2); break;
	case 64: type = KCOV_CMP_SIZE(3); break;
	default: return;
	}
	for (i = 0; i < cases[0]; i++)
		trace_cmp(type | KCOV_CMP_CONST, cases[i + 2], val, ip);
}

#endif
