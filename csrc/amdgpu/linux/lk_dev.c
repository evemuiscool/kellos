// SPDX-License-Identifier: GPL-2.0
/*
 * The device model and the small subsystems amdgpu and DRM touch, for Linux code on
 * kellos. Real: devres (devm_*: DRM's managed resources are built on it, and they are
 * released when a probe fails or a driver detaches), kobject reference counts,
 * firmware loading, the i2c core's transfer path. Kellos has no sysfs, hwmon,
 * backlight class, DMI matching or perf: those register successfully and do nothing.
 */
#include <linux/device.h>
#include <linux/device/class.h>
#include <linux/kobject.h>
#include <linux/sysfs.h>
#include <linux/slab.h>
#include <linux/firmware.h>
#include <linux/dmi.h>
#include <linux/platform_device.h>
#include <linux/component.h>
#include <linux/backlight.h>
#include <linux/hwmon.h>
#include <linux/power_supply.h>
#include <linux/perf_event.h>
#include <linux/i2c.h>
#include <linux/vgaarb.h>
#include <linux/aperture.h>
#include <linux/eventfd.h>
#include <linux/shrinker.h>
#include <linux/cpuhotplug.h>
#include <linux/uio.h>
#include <linux/mm.h>
#include <linux/ioport.h>
#include <linux/context_tracking_state.h>
#include <video/nomodeset.h>
#include <video/cmdline.h>
#include "lk.h"

struct resource iomem_resource = {
	.name = "PCI mem",
	.start = 0,
	.end = -1,
	.flags = IORESOURCE_MEM,
};

/* ---------------------------------------------------------------- devices */

static void lk_device_release(struct kobject *kobj);
static const struct kobj_type lk_device_ktype = { .release = lk_device_release };

void device_initialize(struct device *dev)
{
	kobject_init(&dev->kobj, &lk_device_ktype);
	mutex_init(&dev->mutex);
	INIT_LIST_HEAD(&dev->devres_head);
	spin_lock_init(&dev->devres_lock);
	INIT_LIST_HEAD(&dev->links.consumers);
	INIT_LIST_HEAD(&dev->links.suppliers);
}

int device_add(struct device *dev)
{
	lk_fs_device_added(dev);
	return 0;
}

void device_del(struct device *dev)
{
	lk_fs_device_removed(dev);
}

int device_register(struct device *dev)
{
	device_initialize(dev);
	return device_add(dev);
}

void device_unregister(struct device *dev)
{
	device_del(dev);
	put_device(dev);
}

struct device *get_device(struct device *dev)
{
	if (dev)
		kobject_get(&dev->kobj);
	return dev;
}

static void lk_device_release(struct kobject *kobj)
{
	struct device *dev = container_of(kobj, struct device, kobj);

	if (dev->release)
		dev->release(dev);
	else if (dev->type && dev->type->release)
		dev->type->release(dev);
	else if (dev->class && dev->class->dev_release)
		dev->class->dev_release(dev);
}

void put_device(struct device *dev)
{
	if (dev)
		kobject_put(&dev->kobj);
}

int dev_set_name(struct device *dev, const char *fmt, ...)
{
	va_list vargs;
	int err;

	va_start(vargs, fmt);
	err = kobject_set_name_vargs(&dev->kobj, fmt, vargs);
	va_end(vargs);
	return err;
}

int device_create_file(struct device *dev, const struct device_attribute *attr) { return 0; }
void device_remove_file(struct device *dev, const struct device_attribute *attr) { }
struct device_link *device_link_add(struct device *consumer, struct device *supplier, u32 flags) { return NULL; }
void device_link_del(struct device_link *link) { }
int devm_device_add_group(struct device *dev, const struct attribute_group *grp) { return 0; }

/* ---------------------------------------------------------------- devres */

struct lk_devres {
	struct list_head node;
	dr_release_t release;          /* NULL: a group marker */
	void *group;                   /* group markers: the group's id */
	size_t size;
	u8 __aligned(ARCH_KMALLOC_MINALIGN) data[];
};

void *__devres_alloc_node(dr_release_t release, size_t size, gfp_t gfp, int nid, const char *name)
{
	struct lk_devres *dr = kzalloc(sizeof(*dr) + size, gfp);

	if (!dr)
		return NULL;
	INIT_LIST_HEAD(&dr->node);
	dr->release = release;
	dr->size = size;
	return dr->data;
}

static struct lk_devres *lk_dr(void *res) { return container_of(res, struct lk_devres, data); }

void devres_free(void *res)
{
	if (res)
		kfree(lk_dr(res));
}

void devres_add(struct device *dev, void *res)
{
	unsigned long flags;

	spin_lock_irqsave(&dev->devres_lock, flags);
	list_add_tail(&lk_dr(res)->node, &dev->devres_head);
	spin_unlock_irqrestore(&dev->devres_lock, flags);
}

/* Release (newest first) and free the entries after `from` (NULL: all of them). */
static void lk_devres_release_after(struct device *dev, struct lk_devres *from)
{
	for (;;) {
		struct lk_devres *dr = NULL;
		unsigned long flags;

		spin_lock_irqsave(&dev->devres_lock, flags);
		if (!list_empty(&dev->devres_head)) {
			dr = list_last_entry(&dev->devres_head, struct lk_devres, node);
			if (dr == from)
				dr = NULL;
			else
				list_del(&dr->node);
		}
		spin_unlock_irqrestore(&dev->devres_lock, flags);
		if (!dr)
			return;
		if (dr->release)
			dr->release(dev, dr->data);
		kfree(dr);
	}
}

void lk_devres_release_all(struct device *dev)
{
	if (dev->devres_head.next)
		lk_devres_release_after(dev, NULL);
}

void *devres_open_group(struct device *dev, void *id, gfp_t gfp)
{
	struct lk_devres *dr = kzalloc(sizeof(*dr), gfp);

	if (!dr)
		return NULL;
	dr->group = id ?: dr;
	devres_add(dev, dr->data);
	return dr->group;
}

int devres_release_group(struct device *dev, void *id)
{
	struct lk_devres *dr, *found = NULL;
	unsigned long flags;

	spin_lock_irqsave(&dev->devres_lock, flags);
	list_for_each_entry_reverse(dr, &dev->devres_head, node)
		if (!dr->release && dr->group == id) {
			found = dr;
			break;
		}
	spin_unlock_irqrestore(&dev->devres_lock, flags);
	if (!found)
		return -ENOENT;
	lk_devres_release_after(dev, found);
	spin_lock_irqsave(&dev->devres_lock, flags);
	list_del(&found->node);
	spin_unlock_irqrestore(&dev->devres_lock, flags);
	kfree(found);
	return 0;
}

struct lk_action { void (*action)(void *); void *data; };

static void lk_action_release(struct device *dev, void *res)
{
	struct lk_action *a = res;

	a->action(a->data);
}

int __devm_add_action(struct device *dev, void (*action)(void *), void *data, const char *name)
{
	struct lk_action *a = __devres_alloc_node(lk_action_release, sizeof(*a), GFP_KERNEL, NUMA_NO_NODE, name);

	if (!a)
		return -ENOMEM;
	a->action = action;
	a->data = data;
	devres_add(dev, a);
	return 0;
}

static void lk_devm_kmalloc_release(struct device *dev, void *res) { }

void *devm_kmalloc(struct device *dev, size_t size, gfp_t gfp)
{
	void *p = __devres_alloc_node(lk_devm_kmalloc_release, size, gfp, NUMA_NO_NODE, "devm_kmalloc");

	if (p)
		devres_add(dev, p);
	return p;
}

void devm_kfree(struct device *dev, const void *p)
{
	struct lk_devres *dr = lk_dr((void *)p);
	unsigned long flags;

	if (!p)
		return;
	spin_lock_irqsave(&dev->devres_lock, flags);
	list_del(&dr->node);
	spin_unlock_irqrestore(&dev->devres_lock, flags);
	kfree(dr);
}

/* ---------------------------------------------------------------- kobjects */

const struct sysfs_ops kobj_sysfs_ops;

void kobject_init(struct kobject *kobj, const struct kobj_type *ktype)
{
	kref_init(&kobj->kref);
	INIT_LIST_HEAD(&kobj->entry);
	kobj->ktype = ktype;
	kobj->state_initialized = 1;
}

int kobject_set_name_vargs(struct kobject *kobj, const char *fmt, va_list vargs)
{
	const char *s = kvasprintf(GFP_KERNEL, fmt, vargs);

	if (!s)
		return -ENOMEM;
	kfree(kobj->name);
	kobj->name = s;
	return 0;
}

int kobject_set_name(struct kobject *kobj, const char *fmt, ...)
{
	va_list vargs;
	int r;

	va_start(vargs, fmt);
	r = kobject_set_name_vargs(kobj, fmt, vargs);
	va_end(vargs);
	return r;
}

int kobject_add(struct kobject *kobj, struct kobject *parent, const char *fmt, ...)
{
	va_list vargs;
	int r;

	kobj->parent = parent;
	va_start(vargs, fmt);
	r = kobject_set_name_vargs(kobj, fmt, vargs);
	va_end(vargs);
	return r;
}

int kobject_init_and_add(struct kobject *kobj, const struct kobj_type *ktype, struct kobject *parent, const char *fmt, ...)
{
	va_list vargs;
	int r;

	kobject_init(kobj, ktype);
	kobj->parent = parent;
	va_start(vargs, fmt);
	r = kobject_set_name_vargs(kobj, fmt, vargs);
	va_end(vargs);
	return r;
}

struct kobject *kobject_get(struct kobject *kobj)
{
	if (kobj)
		kref_get(&kobj->kref);
	return kobj;
}

static void lk_kobject_release(struct kref *kref)
{
	struct kobject *kobj = container_of(kref, struct kobject, kref);
	const char *name = kobj->name;

	if (kobj->ktype && kobj->ktype->release)
		kobj->ktype->release(kobj);
	kfree(name);
}

void kobject_put(struct kobject *kobj)
{
	if (kobj && kobj->state_initialized)
		kref_put(&kobj->kref, lk_kobject_release);
}

int kobject_uevent_env(struct kobject *kobj, enum kobject_action action, char *envp[]) { return 0; }
int kset_register(struct kset *k) { return 0; }

/* ---------------------------------------------------------------- classes, sysfs */

struct class *class_create(const char *name)
{
	struct class *c = kzalloc(sizeof(*c), GFP_KERNEL);

	if (!c)
		return ERR_PTR(-ENOMEM);
	c->name = name;
	return c;
}

void class_destroy(const struct class *cls) { kfree(cls); }
int class_create_file_ns(const struct class *class, const struct class_attribute *attr, const void *ns) { return 0; }
void class_remove_file_ns(const struct class *class, const struct class_attribute *attr, const void *ns) { }

ssize_t show_class_attr_string(const struct class *class, const struct class_attribute *attr, char *buf)
{
	struct class_attribute_string *cs = container_of(attr, struct class_attribute_string, attr);

	return sysfs_emit(buf, "%s\n", cs->str);
}

int sysfs_create_file_ns(struct kobject *kobj, const struct attribute *attr, const void *ns) { return 0; }
int sysfs_create_files(struct kobject *kobj, const struct attribute * const *attr) { return 0; }
void sysfs_remove_file_ns(struct kobject *kobj, const struct attribute *attr, const void *ns) { }
void sysfs_remove_files(struct kobject *kobj, const struct attribute * const *attr) { }
int sysfs_create_group(struct kobject *kobj, const struct attribute_group *grp) { return 0; }
void sysfs_remove_group(struct kobject *kobj, const struct attribute_group *grp) { }
int sysfs_add_file_to_group(struct kobject *kobj, const struct attribute *attr, const char *group) { return 0; }
void sysfs_remove_file_from_group(struct kobject *kobj, const struct attribute *attr, const char *group) { }
int sysfs_create_bin_file(struct kobject *kobj, const struct bin_attribute *attr) { return 0; }
void sysfs_remove_bin_file(struct kobject *kobj, const struct bin_attribute *attr) { }
int sysfs_create_link(struct kobject *kobj, struct kobject *target, const char *name) { return 0; }
void sysfs_remove_link(struct kobject *kobj, const char *name) { }

/* For amdgpu's VFCT lookup (the VBIOS of integrated GPUs): patches/0003. */
struct acpi_table_header;
struct acpi_table_header *kellos_acpi_table(const char *sig);
struct acpi_table_header *kellos_acpi_table(const char *sig) { return (struct acpi_table_header *)kl_acpi_table(sig); }

/* ---------------------------------------------------------------- firmware */

static int lk_request_firmware(const struct firmware **fw, const char *name, bool warn)
{
	struct firmware *f = kzalloc(sizeof(*f), GFP_KERNEL);
	unsigned char *data;
	unsigned long size;
	int r;

	*fw = NULL;
	if (!f)
		return -ENOMEM;
	r = kl_request_firmware(name, &data, &size);
	if (r) {
		if (warn)
			pr_warn("kellos: firmware %s: not found (%d)\n", name, r);
		kfree(f);
		return r;
	}
	f->data = data;
	f->size = size;
	*fw = f;
	return 0;
}

int request_firmware(const struct firmware **fw, const char *name, struct device *device)
{
	return lk_request_firmware(fw, name, true);
}

int request_firmware_direct(const struct firmware **fw, const char *name, struct device *device)
{
	return lk_request_firmware(fw, name, false);
}

int firmware_request_nowarn(const struct firmware **fw, const char *name, struct device *device)
{
	return lk_request_firmware(fw, name, false);
}

void release_firmware(const struct firmware *fw)
{
	if (fw) {
		kl_release_firmware((unsigned char *)fw->data);
		kfree(fw);
	}
}

/* ---------------------------------------------------------------- i2c */

static DEFINE_MUTEX(lk_i2c_lock);   /* adapters without their own lock_ops */

static int lk_i2c_add(struct i2c_adapter *adap)
{
	if (!adap->timeout)
		adap->timeout = HZ;
	if (!adap->retries)
		adap->retries = 0;
	return 0;
}

int i2c_add_adapter(struct i2c_adapter *adap) { return lk_i2c_add(adap); }
int i2c_add_numbered_adapter(struct i2c_adapter *adap) { return lk_i2c_add(adap); }
void i2c_del_adapter(struct i2c_adapter *adap) { }

int i2c_transfer(struct i2c_adapter *adap, struct i2c_msg *msgs, int num)
{
	unsigned long orig = jiffies;
	int ret, try;

	if (!adap->algo->master_xfer)
		return -EOPNOTSUPP;
	if (adap->lock_ops)
		adap->lock_ops->lock_bus(adap, I2C_LOCK_SEGMENT);
	else
		mutex_lock(&lk_i2c_lock);
	for (ret = 0, try = 0; try <= adap->retries; try++) {
		ret = adap->algo->master_xfer(adap, msgs, num);
		if (ret != -EAGAIN || time_after(jiffies, orig + adap->timeout))
			break;
	}
	if (adap->lock_ops)
		adap->lock_ops->unlock_bus(adap, I2C_LOCK_SEGMENT);
	else
		mutex_unlock(&lk_i2c_lock);
	return ret;
}

struct i2c_client *i2c_new_client_device(struct i2c_adapter *adap, struct i2c_board_info const *info)
{
	return ERR_PTR(-ENODEV);
}

void i2c_unregister_device(struct i2c_client *client) { }

/* ---------------------------------------------------------------- nothing here */

int dmi_check_system(const struct dmi_system_id *list) { return 0; }
const struct dmi_system_id *dmi_first_match(const struct dmi_system_id *list) { return NULL; }
const char *dmi_get_system_info(int field) { return NULL; }

const struct bus_type platform_bus_type = { .name = "platform" };
struct platform_device *platform_device_register_full(const struct platform_device_info *pdevinfo)
{
	return ERR_PTR(-ENODEV);
}
void platform_device_unregister(struct platform_device *pdev) { }

int component_add(struct device *dev, const struct component_ops *ops) { return 0; }
void component_del(struct device *dev, const struct component_ops *ops) { }

struct backlight_device *backlight_device_register(const char *name, struct device *parent, void *devdata,
						   const struct backlight_ops *ops,
						   const struct backlight_properties *props)
{
	struct backlight_device *bd = kzalloc(sizeof(*bd), GFP_KERNEL);

	if (!bd)
		return ERR_PTR(-ENOMEM);
	mutex_init(&bd->ops_lock);
	mutex_init(&bd->update_lock);
	bd->ops = ops;
	if (props)
		bd->props = *props;
	dev_set_drvdata(&bd->dev, devdata);
	return bd;
}

void backlight_device_unregister(struct backlight_device *bd)
{
	if (!IS_ERR_OR_NULL(bd))
		kfree(bd);
}

static void lk_backlight_release(void *bd) { backlight_device_unregister(bd); }

struct backlight_device *devm_backlight_device_register(struct device *dev, const char *name,
							struct device *parent, void *devdata,
							const struct backlight_ops *ops,
							const struct backlight_properties *props)
{
	struct backlight_device *bd = backlight_device_register(name, parent, devdata, ops, props);

	if (!IS_ERR(bd) && __devm_add_action(dev, lk_backlight_release, bd, "backlight")) {
		backlight_device_unregister(bd);
		return ERR_PTR(-ENOMEM);
	}
	return bd;
}

struct backlight_device *devm_of_find_backlight(struct device *dev) { return NULL; }

struct device *hwmon_device_register_with_groups(struct device *dev, const char *name, void *drvdata,
						 const struct attribute_group **groups)
{
	struct device *hw = kzalloc(sizeof(*hw), GFP_KERNEL);

	if (!hw)
		return ERR_PTR(-ENOMEM);
	device_initialize(hw);
	dev_set_drvdata(hw, drvdata);
	return hw;
}

void hwmon_device_unregister(struct device *dev) { kfree(dev); }

int power_supply_is_system_supplied(void) { return 1; }

int perf_pmu_register(struct pmu *pmu, const char *name, int type) { return 0; }
void perf_pmu_unregister(struct pmu *pmu) { }
void perf_event_update_userpage(struct perf_event *event) { }

int vga_client_register(struct pci_dev *pdev, unsigned int (*set_decode)(struct pci_dev *pdev, bool state))
{
	return 0;
}
struct pci_dev *vga_default_device(void) { return NULL; }

bool video_firmware_drivers_only(void) { return false; }
const char *video_get_options(const char *name) { return NULL; }

struct eventfd_ctx *eventfd_ctx_fdget(int fd) { return ERR_PTR(-EBADF); }
void eventfd_ctx_put(struct eventfd_ctx *ctx) { }
void eventfd_signal_mask(struct eventfd_ctx *ctx, __poll_t mask) { }

struct shrinker *shrinker_alloc(unsigned int flags, const char *fmt, ...)
{
	return kzalloc(sizeof(struct shrinker), GFP_KERNEL);
}
void shrinker_register(struct shrinker *shrinker) { }
void shrinker_free(struct shrinker *shrinker) { kfree(shrinker); }

int __cpuhp_setup_state(enum cpuhp_state state, const char *name, bool invoke,
			int (*startup)(unsigned int cpu), int (*teardown)(unsigned int cpu), bool multi_instance)
{
	int cpu, r;

	if (invoke && startup)
		for (cpu = 0; cpu < kl_num_cpus(); cpu++)
			if ((r = startup(cpu)))
				return r;
	return state == CPUHP_AP_ONLINE_DYN ? CPUHP_AP_ONLINE_DYN : 0;
}

void iov_iter_advance(struct iov_iter *i, size_t size)
{
	i->count -= min(size, i->count);
}

ssize_t iov_iter_extract_pages(struct iov_iter *i, struct page ***pages, size_t maxsize, unsigned int maxpages,
			       iov_iter_extraction_t extraction_flags, size_t *offset0)
{
	return -EFAULT;
}

void unpin_user_page(struct page *page) { LK_UNSUPPORTED("unpin_user_page"); }
