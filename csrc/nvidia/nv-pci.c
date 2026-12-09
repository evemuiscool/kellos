/* rust-os glue for NVIDIA's resource manager: finding GPUs on PCI.
 *
 * Linux's nv_pci_probe (kernel-open/nvidia/nv-pci.c), in the same order, minus what
 * this kernel has no use for: SR-IOV virtual functions, Tegra and self-hosted
 * (coherent) GPUs, ATS/SVA, NUMA onlining, devfreq, VGA arbitration, /proc, sysfs
 * config files, the deferred-open queue, and per-device registry strings. What is
 * left: RM's own checks (bar firewall, supported device, chip ID from BOOT_0/42),
 * the BAR table, RM's private state and HAL, the GPU UUID, the firmware (GSP)
 * decision, a minor number and /dev/nvidiaN.
 *
 * GPU initialisation proper (rm_init_adapter: GSP boot, memory, interrupts) is NOT
 * done here: as on Linux (without NVreg_GpuInitOnProbe) it happens on the first open
 * of /dev/nvidiaN, in nv-gpu.c.
 *
 * Also here: RM's PCI config-space access (os_pci_*, Linux's os-pci.c), adapter
 * lookup, the DMA address width, and the boot console's location.
 *
 * Everything this prints goes to the kernel log (on bare metal: the USB stick's
 * RUSTOS-LOG partition), since nothing else can be seen once RM owns the display. */
#include "nv-glue.h"

#define NV_PCIE_CFG_MAX_OFFSET 0x1000

/* BOOT_0 and BOOT_42 (NV_PMC_BOOT_0 / NV_PMC_BOOT_42): chip architecture and
 * implementation, read before RM touches anything, so the log shows what the
 * hardware says even if RM then rejects it. */
#define NV_PMC_BOOT_0 0x00000000
#define NV_PMC_BOOT_42 0x00000a00

nv_dev_t *nv_devices;
DEFINE_MUTEX(nv_devices_lock);
NvU32 num_probed_nv_devices;
NvU32 num_nv_devices;

nv_dev_t *nv_find_minor(NvU32 minor) {
    mutex_lock(&nv_devices_lock);
    nv_dev_t *d = nv_devices;
    while (d && d->minor_num != minor) d = d->next;
    mutex_unlock(&nv_devices_lock);
    return d;
}

nv_dev_t *nv_find_gpu_id(NvU32 gpu_id) {
    mutex_lock(&nv_devices_lock);
    nv_dev_t *d = nv_devices;
    while (d && d->nv_state.gpu_id != gpu_id) d = d->next;
    mutex_unlock(&nv_devices_lock);
    return d;
}

/* ---------------- RM's view of the device list ---------------- */

nv_state_t *NV_API_CALL nv_get_adapter_state(NvU32 domain, NvU8 bus, NvU8 slot) {
    nv_state_t *found = NULL;
    mutex_lock(&nv_devices_lock);
    for (nv_dev_t *d = nv_devices; d; d = d->next) {
        nv_state_t *nv = &d->nv_state;
        if (nv->pci_info.domain == domain && nv->pci_info.bus == bus && nv->pci_info.slot == slot) {
            found = nv;
            break;
        }
    }
    mutex_unlock(&nv_devices_lock);
    return found;
}

/* Linux walks the calling process's fd table for a file open on this GPU. We
 * approximate with "someone has it open", which is all RM uses it for (whether a
 * client may touch the GPU without opening it, e.g. from nvidia-smi). */
NvBool NV_API_CALL nv_is_gpu_accessible(nv_state_t *nv) {
    return atomic64_read(&nv_dev_of(nv)->usage_count) != 0;
}

NV_STATUS NV_API_CALL nv_log_error(nv_state_t *nv, NvU32 error_number, const char *format, va_list ap) {
    char buf[256];
    vscnprintf(buf, sizeof buf, format, ap);
    printk(KERN_ERR "NVRM: GPU %04x:%02x:%02x.0: Xid %u: %s\n", nv->pci_info.domain, nv->pci_info.bus,
           nv->pci_info.slot, error_number, buf);
    return NV_OK;
}

/* Only coherent (Grace/Tegra) platforms have this. */
NV_STATUS NV_API_CALL nv_get_device_memory_config(nv_state_t *nv, NvU64 *compr_addr_sys_phys, NvU64 *addr_guest_phys,
                                                  NvU64 *size_guest_phys, NvU64 *rsvd_phys, NvU32 *addr_width, NvS32 *node_id) {
    return NV_ERR_NOT_SUPPORTED;
}

/* ---------------- DMA addressing ---------------- */

/* RM learns the GPU's physical address width from the chip and narrows the mask. */
void NV_API_CALL nv_set_dma_address_size(nv_state_t *nv, NvU32 phys_addr_bits) {
    nv_dev_t *d = nv_dev_of(nv);
    NvU64 mask = phys_addr_bits >= 64 ? ~0ULL : ((NvU64)1 << phys_addr_bits) - 1;
    d->dma_dev.addressable_limit = mask;
    dma_set_mask_and_coherent(&d->pci_dev->dev, mask);
}

/* Linux answers "not through swiotlb", i.e. RM must map through the DMA API (which
 * with no IOMMU is the identity, as ours is). */
NvBool NV_API_CALL nv_requires_dma_remap(nv_state_t *nv) { return NV_TRUE; }

/* ---------------- the boot console ---------------- */

/* Where the firmware's framebuffer is, if it lies in this GPU's BAR1, or 16 MiB into
 * its instance-memory BAR (NV_IS_CONSOLE_MAPPED): RM keeps that part of video memory
 * out of its allocator so the console survives until a mode set. */
static bool nv_console_mapped(nv_state_t *nv, NvU64 addr) {
    return addr == nv->bars[NV_GPU_BAR_INDEX_FB].cpu_address ||
           addr == nv->bars[NV_GPU_BAR_INDEX_IMEM].cpu_address + 0x1000000;
}

void NV_API_CALL nv_get_screen_info(nv_state_t *nv, NvU64 *pPhysicalAddress, NvU32 *pFbWidth, NvU32 *pFbHeight,
                                    NvU32 *pFbDepth, NvU32 *pFbPitch, NvU64 *pFbSize) {
    struct rk_screen_info si;
    *pPhysicalAddress = 0;
    *pFbWidth = *pFbHeight = *pFbDepth = *pFbPitch = 0;
    *pFbSize = 0;
    if (!rk_screen_info(&si) || !nv_console_mapped(nv, si.phys)) return;
    *pPhysicalAddress = si.phys;
    *pFbWidth = si.width;
    *pFbHeight = si.height;
    *pFbDepth = si.depth;
    *pFbPitch = si.pitch;
    *pFbSize = si.size;
}

/* ---------------- RM's config-space access (Linux's os-pci.c) ---------------- */

void *NV_API_CALL os_pci_init_handle(NvU32 domain, NvU8 bus, NvU8 slot, NvU8 function, NvU16 *vendor, NvU16 *device) {
    if (!nv_may_sleep()) return NULL;
    struct pci_dev *dev = pci_get_domain_bus_and_slot((int)domain, bus, PCI_DEVFN(slot, function));
    if (dev) {
        if (vendor) *vendor = dev->vendor;
        if (device) *device = dev->device;
    }
    return dev;
}

NV_STATUS NV_API_CALL os_pci_read_byte(void *handle, NvU32 offset, NvU8 *v) {
    if (offset >= NV_PCIE_CFG_MAX_OFFSET) { *v = 0xff; return NV_ERR_NOT_SUPPORTED; }
    pci_read_config_byte(handle, (int)offset, v);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_pci_read_word(void *handle, NvU32 offset, NvU16 *v) {
    if (offset >= NV_PCIE_CFG_MAX_OFFSET) { *v = 0xffff; return NV_ERR_NOT_SUPPORTED; }
    pci_read_config_word(handle, (int)offset, v);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_pci_read_dword(void *handle, NvU32 offset, NvU32 *v) {
    if (offset >= NV_PCIE_CFG_MAX_OFFSET) { *v = 0xffffffff; return NV_ERR_NOT_SUPPORTED; }
    pci_read_config_dword(handle, (int)offset, v);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_pci_write_byte(void *handle, NvU32 offset, NvU8 v) {
    if (offset >= NV_PCIE_CFG_MAX_OFFSET) return NV_ERR_NOT_SUPPORTED;
    pci_write_config_byte(handle, (int)offset, v);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_pci_write_word(void *handle, NvU32 offset, NvU16 v) {
    if (offset >= NV_PCIE_CFG_MAX_OFFSET) return NV_ERR_NOT_SUPPORTED;
    pci_write_config_word(handle, (int)offset, v);
    return NV_OK;
}

NV_STATUS NV_API_CALL os_pci_write_dword(void *handle, NvU32 offset, NvU32 v) {
    if (offset >= NV_PCIE_CFG_MAX_OFFSET) return NV_ERR_NOT_SUPPORTED;
    pci_write_config_dword(handle, (int)offset, v);
    return NV_OK;
}

/* No hot-unplug: RM asks before removing a fallen-off GPU, and is told no. */
NvBool NV_API_CALL os_pci_remove_supported(void) { return NV_FALSE; }
void NV_API_CALL os_pci_remove(void *handle) { }

/* ---------------- probe ---------------- */

static NvU32 nv_bus(const struct pci_dev *p) { return p->bus_number; }
static NvU32 nv_slot(const struct pci_dev *p) { return PCI_SLOT(p->devfn); }

/* NVIDIA's check that every BAR up to the third GPU BAR is assigned (the upper half
 * of a 64-bit prefetchable BAR reads as empty, which is fine). */
static NvBool nv_pci_validate_bars(const struct pci_dev *p, NvBool only_bar0) {
    unsigned int i, j;
    NvBool last_bar_64bit = NV_FALSE;
    for (i = 0, j = 0; i < NVRM_PCICFG_NUM_BARS && j < NV_GPU_NUM_BARS; i++) {
        if (pci_resource_start(p, i) != 0 && pci_resource_len(p, i) != 0) {
            unsigned long f = pci_resource_flags(p, i);
            if ((f & PCI_BASE_ADDRESS_MEM_TYPE_64) && (f & PCI_BASE_ADDRESS_MEM_PREFETCH)) last_bar_64bit = NV_TRUE;
            j++;
            if (only_bar0) return NV_TRUE;
            continue;
        }
        if (last_bar_64bit) {
            last_bar_64bit = NV_FALSE;
            continue;
        }
        nv_printf(NV_DBG_ERRORS, "NVRM: BAR%u of %s is not assigned (%lluM @ 0x%llx)\n", i, pci_name(p),
                  (unsigned long long)(pci_resource_len(p, i) >> 20), (unsigned long long)pci_resource_start(p, i));
        return NV_FALSE;
    }
    return NV_TRUE;
}

static bool nv_bar_is_mem(const struct pci_dev *p, unsigned int i) {
    return pci_resource_start(p, i) != 0 && pci_resource_len(p, i) != 0 &&
           (pci_resource_flags(p, i) & PCI_BASE_ADDRESS_SPACE) == PCI_BASE_ADDRESS_SPACE_MEMORY;
}

/* Every BAR and the chip's identity registers, before RM sees anything. */
static void nv_log_hardware(struct pci_dev *p) {
    u16 cmd = 0, status = 0;
    pci_read_config_word(p, PCI_COMMAND, &cmd);
    pci_read_config_word(p, PCI_STATUS, &status);
    printk(KERN_INFO "[nvidia] %s %04x:%04x (subsystem %04x:%04x) class %06x rev %02x, command %04x status %04x, "
           "INTx pin %u line %u\n", pci_name(p), p->vendor, p->device, p->subsystem_vendor, p->subsystem_device,
           p->class, p->revision, cmd, status, p->pin, p->irq_line);
    for (unsigned int i = 0; i < PCI_NUM_RESOURCES; i++) {
        if (!pci_resource_len(p, i)) continue;
        unsigned long f = pci_resource_flags(p, i);
        printk(KERN_INFO "[nvidia]   BAR%u 0x%llx + 0x%llx (%llu MiB)%s%s%s\n", i,
               (unsigned long long)pci_resource_start(p, i), (unsigned long long)pci_resource_len(p, i),
               (unsigned long long)(pci_resource_len(p, i) >> 20), (f & IORESOURCE_IO) ? " I/O" : "",
               (f & IORESOURCE_MEM_64) ? " 64-bit" : "", (f & IORESOURCE_PREFETCH) ? " prefetchable" : "");
    }

    int pos = pci_find_capability(p, PCI_CAP_ID_EXP);
    if (pos) {
        u16 lnksta = 0;
        u32 lnkcap = 0;
        pci_read_config_dword(p, pos + 0x0c, &lnkcap);
        pci_read_config_word(p, pos + 0x12, &lnksta);
        printk(KERN_INFO "[nvidia]   PCIe link: gen %u x%u (capable of gen %u x%u)\n", lnksta & 0xf,
               (lnksta >> 4) & 0x3f, lnkcap & 0xf, (lnkcap >> 4) & 0x3f);
    }
    printk(KERN_INFO "[nvidia]   MSI %s, MSI-X %s, resizable BAR %s\n", pci_find_capability(p, PCI_CAP_ID_MSI) ? "yes" : "no",
           pci_find_capability(p, PCI_CAP_ID_MSIX) ? "yes" : "no",
           pci_find_ext_capability(p, PCI_EXT_CAP_ID_REBAR) ? "yes" : "no");

    struct rk_screen_info si;
    if (rk_screen_info(&si))
        printk(KERN_INFO "[nvidia]   boot framebuffer 0x%llx %ux%u, %u bpp, pitch %u\n", (unsigned long long)si.phys,
               si.width, si.height, si.depth, si.pitch);

    if (!(cmd & PCI_COMMAND_MEMORY) || !nv_bar_is_mem(p, 0)) {
        printk(KERN_WARNING "[nvidia]   BAR0 not decoded, not reading BOOT_0\n");
        return;
    }
    void __iomem *regs = pci_iomap(p, 0, 0x1000);
    if (!regs) {
        printk(KERN_WARNING "[nvidia]   could not map BAR0\n");
        return;
    }
    u32 boot0 = readl(regs + NV_PMC_BOOT_0);
    u32 boot42 = readl(regs + NV_PMC_BOOT_42);
    pci_iounmap(p, regs);
    /* BOOT_42: architecture in bits 29:24 (0x16 = Turing), implementation in 23:20. */
    printk(KERN_INFO "[nvidia]   PMC_BOOT_0 0x%08x, PMC_BOOT_42 0x%08x (architecture 0x%x, implementation 0x%x)%s\n",
           boot0, boot42, (boot42 >> 24) & 0x3f, (boot42 >> 20) & 0xf,
           boot0 == 0xffffffff ? " -- GPU not responding" : "");
}

static int nv_pci_probe(struct pci_dev *pci_dev, const struct pci_device_id *id) {
    nvidia_stack_t *sp = NULL;
    nv_dev_t *d = NULL;
    nv_state_t *nv;
    unsigned int i, j;

    printk(KERN_INFO "NVRM: probing %s: %04x:%04x, class 0x%06x\n", pci_name(pci_dev), pci_dev->vendor,
           pci_dev->device, pci_dev->class);
    nv_log_hardware(pci_dev);

    if (!rm_wait_for_bar_firewall(sp, pci_dev->domain, nv_bus(pci_dev), nv_slot(pci_dev), PCI_FUNC(pci_dev->devfn),
                                  pci_dev->device, pci_dev->subsystem_device)) {
        nv_printf(NV_DBG_ERRORS, "NVRM: failed to wait for bar firewall to lower\n");
        return -EIO;
    }

    if (!rm_is_supported_pci_device((pci_dev->class >> 16) & 0xff, (pci_dev->class >> 8) & 0xff, pci_dev->vendor,
                                    pci_dev->device, pci_dev->subsystem_vendor, pci_dev->subsystem_device, NV_FALSE)) {
        nv_printf(NV_DBG_ERRORS, "NVRM: ignoring the legacy GPU %s\n", pci_name(pci_dev));
        return -ENODEV;
    }
    num_probed_nv_devices++;

    if (pci_enable_device(pci_dev) != 0) {
        nv_printf(NV_DBG_ERRORS, "NVRM: pci_enable_device failed, aborting\n");
        return -EIO;
    }
    if (!nv_pci_validate_bars(pci_dev, NV_TRUE)) goto failed;

    d = kzalloc(sizeof *d, GFP_KERNEL);
    if (!d) goto failed;
    nv = &d->nv_state;
    memcpy(nv->cached_gpu_info.vbios_version, "??.??.??.??.??", 15);

    /* BAR0 (registers): the first memory BAR. */
    for (i = 0; i < NVRM_PCICFG_NUM_BARS; i++) {
        if (nv_bar_is_mem(pci_dev, i)) {
            nv->bars[NV_GPU_BAR_INDEX_REGS].offset = NVRM_PCICFG_BAR_OFFSET(i);
            nv->bars[NV_GPU_BAR_INDEX_REGS].cpu_address = pci_resource_start(pci_dev, i);
            nv->bars[NV_GPU_BAR_INDEX_REGS].size = pci_resource_len(pci_dev, i);
            break;
        }
    }
    nv->regs = &nv->bars[NV_GPU_BAR_INDEX_REGS];

    pci_set_drvdata(pci_dev, d);
    /* 32-bit until RM knows the chip (nv_set_dma_address_size). */
    dma_set_mask_and_coherent(&pci_dev->dev, DMA_BIT_MASK(32));

    d->pci_dev = pci_dev;
    d->dma_dev.dev = &pci_dev->dev;
    d->dma_dev.addressable_limit = DMA_BIT_MASK(32);
    nv->pci_info.vendor_id = pci_dev->vendor;
    nv->pci_info.device_id = pci_dev->device;
    nv->subsystem_id = pci_dev->subsystem_device;
    nv->subsystem_vendor = pci_dev->subsystem_vendor;
    nv->os_state = d;
    nv->dma_dev = &d->dma_dev;
    nv->pci_info.domain = pci_dev->domain;
    nv->pci_info.bus = nv_bus(pci_dev);
    nv->pci_info.slot = nv_slot(pci_dev);
    nv->handle = pci_dev;

    /* Linux's nv_lock_init_locks. */
    sema_init(&d->ldata_lock, 1);
    sema_init(&d->mmap_lock, 1);
    d->safe_to_mmap = NV_TRUE;
    d->irq = -1;
    atomic64_set(&d->usage_count, 0);
    if (!rm_init_event_locks(sp, nv)) goto err_free;

    NV_STATUS st = rm_is_supported_device(sp, nv);
    if (st != NV_OK) {
        nv_printf(NV_DBG_ERRORS, "NVRM: %s: rm_is_supported_device failed (0x%x)\n", pci_name(pci_dev), st);
        goto err_locks;
    }

    /* RM's per-GPU object and HAL. */
    if (!rm_init_private_state(sp, nv)) {
        nv_printf(NV_DBG_ERRORS, "NVRM: %s: rm_init_private_state() failed!\n", pci_name(pci_dev));
        goto err_locks;
    }

    if (!nv_pci_validate_bars(pci_dev, NV_FALSE)) goto err_private;

    /* (Linux resizes BAR1 here when NVreg_EnableResizableBar is set; it defaults off.) */

    /* The other two GPU BARs, in order, skipping the register BAR's slot. */
    for (i = 0, j = 0; i < NVRM_PCICFG_NUM_BARS && j < NV_GPU_NUM_BARS; i++) {
        if (j == NV_GPU_BAR_INDEX_REGS) {
            j++;
            continue;
        }
        if (nv_bar_is_mem(pci_dev, i)) {
            nv->bars[j].offset = NVRM_PCICFG_BAR_OFFSET(i);
            nv->bars[j].cpu_address = pci_resource_start(pci_dev, i);
            nv->bars[j].size = pci_resource_len(pci_dev, i);
            j++;
        }
    }
    nv->fb = &nv->bars[NV_GPU_BAR_INDEX_FB];
    nv->interrupt_line = pci_dev->irq_line;

    pci_set_master(pci_dev);

    /* Linux: "the firmware shadowed this device's ROM", i.e. it is the boot display.
     * We know that from where the firmware framebuffer is. */
    struct rk_screen_info si;
    nv->primary_vga = rk_screen_info(&si) && nv_console_mapped(nv, si.phys);

    nv_printf(NV_DBG_INFO, "NVRM: PCI:%04x:%02x:%02x.%x (%04x:%04x): BAR0 @ 0x%llx (%lluMB)\n", nv->pci_info.domain,
              nv->pci_info.bus, nv->pci_info.slot, PCI_FUNC(pci_dev->devfn), nv->pci_info.vendor_id,
              nv->pci_info.device_id, nv->regs->cpu_address, nv->regs->size >> 20);
    nv_printf(NV_DBG_INFO, "NVRM: PCI:%04x:%02x:%02x.%x (%04x:%04x): BAR1 @ 0x%llx (%lluMB)\n", nv->pci_info.domain,
              nv->pci_info.bus, nv->pci_info.slot, PCI_FUNC(pci_dev->devfn), nv->pci_info.vendor_id,
              nv->pci_info.device_id, nv->fb->cpu_address, nv->fb->size >> 20);

    /* Runtime power management stays off: no ACPI _PR3 (no AML interpreter). */
    rm_init_dynamic_power_management(sp, nv, NV_FALSE);

    const NvU8 *uuid = rm_get_gpu_uuid_raw(sp, nv);
    if (uuid)
        printk(KERN_INFO "NVRM: %s: GPU UUID GPU-%02x%02x%02x%02x-%02x%02x-%02x%02x-%02x%02x-%02x%02x%02x%02x%02x%02x\n",
               pci_name(pci_dev), uuid[0], uuid[1], uuid[2], uuid[3], uuid[4], uuid[5], uuid[6], uuid[7], uuid[8],
               uuid[9], uuid[10], uuid[11], uuid[12], uuid[13], uuid[14], uuid[15]);
    else
        printk(KERN_INFO "NVRM: %s: GPU UUID not available yet\n", pci_name(pci_dev));

    /* Whether this GPU runs RM on its GSP (required on Turing and later for the open
     * modules). Logged so the bare-metal log shows the decision. */
    rm_set_rm_firmware_requested(sp, nv);
    printk(KERN_INFO "NVRM: %s: GSP firmware %s\n", pci_name(pci_dev),
           nv->request_firmware ? "requested" : "not requested");

    /* Minor number: first free, as nv_linux_assign_minor_locked. */
    mutex_lock(&nv_devices_lock);
    NvU32 minor = 0;
    for (bool clash = true; clash; ) {
        clash = false;
        for (nv_dev_t *o = nv_devices; o; o = o->next)
            if (o->minor_num == minor) { minor++; clash = true; }
    }
    d->minor_num = minor;
    nv_dev_t **tail = &nv_devices;
    while (*tail) tail = &(*tail)->next;
    *tail = d;
    num_nv_devices++;
    mutex_unlock(&nv_devices_lock);

    rm_notify_gpu_addition(sp, nv);
    rm_enable_dynamic_power_management(sp, nv);

    printk(KERN_INFO "NVRM: %s: GPU probed as /dev/nvidia%u (not initialised: rm_init_adapter runs on open)\n",
           pci_name(pci_dev), minor);
    return 0;

err_private:
    rm_free_private_state(sp, nv);
err_locks:
    rm_destroy_event_locks(sp, nv);
err_free:
    kfree(d);
failed:
    pci_disable_device(pci_dev);
    pci_set_drvdata(pci_dev, NULL);
    return -EIO;
}

static void nv_pci_remove(struct pci_dev *pci_dev) {
    /* Not reached: the driver is never unregistered and nothing hot-unplugs. */
}

/* Linux's nv_pci_table: NVIDIA's VGA and 3D controllers. */
static const struct pci_device_id nv_pci_table[] = {
    { .vendor = 0x10de, .device = PCI_ANY_ID, .subvendor = PCI_ANY_ID, .subdevice = PCI_ANY_ID,
      .class = 0x030000, .class_mask = 0xffff00 },
    { .vendor = 0x10de, .device = PCI_ANY_ID, .subvendor = PCI_ANY_ID, .subdevice = PCI_ANY_ID,
      .class = 0x030200, .class_mask = 0xffff00 },
    { 0 }
};

static struct pci_driver nv_pci_driver = {
    .name = "nvidia",
    .id_table = nv_pci_table,
    .probe = nv_pci_probe,
    .remove = nv_pci_remove,
};

int nv_pci_register_driver(void) {
    int rc = pci_register_driver(&nv_pci_driver);
    if (rc == 0 && num_probed_nv_devices == 0)
        printk(KERN_INFO "NVRM: no NVIDIA GPU found (only the control device is available)\n");
    return rc;
}

/* ---------------- small PCI-side queries RM makes around probe ---------------- */

/* PCIe AtomicOp requests to the root port: Linux only enables them with
 * pci_enable_atomic_ops_to_root, which we don't have. RM carries on without. */
NV_STATUS NV_API_CALL os_enable_pci_req_atomics(void *handle, enum os_pci_req_atomics_type type) {
    return NV_ERR_NOT_SUPPORTED;
}

/* Linux: supported unless the GPU was initialised at probe time (it never is here). */
NvBool NV_API_CALL os_is_bif_reset_supported(void *pOsGpuInfo) { return NV_TRUE; }

/* Linux narrows [start, end] (the VGA BIOS emulation segment) to the iomem resource
 * that covers it. We keep no resource tree, so the range stays as RM gave it. */
void NV_API_CALL nv_get_updated_emu_seg(NvU32 *start, NvU32 *end) { }

/* Linux takes the console lock while RM reprograms the display, so fbcon doesn't
 * draw mid-modeset. Our fbcon draws through the GOP framebuffer only; nothing
 * conflicts until nvidia-modeset owns the screen, when this becomes KD_GRAPHICS. */
void NV_API_CALL os_disable_console_access(void) { }
void NV_API_CALL os_enable_console_access(void) { }
