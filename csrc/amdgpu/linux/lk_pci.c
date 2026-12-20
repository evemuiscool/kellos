// SPDX-License-Identifier: GPL-2.0
/*
 * PCI for Linux code on kellos: a Linux struct pci_dev for every PCI function kellos
 * found (with its bus, bridge and BARs filled in from kellos's view and the config
 * space), Linux PCI drivers matched and probed against them, and interrupts through
 * kellos's MSI/MSI-X/INTx support.
 */
#include <linux/pci.h>
#include <linux/bitfield.h>
#include <linux/interrupt.h>
#include <linux/irq.h>
#include <linux/irqdomain.h>
#include <linux/kthread.h>
#include <linux/slab.h>
#include <linux/io.h>
#include <asm/pci.h>
#include "lk.h"

struct lk_pci {
	struct pci_dev pdev;
	void *kdev;                       /* kellos's struct pci_dev */
	char name[16];
};

const struct bus_type pci_bus_type = { .name = "pci" };
static struct pci_sysdata lk_sysdata = { .domain = 0, .node = NUMA_NO_NODE };
static struct lk_pci *lk_devs;
static int lk_ndevs;
static struct pci_bus *lk_buses[256];

static inline struct lk_pci *lk_pci(const struct pci_dev *p) { return container_of(p, struct lk_pci, pdev); }

void *lk_pci_kdev(struct device *dev)
{
	return dev->bus == &pci_bus_type ? lk_pci(to_pci_dev(dev))->kdev : NULL;
}

/* ---------------------------------------------------------------- config space */

int pci_read_config_byte(const struct pci_dev *dev, int where, u8 *val)
{
	unsigned int v = ~0;
	int r = kl_pci_read(lk_pci(dev)->kdev, where, 1, &v);

	*val = v;
	return r;
}

int pci_read_config_word(const struct pci_dev *dev, int where, u16 *val)
{
	unsigned int v = ~0;
	int r = kl_pci_read(lk_pci(dev)->kdev, where, 2, &v);

	*val = v;
	return r;
}

int pci_read_config_dword(const struct pci_dev *dev, int where, u32 *val)
{
	unsigned int v = ~0;
	int r = kl_pci_read(lk_pci(dev)->kdev, where, 4, &v);

	*val = v;
	return r;
}

int pci_write_config_byte(const struct pci_dev *dev, int where, u8 val) { return kl_pci_write(lk_pci(dev)->kdev, where, 1, val); }
int pci_write_config_word(const struct pci_dev *dev, int where, u16 val) { return kl_pci_write(lk_pci(dev)->kdev, where, 2, val); }
int pci_write_config_dword(const struct pci_dev *dev, int where, u32 val) { return kl_pci_write(lk_pci(dev)->kdev, where, 4, val); }

u8 pci_find_capability(struct pci_dev *dev, int cap)
{
	u16 status;
	u8 pos;
	int ttl = 48;

	pci_read_config_word(dev, PCI_STATUS, &status);
	if (!(status & PCI_STATUS_CAP_LIST))
		return 0;
	pci_read_config_byte(dev, PCI_CAPABILITY_LIST, &pos);
	while (ttl-- && pos >= 0x40) {
		u16 ent;

		pos &= ~3;
		pci_read_config_word(dev, pos, &ent);
		if ((ent & 0xff) == 0xff)
			break;
		if ((ent & 0xff) == cap)
			return pos;
		pos = ent >> 8;
	}
	return 0;
}

u16 pci_find_ext_capability(struct pci_dev *dev, int cap)
{
	int pos = PCI_CFG_SPACE_SIZE, ttl = (PCI_CFG_SPACE_EXP_SIZE - PCI_CFG_SPACE_SIZE) / 8;
	u32 header;

	if (dev->cfg_size <= PCI_CFG_SPACE_SIZE)
		return 0;
	if (pci_read_config_dword(dev, pos, &header) || !header || header == ~0U)
		return 0;
	while (ttl-- > 0) {
		if (PCI_EXT_CAP_ID(header) == cap)
			return pos;
		pos = PCI_EXT_CAP_NEXT(header);
		if (pos < PCI_CFG_SPACE_SIZE || pci_read_config_dword(dev, pos, &header))
			break;
	}
	return 0;
}

int pcie_capability_read_word(struct pci_dev *dev, int pos, u16 *val)
{
	*val = 0;
	if (!pci_is_pcie(dev))
		return PCIBIOS_DEVICE_NOT_FOUND;
	return pci_read_config_word(dev, pci_pcie_cap(dev) + pos, val);
}

int pcie_capability_read_dword(struct pci_dev *dev, int pos, u32 *val)
{
	*val = 0;
	if (!pci_is_pcie(dev))
		return PCIBIOS_DEVICE_NOT_FOUND;
	return pci_read_config_dword(dev, pci_pcie_cap(dev) + pos, val);
}

int pcie_capability_clear_and_set_word_unlocked(struct pci_dev *dev, int pos, u16 clear, u16 set)
{
	u16 val;
	int r;

	if (!pci_is_pcie(dev))
		return PCIBIOS_DEVICE_NOT_FOUND;
	r = pci_read_config_word(dev, pci_pcie_cap(dev) + pos, &val);
	if (r)
		return r;
	return pci_write_config_word(dev, pci_pcie_cap(dev) + pos, (val & ~clear) | set);
}

/* ---------------------------------------------------------------- PCIe link */

/* drivers/pci/pci.h's (private there). */
#define PCIE_SPEED2MBS_ENC(speed) \
	((speed) == PCIE_SPEED_64_0GT ? 64000 : \
	 (speed) == PCIE_SPEED_32_0GT ? 32000 * 128 / 130 : \
	 (speed) == PCIE_SPEED_16_0GT ? 16000 * 128 / 130 : \
	 (speed) == PCIE_SPEED_8_0GT ? 8000 * 128 / 130 : \
	 (speed) == PCIE_SPEED_5_0GT ? 5000 * 8 / 10 : \
	 (speed) == PCIE_SPEED_2_5GT ? 2500 * 8 / 10 : 0)

static const unsigned char lk_link_speed[] = {
	PCI_SPEED_UNKNOWN, PCIE_SPEED_2_5GT, PCIE_SPEED_5_0GT, PCIE_SPEED_8_0GT,
	PCIE_SPEED_16_0GT, PCIE_SPEED_32_0GT, PCIE_SPEED_64_0GT, PCI_SPEED_UNKNOWN,
	PCI_SPEED_UNKNOWN, PCI_SPEED_UNKNOWN, PCI_SPEED_UNKNOWN, PCI_SPEED_UNKNOWN,
	PCI_SPEED_UNKNOWN, PCI_SPEED_UNKNOWN, PCI_SPEED_UNKNOWN, PCI_SPEED_UNKNOWN,
};

enum pci_bus_speed pcie_get_speed_cap(struct pci_dev *dev)
{
	u32 lnkcap2, lnkcap;

	pcie_capability_read_dword(dev, PCI_EXP_LNKCAP2, &lnkcap2);
	if (lnkcap2) {
		if (lnkcap2 & PCI_EXP_LNKCAP2_SLS_64_0GB) return PCIE_SPEED_64_0GT;
		if (lnkcap2 & PCI_EXP_LNKCAP2_SLS_32_0GB) return PCIE_SPEED_32_0GT;
		if (lnkcap2 & PCI_EXP_LNKCAP2_SLS_16_0GB) return PCIE_SPEED_16_0GT;
		if (lnkcap2 & PCI_EXP_LNKCAP2_SLS_8_0GB) return PCIE_SPEED_8_0GT;
		if (lnkcap2 & PCI_EXP_LNKCAP2_SLS_5_0GB) return PCIE_SPEED_5_0GT;
		if (lnkcap2 & PCI_EXP_LNKCAP2_SLS_2_5GB) return PCIE_SPEED_2_5GT;
		return PCI_SPEED_UNKNOWN;
	}
	pcie_capability_read_dword(dev, PCI_EXP_LNKCAP, &lnkcap);
	switch (lnkcap & PCI_EXP_LNKCAP_SLS) {
	case PCI_EXP_LNKCAP_SLS_5_0GB: return PCIE_SPEED_5_0GT;
	case PCI_EXP_LNKCAP_SLS_2_5GB: return PCIE_SPEED_2_5GT;
	default: return PCI_SPEED_UNKNOWN;
	}
}

enum pcie_link_width pcie_get_width_cap(struct pci_dev *dev)
{
	u32 lnkcap;

	pcie_capability_read_dword(dev, PCI_EXP_LNKCAP, &lnkcap);
	return lnkcap ? FIELD_GET(PCI_EXP_LNKCAP_MLW, lnkcap) : PCIE_LNK_WIDTH_UNKNOWN;
}

u32 pcie_bandwidth_available(struct pci_dev *dev, struct pci_dev **limiting_dev,
			     enum pci_bus_speed *speed, enum pcie_link_width *width)
{
	u32 bw = 0;

	if (speed)
		*speed = PCI_SPEED_UNKNOWN;
	if (width)
		*width = PCIE_LNK_WIDTH_UNKNOWN;
	while (dev) {
		u16 lnksta;
		enum pci_bus_speed s;
		enum pcie_link_width w;
		u32 b;

		pcie_capability_read_word(dev, PCI_EXP_LNKSTA, &lnksta);
		s = lk_link_speed[lnksta & PCI_EXP_LNKSTA_CLS];
		w = FIELD_GET(PCI_EXP_LNKSTA_NLW, lnksta);
		b = w * PCIE_SPEED2MBS_ENC(s);
		if (b && (!bw || b < bw)) {
			bw = b;
			if (limiting_dev)
				*limiting_dev = dev;
			if (speed)
				*speed = s;
			if (width)
				*width = w;
		}
		dev = pci_upstream_bridge(dev);
	}
	return bw;
}


int pcie_get_mps(struct pci_dev *dev)
{
	u16 ctl;

	pcie_capability_read_word(dev, PCI_EXP_DEVCTL, &ctl);
	return 128 << FIELD_GET(PCI_EXP_DEVCTL_PAYLOAD, ctl);
}

bool pcie_aspm_enabled(struct pci_dev *pdev) { return false; }
int pci_enable_atomic_ops_to_root(struct pci_dev *dev, u32 cap_mask) { return -EINVAL; }

/* ---------------------------------------------------------------- device control */

int pci_enable_device(struct pci_dev *dev) { return kl_pci_enable(lk_pci(dev)->kdev); }
void pci_disable_device(struct pci_dev *dev) { kl_pci_disable(lk_pci(dev)->kdev); }
void pci_set_master(struct pci_dev *dev) { kl_pci_set_master(lk_pci(dev)->kdev, 1); }
void pci_clear_master(struct pci_dev *dev) { kl_pci_set_master(lk_pci(dev)->kdev, 0); }

bool pci_device_is_present(struct pci_dev *pdev)
{
	u32 v;

	return !pci_read_config_dword(pdev, PCI_VENDOR_ID, &v) && v != ~0U && (v & 0xffff) != 0xffff;
}

int pci_set_power_state(struct pci_dev *dev, pci_power_t state) { return 0; }
int pci_wake_from_d3(struct pci_dev *dev, bool enable) { return 0; }
void pci_ignore_hotplug(struct pci_dev *dev) { }
int pci_wait_for_pending_transaction(struct pci_dev *dev) { return 1; }
void pci_restore_msi_state(struct pci_dev *dev) { }
int pci_save_state(struct pci_dev *dev) { return 0; }
void pci_restore_state(struct pci_dev *dev) { }
struct pci_saved_state *pci_store_saved_state(struct pci_dev *dev) { return NULL; }
int pci_load_saved_state(struct pci_dev *dev, struct pci_saved_state *state) { return state ? -EINVAL : 0; }
int pci_reset_function(struct pci_dev *dev) { return -ENOTTY; }

/* Resizable BARs: not offered (the BARs stay as the firmware sized them). */
u32 pci_rebar_get_possible_sizes(struct pci_dev *pdev, int bar) { return 0; }
int pci_resize_resource(struct pci_dev *dev, int i, int size, int exclude_bars) { return -ENOTSUPP; }
void pci_release_resource(struct pci_dev *dev, int resno) { }
void pci_assign_unassigned_bus_resources(struct pci_bus *bus) { }
struct resource *pci_bus_resource_n(const struct pci_bus *bus, int n) { return NULL; }

void __iomem *pci_map_rom(struct pci_dev *pdev, size_t *size)
{
	struct resource *res = &pdev->resource[PCI_ROM_RESOURCE];
	void __iomem *rom;
	u32 bar;

	if (!res->start || !resource_size(res))
		return NULL;
	pci_read_config_dword(pdev, pdev->rom_base_reg, &bar);
	pci_write_config_dword(pdev, pdev->rom_base_reg, bar | PCI_ROM_ADDRESS_ENABLE);
	rom = ioremap(res->start, resource_size(res));
	if (!rom)
		return NULL;
	if (readw(rom) != 0xaa55) {
		pci_info(pdev, "Invalid PCI ROM header signature: expecting 0xaa55, got %#06x\n", readw(rom));
		iounmap(rom);
		pci_write_config_dword(pdev, pdev->rom_base_reg, bar & ~PCI_ROM_ADDRESS_ENABLE);
		return NULL;
	}
	*size = resource_size(res);
	return rom;
}

void pci_unmap_rom(struct pci_dev *pdev, void __iomem *rom)
{
	u32 bar;

	iounmap(rom);
	pci_read_config_dword(pdev, pdev->rom_base_reg, &bar);
	pci_write_config_dword(pdev, pdev->rom_base_reg, bar & ~PCI_ROM_ADDRESS_ENABLE);
}

/* ---------------------------------------------------------------- lookup */

static struct pci_dev *lk_next(struct pci_dev *from)
{
	int i = from ? lk_pci(from) - lk_devs + 1 : 0;

	return i < lk_ndevs ? &lk_devs[i].pdev : NULL;
}

struct pci_dev *pci_get_class(unsigned int class, struct pci_dev *from)
{
	struct pci_dev *d = from;

	while ((d = lk_next(d)))
		if (d->class == class)
			return d;
	return NULL;
}

struct pci_dev *pci_get_device(unsigned int vendor, unsigned int device, struct pci_dev *from)
{
	struct pci_dev *d = from;

	while ((d = lk_next(d)))
		if ((vendor == PCI_ANY_ID || d->vendor == vendor) && (device == PCI_ANY_ID || d->device == device))
			return d;
	return NULL;
}

struct pci_dev *pci_get_domain_bus_and_slot(int domain, unsigned int bus, unsigned int devfn)
{
	struct pci_dev *d = NULL;

	while ((d = lk_next(d)))
		if (pci_domain_nr(d->bus) == domain && d->bus->number == bus && d->devfn == devfn)
			return d;
	return NULL;
}

struct pci_dev *pci_dev_get(struct pci_dev *dev) { return dev; }
void pci_dev_put(struct pci_dev *dev) { }

/* ---------------------------------------------------------------- drivers */

static const struct pci_device_id *lk_match(const struct pci_device_id *ids, struct pci_dev *dev)
{
	for (; ids && (ids->vendor || ids->subvendor || ids->class_mask); ids++)
		if ((ids->vendor == PCI_ANY_ID || ids->vendor == dev->vendor) &&
		    (ids->device == PCI_ANY_ID || ids->device == dev->device) &&
		    (ids->subvendor == PCI_ANY_ID || ids->subvendor == dev->subsystem_vendor) &&
		    (ids->subdevice == PCI_ANY_ID || ids->subdevice == dev->subsystem_device) &&
		    !((ids->class ^ dev->class) & ids->class_mask))
			return ids;
	return NULL;
}

int __pci_register_driver(struct pci_driver *drv, struct module *owner, const char *mod_name)
{
	int i, found = 0;

	drv->driver.name = drv->name;
	drv->driver.bus = &pci_bus_type;
	if (!kl_driver_allowed(drv->name))
		return 0;
	for (i = 0; i < lk_ndevs; i++) {
		struct pci_dev *dev = &lk_devs[i].pdev;
		const struct pci_device_id *id;
		int r;

		if (dev->driver || !(id = lk_match(drv->id_table, dev)))
			continue;
		found++;
		dev->driver = drv;
		dev->dev.driver = &drv->driver;
		pci_info(dev, "probing with %s\n", drv->name);
		r = drv->probe(dev, id);
		if (r) {
			pci_err(dev, "%s probe failed: %d\n", drv->name, r);
			lk_devres_release_all(&dev->dev);
			dev->driver = NULL;
			dev->dev.driver = NULL;
			kl_console_restore();   /* if it got as far as taking the display */
		}
	}
	pr_info("kellos: PCI driver %s registered (%d matching device%s)\n", drv->name, found, found == 1 ? "" : "s");
	return 0;
}

void pci_unregister_driver(struct pci_driver *drv)
{
	int i;

	for (i = 0; i < lk_ndevs; i++) {
		struct pci_dev *dev = &lk_devs[i].pdev;

		if (dev->driver != drv)
			continue;
		if (drv->remove)
			drv->remove(dev);
		lk_devres_release_all(&dev->dev);
		dev->driver = NULL;
		dev->dev.driver = NULL;
	}
}

/* ---------------------------------------------------------------- interrupts */

int pci_alloc_irq_vectors(struct pci_dev *dev, unsigned int min_vecs, unsigned int max_vecs, unsigned int flags)
{
	void *k = lk_pci(dev)->kdev;
	int n = kl_pci_alloc_irq_vectors(k, min_vecs, max_vecs, flags);

	if (n < 0)
		return n;
	dev->irq = kl_pci_irq_vector(k, 0);
	dev->msi_enabled = kl_pci_msi_enabled(k);
	return n;
}

void pci_free_irq_vectors(struct pci_dev *dev)
{
	kl_pci_free_irq_vectors(lk_pci(dev)->kdev);
	dev->msi_enabled = 0;
}

int pci_irq_vector(struct pci_dev *dev, unsigned int nr)
{
	return kl_pci_irq_vector(lk_pci(dev)->kdev, nr);
}

struct lk_irq {
	struct list_head node;
	unsigned int irq;
	irq_handler_t handler, thread_fn;
	void *dev_id;
	const char *name;
	struct task_struct *thread;
	unsigned long pending;
};

static LIST_HEAD(lk_irqs);
static DEFINE_MUTEX(lk_irqs_lock);

static int lk_irq_thread(void *arg)
{
	struct lk_irq *a = arg;

	for (;;) {
		set_current_state(TASK_INTERRUPTIBLE);
		if (kthread_should_stop()) {
			__set_current_state(TASK_RUNNING);
			return 0;
		}
		if (!test_and_clear_bit(0, &a->pending)) {
			schedule();
			continue;
		}
		__set_current_state(TASK_RUNNING);
		a->thread_fn(a->irq, a->dev_id);
	}
}

static irqreturn_t lk_irq_default_primary(int irq, void *dev_id) { return IRQ_WAKE_THREAD; }

static int lk_irq_tramp(int irq, void *arg)
{
	struct lk_irq *a = arg;
	irqreturn_t r;

	__preempt_count_add(HARDIRQ_OFFSET);
	r = a->handler(irq, a->dev_id);
	if ((r & IRQ_WAKE_THREAD) && a->thread) {
		set_bit(0, &a->pending);
		wake_up_process(a->thread);
	}
	__preempt_count_sub(HARDIRQ_OFFSET);
	return r != IRQ_NONE;
}

int request_threaded_irq(unsigned int irq, irq_handler_t handler, irq_handler_t thread_fn,
			 unsigned long irqflags, const char *devname, void *dev_id)
{
	struct lk_irq *a = kzalloc(sizeof(*a), GFP_KERNEL);
	int r;

	if (!a)
		return -ENOMEM;
	a->irq = irq;
	a->handler = handler ?: lk_irq_default_primary;
	a->thread_fn = thread_fn;
	a->dev_id = dev_id;
	a->name = devname;
	if (thread_fn) {
		a->thread = kthread_run(lk_irq_thread, a, "irq/%u-%s", irq, devname);
		if (IS_ERR(a->thread)) {
			r = PTR_ERR(a->thread);
			kfree(a);
			return r;
		}
	}
	r = kl_request_irq(irq, lk_irq_tramp, a, devname);
	if (r) {
		if (a->thread)
			kthread_stop(a->thread);
		kfree(a);
		return r;
	}
	mutex_lock(&lk_irqs_lock);
	list_add(&a->node, &lk_irqs);
	mutex_unlock(&lk_irqs_lock);
	return 0;
}

const void *free_irq(unsigned int irq, void *dev_id)
{
	struct lk_irq *a, *found = NULL;
	const char *name = NULL;

	mutex_lock(&lk_irqs_lock);
	list_for_each_entry(a, &lk_irqs, node)
		if (a->irq == irq && a->dev_id == dev_id) {
			found = a;
			list_del(&a->node);
			break;
		}
	mutex_unlock(&lk_irqs_lock);
	if (!found)
		return NULL;
	kl_free_irq(irq, found);
	if (found->thread)
		kthread_stop(found->thread);
	name = found->name;
	kfree(found);
	return name;
}

void disable_irq(unsigned int irq) { kl_disable_irq(irq); }
void enable_irq(unsigned int irq) { kl_enable_irq(irq); }

/* amdgpu makes an IRQ domain for its child devices (ACP audio, ISP); none here. */
struct irq_domain *irq_domain_instantiate(const struct irq_domain_info *info)
{
	struct irq_domain *d = kzalloc(sizeof(*d), GFP_KERNEL);

	if (!d)
		return ERR_PTR(-ENOMEM);
	d->ops = info->ops;
	d->host_data = info->host_data;
	d->hwirq_max = info->hwirq_max;
	return d;
}

void irq_domain_remove(struct irq_domain *domain) { kfree(domain); }
unsigned int irq_create_mapping_affinity(struct irq_domain *domain, irq_hw_number_t hwirq,
					 const struct irq_affinity_desc *affinity) { return 0; }
int generic_handle_domain_irq(struct irq_domain *domain, unsigned int hwirq) { return -EINVAL; }
void irq_set_chip_and_handler_name(unsigned int irq, const struct irq_chip *chip,
				   irq_flow_handler_t handle, const char *name) { }
void handle_simple_irq(struct irq_desc *desc) { }

/* ---------------------------------------------------------------- setup */

static struct pci_bus *lk_bus(unsigned int nr)
{
	struct pci_bus *b = lk_buses[nr];

	if (!b) {
		b = kzalloc(sizeof(*b), GFP_KERNEL);
		b->number = nr;
		b->sysdata = &lk_sysdata;
		INIT_LIST_HEAD(&b->devices);
		INIT_LIST_HEAD(&b->children);
		lk_buses[nr] = b;
	}
	return b;
}

void lk_pci_init(void)
{
	int i, r;

	lk_ndevs = kl_pci_count();
	lk_devs = kcalloc(lk_ndevs, sizeof(*lk_devs), GFP_KERNEL);
	for (i = 0; i < lk_ndevs; i++) {
		struct lk_pci *lp = &lk_devs[i];
		struct pci_dev *d = &lp->pdev;
		struct kl_pci_info info;
		u16 flags;

		lp->kdev = kl_pci_dev(i);
		kl_pci_info(lp->kdev, &info);
		device_initialize(&d->dev);
		get_device(&d->dev);             /* never released */
		d->vendor = info.vendor;
		d->device = info.device;
		d->subsystem_vendor = info.subvendor;
		d->subsystem_device = info.subdevice;
		d->revision = info.revision;
		d->class = info.class;
		d->hdr_type = info.hdr_type & 0x7f;
		d->multifunction = !!(info.hdr_type & 0x80);
		d->devfn = info.devfn;
		d->pin = info.pin;
		d->bus = lk_bus(info.bus);
		d->current_state = PCI_D0;
		d->dma_mask = DMA_BIT_MASK(32);
		d->rom_base_reg = d->hdr_type == PCI_HEADER_TYPE_BRIDGE ? PCI_ROM_ADDRESS1 : PCI_ROM_ADDRESS;
		for (r = 0; r <= PCI_ROM_RESOURCE; r++) {
			struct resource *res = &d->resource[r];

			if (!info.bar_len[r])
				continue;
			res->start = info.bar_start[r];
			res->end = info.bar_start[r] + info.bar_len[r] - 1;
			res->flags = info.bar_flags[r];
			res->name = lp->name;
		}
		snprintf(lp->name, sizeof(lp->name), "%04x:%02x:%02x.%d", info.domain, info.bus,
			 PCI_SLOT(info.devfn), PCI_FUNC(info.devfn));
		d->dev.init_name = lp->name;
		d->dev.bus = &pci_bus_type;
		d->dev.dma_mask = &d->dma_mask;
		d->dev.coherent_dma_mask = DMA_BIT_MASK(32);
		d->pcie_cap = pci_find_capability(d, PCI_CAP_ID_EXP);
		if (d->pcie_cap) {
			pci_read_config_word(d, d->pcie_cap + PCI_EXP_FLAGS, &flags);
			d->pcie_flags_reg = flags;
		}
		d->cfg_size = d->pcie_cap ? PCI_CFG_SPACE_EXP_SIZE : PCI_CFG_SPACE_SIZE;
		d->msi_cap = pci_find_capability(d, PCI_CAP_ID_MSI);
		d->msix_cap = pci_find_capability(d, PCI_CAP_ID_MSIX);
		list_add_tail(&d->bus_list, &d->bus->devices);
	}
	/* Bridges: each is `self` of its secondary bus, whose parent is the bridge's bus. */
	for (i = 0; i < lk_ndevs; i++) {
		struct pci_dev *d = &lk_devs[i].pdev;
		u8 sec;

		if (d->hdr_type != PCI_HEADER_TYPE_BRIDGE && d->hdr_type != PCI_HEADER_TYPE_CARDBUS)
			continue;
		pci_read_config_byte(d, PCI_SECONDARY_BUS, &sec);
		if (!sec || lk_buses[sec] == d->bus)
			continue;
		lk_bus(sec)->self = d;
		lk_bus(sec)->parent = d->bus;
		lk_bus(sec)->primary = d->bus->number;
		d->subordinate = lk_bus(sec);
	}
	for (i = 0; i < lk_ndevs; i++) {
		struct pci_dev *d = &lk_devs[i].pdev;

		if (d->bus->self)
			d->dev.parent = &d->bus->self->dev;
	}
}

/* ---------------------------------------------------------------- regions (drm/tiny/bochs) */

/* Nobody else on kellos claims a device a Linux driver bound: always granted. */
struct resource ioport_resource = { .name = "PCI IO", .end = 0xffff, .flags = IORESOURCE_IO };

struct resource *__request_region(struct resource *parent, resource_size_t start, resource_size_t n,
				  const char *name, int flags)
{
	return parent;
}
void __release_region(struct resource *parent, resource_size_t start, resource_size_t n) { }
int pci_request_region(struct pci_dev *pdev, int bar, const char *name) { return 0; }
void pci_release_regions(struct pci_dev *pdev) { }
int pcim_enable_device(struct pci_dev *pdev) { return pci_enable_device(pdev); }
