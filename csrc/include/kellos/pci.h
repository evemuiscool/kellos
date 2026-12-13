/* PCI drivers, interrupts and DMA for kernel C code. */
#ifndef KELLOS_PCI_H
#define KELLOS_PCI_H

#include <kellos/kernel.h>
#include <kellos/io.h>

/* ---------------- devices ---------------- */

#define IORESOURCE_IO 0x00000100UL
#define IORESOURCE_MEM 0x00000200UL
#define IORESOURCE_PREFETCH 0x00002000UL
#define IORESOURCE_MEM_64 0x00100000UL

struct resource { u64 start, end; unsigned long flags; };

/* What DMA needs to know about a device. Layout shared with src/kc/pci.rs. */
struct device {
    u64 dma_mask;
    u64 coherent_dma_mask;
    void *driver_data;
    const char *name;   /* "0000:00:03.0" */
    void *rk;
};
static inline void *dev_get_drvdata(const struct device *d) { return d->driver_data; }
static inline void dev_set_drvdata(struct device *d, void *p) { d->driver_data = p; }
#define dev_name(d) ((d)->name)
#define dev_err(d, fmt, ...) printk(KERN_ERR "%s: " fmt, (d)->name, ##__VA_ARGS__)
#define dev_warn(d, fmt, ...) printk(KERN_WARNING "%s: " fmt, (d)->name, ##__VA_ARGS__)
#define dev_info(d, fmt, ...) printk(KERN_INFO "%s: " fmt, (d)->name, ##__VA_ARGS__)
#define dev_dbg(d, fmt, ...) printk(KERN_DEBUG "%s: " fmt, (d)->name, ##__VA_ARGS__)

#define PCI_NUM_RESOURCES 6
#define PCI_ROM_RESOURCE 6

/* One per PCI function, made once by the kernel and never freed (pointers stay valid). */
struct pci_dev {
    struct device dev;
    u16 vendor, device;
    u16 subsystem_vendor, subsystem_device;
    u32 class;          /* class << 16 | subclass << 8 | prog-if */
    u8 revision;
    u8 hdr_type;
    u8 bus_number;      /* (Linux: pdev->bus->number) */
    u8 devfn;
    u16 domain;
    u8 pin;             /* INTx pin, 0 = none */
    u8 irq_line;        /* firmware's Interrupt Line register */
    unsigned int irq;   /* first vector after pci_alloc_irq_vectors */
    struct resource resource[PCI_NUM_RESOURCES + 1];
    const struct pci_driver *driver;
    void *rk;
};
#define to_pci_dev(d) container_of(d, struct pci_dev, dev)
#define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1f)
#define PCI_FUNC(devfn) ((devfn) & 0x07)
#define PCI_DEVFN(slot, func) ((((slot) & 0x1f) << 3) | ((func) & 0x07))
static inline const char *pci_name(const struct pci_dev *p) { return p->dev.name; }
static inline void *pci_get_drvdata(struct pci_dev *p) { return p->dev.driver_data; }
static inline void pci_set_drvdata(struct pci_dev *p, void *d) { p->dev.driver_data = d; }
#define pci_resource_start(p, bar) ((p)->resource[bar].start)
#define pci_resource_end(p, bar) ((p)->resource[bar].end)
#define pci_resource_flags(p, bar) ((p)->resource[bar].flags)
#define pci_resource_len(p, bar) ((p)->resource[bar].end ? (p)->resource[bar].end - (p)->resource[bar].start + 1 : 0)

#define PCI_ANY_ID (~0u)
struct pci_device_id {
    u32 vendor, device;
    u32 subvendor, subdevice;
    u32 class, class_mask;
    unsigned long driver_data;
};
#define PCI_DEVICE(v, d) .vendor = (v), .device = (d), .subvendor = PCI_ANY_ID, .subdevice = PCI_ANY_ID
#define PCI_DEVICE_CLASS(c, m) .vendor = PCI_ANY_ID, .device = PCI_ANY_ID, .subvendor = PCI_ANY_ID, .subdevice = PCI_ANY_ID, .class = (c), .class_mask = (m)

struct pci_driver {
    const char *name;
    const struct pci_device_id *id_table; /* ends with an all-zero entry */
    int (*probe)(struct pci_dev *, const struct pci_device_id *);
    void (*remove)(struct pci_dev *);
    void *rk;
};
/* Probes every matching unbound device now (process context). Returns 0 even with
 * nothing found, like Linux. */
int pci_register_driver(struct pci_driver *drv);
/* Calls remove() for every device it bound. */
void pci_unregister_driver(struct pci_driver *drv);
/* Iterate all functions matching (PCI_ANY_ID wildcards); start with from = NULL. */
struct pci_dev *pci_get_device(unsigned int vendor, unsigned int device, struct pci_dev *from);
struct pci_dev *pci_get_class(unsigned int class, struct pci_dev *from); /* class << 8 | prog-if */
struct pci_dev *pci_get_domain_bus_and_slot(int domain, unsigned int bus, unsigned int devfn);
static inline void pci_dev_put(struct pci_dev *p) { (void)p; }
static inline struct pci_dev *pci_dev_get(struct pci_dev *p) { return p; }

int pci_read_config_byte(const struct pci_dev *p, int where, u8 *val);
int pci_read_config_word(const struct pci_dev *p, int where, u16 *val);
int pci_read_config_dword(const struct pci_dev *p, int where, u32 *val);
int pci_write_config_byte(const struct pci_dev *p, int where, u8 val);
int pci_write_config_word(const struct pci_dev *p, int where, u16 val);
int pci_write_config_dword(const struct pci_dev *p, int where, u32 val);
int pci_find_capability(struct pci_dev *p, int cap);          /* offset or 0 */
int pci_find_ext_capability(struct pci_dev *p, int cap);      /* offset or 0 */
int pci_enable_device(struct pci_dev *p);                     /* I/O + memory decode */
void pci_disable_device(struct pci_dev *p);
void pci_set_master(struct pci_dev *p);
void pci_clear_master(struct pci_dev *p);
void __iomem *pci_iomap(struct pci_dev *p, int bar, unsigned long maxlen); /* UC; 0 = whole BAR */
void __iomem *pci_iomap_wc(struct pci_dev *p, int bar, unsigned long maxlen);
void pci_iounmap(struct pci_dev *p, void __iomem *addr);

#define PCI_VENDOR_ID 0x00
#define PCI_DEVICE_ID 0x02
#define PCI_COMMAND 0x04
#define PCI_COMMAND_IO 0x1
#define PCI_COMMAND_MEMORY 0x2
#define PCI_COMMAND_MASTER 0x4
#define PCI_COMMAND_INTX_DISABLE 0x400
#define PCI_STATUS 0x06
#define PCI_REVISION_ID 0x08
#define PCI_CLASS_REVISION 0x08
#define PCI_HEADER_TYPE 0x0e
#define PCI_BASE_ADDRESS_0 0x10
/* Kept in the low bits of resource flags, as Linux does. */
#define PCI_BASE_ADDRESS_SPACE 0x01
#define PCI_BASE_ADDRESS_SPACE_IO 0x01
#define PCI_BASE_ADDRESS_SPACE_MEMORY 0x00
#define PCI_BASE_ADDRESS_MEM_TYPE_64 0x04
#define PCI_BASE_ADDRESS_MEM_PREFETCH 0x08
#define PCI_SUBSYSTEM_VENDOR_ID 0x2c
#define PCI_SUBSYSTEM_ID 0x2e
#define PCI_CAPABILITY_LIST 0x34
#define PCI_INTERRUPT_LINE 0x3c
#define PCI_INTERRUPT_PIN 0x3d
#define PCI_CAP_ID_PM 0x01
#define PCI_CAP_ID_MSI 0x05
#define PCI_CAP_ID_EXP 0x10
#define PCI_CAP_ID_MSIX 0x11
#define PCI_EXT_CAP_ID_ERR 0x01
#define PCI_EXT_CAP_ID_VC 0x02
#define PCI_EXT_CAP_ID_DSN 0x03
#define PCI_EXT_CAP_ID_REBAR 0x15

/* ---------------- interrupts ---------------- */

typedef enum { IRQ_NONE = 0, IRQ_HANDLED = 1, IRQ_WAKE_THREAD = 2 } irqreturn_t;
typedef irqreturn_t (*irq_handler_t)(int irq, void *dev_id);
#define IRQF_SHARED 0x80UL
#define PCI_IRQ_INTX 0x1u
#define PCI_IRQ_LEGACY PCI_IRQ_INTX
#define PCI_IRQ_MSI 0x2u
#define PCI_IRQ_MSIX 0x4u
#define PCI_IRQ_ALL_TYPES (PCI_IRQ_INTX | PCI_IRQ_MSI | PCI_IRQ_MSIX)

/* Set up min..max vectors (MSI-X, then MSI, then INTx, as `flags` allow); returns how
 * many, or -errno. Handlers are attached with request_irq(pci_irq_vector(p, i), ...). */
int pci_alloc_irq_vectors(struct pci_dev *p, unsigned int min, unsigned int max, unsigned int flags);
void pci_free_irq_vectors(struct pci_dev *p);
int pci_irq_vector(struct pci_dev *p, unsigned int nr);  /* -EINVAL if out of range */
bool pci_dev_msi_enabled(struct pci_dev *p);
/* Handlers run in hard-IRQ context on CPU 0: spinlocks, wake_up, complete, schedule_work only.
 * `irq` is an interrupt vector from pci_irq_vector. Several handlers may share one. */
int request_irq(unsigned int irq, irq_handler_t handler, unsigned long flags, const char *name, void *dev_id);
void free_irq(unsigned int irq, void *dev_id);  /* waits for a running handler */
void disable_irq(unsigned int irq);               /* handlers stop being called (and waits) */
void enable_irq(unsigned int irq);
void synchronize_irq(unsigned int irq);

/* ---------------- DMA (no IOMMU: bus address = physical address) ---------------- */

enum dma_data_direction { DMA_BIDIRECTIONAL = 0, DMA_TO_DEVICE = 1, DMA_FROM_DEVICE = 2, DMA_NONE = 3 };
#define DMA_BIT_MASK(n) (((n) == 64) ? ~0ULL : ((1ULL << (n)) - 1))
#define DMA_MAPPING_ERROR (~(dma_addr_t)0)
static inline int dma_set_mask(struct device *d, u64 mask) { d->dma_mask = mask; return 0; }
static inline int dma_set_coherent_mask(struct device *d, u64 mask) { d->coherent_dma_mask = mask; return 0; }
static inline int dma_set_mask_and_coherent(struct device *d, u64 mask) { d->dma_mask = d->coherent_dma_mask = mask; return 0; }
/* Zeroed, physically contiguous, below the coherent mask; NULL on failure. */
void *dma_alloc_coherent(struct device *d, size_t size, dma_addr_t *handle, gfp_t gfp);
void dma_free_coherent(struct device *d, size_t size, void *cpu_addr, dma_addr_t handle);
/* A physically contiguous kernel buffer; DMA_MAPPING_ERROR if not mappable. */
dma_addr_t dma_map_single(struct device *d, void *ptr, size_t size, enum dma_data_direction dir);
void dma_unmap_single(struct device *d, dma_addr_t addr, size_t size, enum dma_data_direction dir);
static inline int dma_mapping_error(struct device *d, dma_addr_t a) { (void)d; return a == DMA_MAPPING_ERROR ? -ENOMEM : 0; }
static inline void dma_sync_single_for_cpu(struct device *d, dma_addr_t a, size_t n, enum dma_data_direction dir) { (void)d; (void)a; (void)n; (void)dir; mb(); }
static inline void dma_sync_single_for_device(struct device *d, dma_addr_t a, size_t n, enum dma_data_direction dir) { (void)d; (void)a; (void)n; (void)dir; mb(); }

#endif
