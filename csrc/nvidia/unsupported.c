/* rust-os glue for NVIDIA's resource manager: the features this machine does not have.
 *
 * nv-kernel.o references the OS side of every feature RM supports on any platform.
 * Ours is one PCIe GPU on an x86 PC, so most of those answer "not supported", in the
 * way Linux's glue answers when the matching kernel config is off (each group says
 * which). None of this should ever do real work; the cheap ones (memory, strings) are
 * implemented anyway, since NVIDIA's libraries call them while initialising.
 *
 * Groups: libspdm crypto, NVLink core, NVSwitch, Tegra/SoC, NUMA/EGM/CXL, cgroups,
 * IMEX, vGPU, crash log, I2C, dma-buf, peer-to-peer and UVM. */
#include "nv-glue.h"
#include "nvlink_os.h"
#include "export_nvswitch.h"

/* ---------------- libspdm crypto ----------------
 * SPDM attests the GPU for confidential computing (Hopper and later). Linux backs it
 * with the kernel crypto API (libspdm_*.c, USE_LKCA); without a backend every call
 * fails. All libspdm entry points return bool, a pointer, an int status or nothing:
 * false/NULL/0 is "failed" for each, and libspdm_check_crypto_backend() == false
 * tells RM up front that there is no crypto. The arguments are ignored, so the
 * prototypes are left out (they live in internal_crypt_lib.h, which needs Linux's
 * crypto headers). */
#define SPDM_FAIL(name) long name(void); long name(void) { return 0; }
SPDM_FAIL(libspdm_check_crypto_backend)
SPDM_FAIL(libspdm_random_bytes)
SPDM_FAIL(libspdm_encode_base64) SPDM_FAIL(libspdm_decode_base64) SPDM_FAIL(libspdm_asn1_get_tag)
SPDM_FAIL(libspdm_aead_aes_gcm_encrypt) SPDM_FAIL(libspdm_aead_aes_gcm_decrypt)
SPDM_FAIL(libspdm_aead_aes_gcm_encrypt_prealloc) SPDM_FAIL(libspdm_aead_aes_gcm_decrypt_prealloc)
SPDM_FAIL(libspdm_aead_gcm_prealloc) SPDM_FAIL(libspdm_aead_free)
SPDM_FAIL(libspdm_ec_new_by_nid) SPDM_FAIL(libspdm_ec_free) SPDM_FAIL(libspdm_ec_generate_key)
SPDM_FAIL(libspdm_ec_compute_key) SPDM_FAIL(libspdm_ec_get_public_key_from_x509)
SPDM_FAIL(libspdm_ecdsa_sign) SPDM_FAIL(libspdm_ecdsa_verify)
SPDM_FAIL(libspdm_hkdf_sha256_extract) SPDM_FAIL(libspdm_hkdf_sha256_expand)
SPDM_FAIL(libspdm_hkdf_sha384_extract) SPDM_FAIL(libspdm_hkdf_sha384_expand)
SPDM_FAIL(libspdm_hmac_sha256_new) SPDM_FAIL(libspdm_hmac_sha256_free) SPDM_FAIL(libspdm_hmac_sha256_set_key)
SPDM_FAIL(libspdm_hmac_sha256_duplicate) SPDM_FAIL(libspdm_hmac_sha256_update)
SPDM_FAIL(libspdm_hmac_sha256_final) SPDM_FAIL(libspdm_hmac_sha256_all)
SPDM_FAIL(libspdm_hmac_sha384_new) SPDM_FAIL(libspdm_hmac_sha384_free) SPDM_FAIL(libspdm_hmac_sha384_set_key)
SPDM_FAIL(libspdm_hmac_sha384_duplicate) SPDM_FAIL(libspdm_hmac_sha384_update)
SPDM_FAIL(libspdm_hmac_sha384_final) SPDM_FAIL(libspdm_hmac_sha384_all)
SPDM_FAIL(libspdm_rsa_new) SPDM_FAIL(libspdm_rsa_free) SPDM_FAIL(libspdm_rsa_set_key)
SPDM_FAIL(libspdm_rsa_pss_sign) SPDM_FAIL(libspdm_rsa_pss_verify) SPDM_FAIL(libspdm_rsa_get_public_key_from_x509)
SPDM_FAIL(libspdm_sha256_new) SPDM_FAIL(libspdm_sha256_free) SPDM_FAIL(libspdm_sha256_init)
SPDM_FAIL(libspdm_sha256_duplicate) SPDM_FAIL(libspdm_sha256_update) SPDM_FAIL(libspdm_sha256_final)
SPDM_FAIL(libspdm_sha256_hash_all)
SPDM_FAIL(libspdm_sha384_new) SPDM_FAIL(libspdm_sha384_free) SPDM_FAIL(libspdm_sha384_init)
SPDM_FAIL(libspdm_sha384_duplicate) SPDM_FAIL(libspdm_sha384_update) SPDM_FAIL(libspdm_sha384_final)
SPDM_FAIL(libspdm_sha384_hash_all)
SPDM_FAIL(libspdm_x509_get_cert_from_cert_chain) SPDM_FAIL(libspdm_x509_verify_cert)
SPDM_FAIL(libspdm_x509_verify_cert_chain) SPDM_FAIL(libspdm_x509_get_extended_basic_constraints)
SPDM_FAIL(libspdm_x509_get_extended_key_usage) SPDM_FAIL(libspdm_x509_get_extension_data)
SPDM_FAIL(libspdm_x509_get_issuer_name) SPDM_FAIL(libspdm_x509_get_subject_name)
SPDM_FAIL(libspdm_x509_get_key_usage) SPDM_FAIL(libspdm_x509_get_serial_number)
SPDM_FAIL(libspdm_x509_get_signature_algorithm) SPDM_FAIL(libspdm_x509_get_validity)
SPDM_FAIL(libspdm_x509_get_version) SPDM_FAIL(libspdm_x509_set_date_time)
SPDM_FAIL(libspdm_x509_compare_date_time)

/* ---------------- NVLink core library (nvlink_os.h) ----------------
 * The core library inside nv-kernel.o initialises even with no links; these are the
 * OS services it uses (Linux: nvlink_linux.c). */
void *nvlink_malloc(NvLength size) { return kmalloc(size, GFP_KERNEL); }
void nvlink_free(void *p) { kfree(p); }
void *nvlink_memset(void *p, int c, NvLength n) { return memset(p, c, n); }
void *nvlink_memcpy(void *d, const void *s, NvLength n) { return memcpy(d, s, n); }
char *nvlink_strcpy(char *d, const char *s) { return strcpy(d, s); }
NvLength nvlink_strlen(const char *s) { return strlen(s); }
int nvlink_strcmp(const char *a, const char *b) { return strcmp(a, b); }
void nvlink_assert(int expression) { WARN_ON(!expression); }
void nvlink_sleep(unsigned int ms) { msleep(ms); }
int nvlink_is_admin(void) { return NV_TRUE; }
NvU64 nvlink_get_platform_time(void) { return ktime_get_ns(); }

void *nvlink_allocLock(void) {
    struct semaphore *s = kmalloc(sizeof *s, GFP_KERNEL);
    if (s) sema_init(s, 1);
    return s;
}
void nvlink_acquireLock(void *l) { down(l); }
void nvlink_releaseLock(void *l) { up(l); }
void nvlink_freeLock(void *l) { if (l) { sema_destroy(l); kfree(l); } }

/* No fabric manager runs here. */
NvlStatus nvlink_acquire_fabric_mgmt_cap(void *osPrivate, NvU64 capDescriptor) { return -NVL_ERR_NOT_SUPPORTED; }
int nvlink_is_fabric_manager(void *osPrivate) { return 0; }

/* ---------------- NVSwitch (export_nvswitch.h) ----------------
 * Only an NVSwitch PCI function (a DGX baseboard) ever gets here; we never probe one.
 * The plain services work; device-facing ones fail. */
void *nvswitch_os_malloc_trace(NvLength size, const char *file, NvU32 line) { return kmalloc(size, GFP_KERNEL); }
void nvswitch_os_free(void *p) { kfree(p); }
NvLength nvswitch_os_strlen(const char *s) { return strlen(s); }
char *nvswitch_os_strncpy(char *d, const char *s, NvLength n) { return strncpy(d, s, n); }
int nvswitch_os_strncmp(const char *a, const char *b, NvLength n) { return strncmp(a, b, n); }
void *nvswitch_os_memset(void *p, int c, NvLength n) { return memset(p, c, n); }
void *nvswitch_os_memcpy(void *d, const void *s, NvLength n) { return memcpy(d, s, n); }
NvU32 nvswitch_os_mem_read32(const volatile void *a) { return readl((const void __iomem *)a); }
void nvswitch_os_mem_write32(volatile void *a, NvU32 v) { writel(v, (void __iomem *)a); }
void nvswitch_os_sleep(unsigned int ms) { msleep(ms); }
NvU64 nvswitch_os_get_platform_time(void) { return ktime_get_ns(); }
NvU64 nvswitch_os_get_platform_time_epoch(void) { return ktime_get_real_ns(); }
int nvswitch_os_is_admin(void) { return NV_TRUE; }
int nvswitch_os_is_fabric_manager(void *osPrivate) { return 0; }
NvlStatus nvswitch_os_acquire_fabric_mgmt_cap(void *osPrivate, NvU64 capDescriptor) { return -NVL_ERR_NOT_SUPPORTED; }
NvBool nvswitch_os_is_uuid_in_blacklist(NvUuid *uuid) { return NV_FALSE; }
void nvswitch_os_override_platform(void *os_handle, NvBool *rtlsim) { *rtlsim = NV_FALSE; }
NvlStatus nvswitch_os_read_registry_dword(void *os_handle, const char *name, NvU32 *data) { return -NVL_ERR_GENERIC; }
NvlStatus nvswitch_os_get_pid(NvU32 *pPid) { *pPid = os_get_current_process(); return NVL_SUCCESS; }

NvlStatus nvswitch_os_get_os_version(NvU32 *major, NvU32 *minor, NvU32 *build) {
    if (major) *major = 0;
    if (minor) *minor = 1;
    if (build) *build = 0;
    return NVL_SUCCESS;
}

NvlStatus nvswitch_os_get_supported_register_events_params(NvBool *many, NvBool *os_descriptor) {
    *many = NV_FALSE;
    *os_descriptor = NV_FALSE;
    return NVL_SUCCESS;
}

NvlStatus nvswitch_os_add_client_event(void *h, void *p, NvU32 id) { return -NVL_ERR_NOT_SUPPORTED; }
NvlStatus nvswitch_os_remove_client_event(void *h, void *p) { return NVL_SUCCESS; }
NvlStatus nvswitch_os_notify_client_event(void *h, void *p, NvU32 id) { return -NVL_ERR_NOT_SUPPORTED; }

NvlStatus nvswitch_os_alloc_contig_memory(void *h, void **virt, NvU32 size, NvBool dma32) { return -NVL_NO_MEM; }
void nvswitch_os_free_contig_memory(void *h, void *virt, NvU32 size) {}
NvlStatus nvswitch_os_map_dma_region(void *h, void *cpu, NvU64 *dma, NvU32 size, NvU32 dir) { return -NVL_ERR_NOT_SUPPORTED; }
NvlStatus nvswitch_os_unmap_dma_region(void *h, void *cpu, NvU64 dma, NvU32 size, NvU32 dir) { return -NVL_ERR_NOT_SUPPORTED; }
NvlStatus nvswitch_os_set_dma_mask(void *h, NvU32 width) { return -NVL_ERR_NOT_SUPPORTED; }
NvlStatus nvswitch_os_sync_dma_region_for_cpu(void *h, NvU64 dma, NvU32 size, NvU32 dir) { return -NVL_ERR_NOT_SUPPORTED; }
NvlStatus nvswitch_os_sync_dma_region_for_device(void *h, NvU64 dma, NvU32 size, NvU32 dir) { return -NVL_ERR_NOT_SUPPORTED; }

int nvswitch_os_vsnprintf(char *buf, NvLength size, const char *fmt, va_list ap) { return vsnprintf(buf, size, fmt, ap); }

int nvswitch_os_snprintf(char *buf, NvLength size, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, size, fmt, ap);
    va_end(ap);
    return n;
}

void nvswitch_os_print(int level, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    nv_vlog(NV_DBG_ERRORS, fmt, ap);
    va_end(ap);
}

void nvswitch_os_assert_log(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    nv_vlog(NV_DBG_ERRORS, fmt, ap);
    va_end(ap);
    WARN_ON(1);
}

void nvswitch_os_report_error(void *h, NvU32 code, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    nv_vlog(NV_DBG_ERRORS, fmt, ap);
    va_end(ap);
}

/* ---------------- Tegra / SoC display ----------------
 * BPMP firmware calls, the DCE display coprocessor, IMP bandwidth, SoC clocks,
 * host1x syncpoints, SMMU stream IDs, backlight, SoC interrupts. Linux builds these
 * only for platform (non-PCI) display devices (NV_SUPPORTS_PLATFORM_DISPLAY_DEVICE). */
NV_STATUS NV_API_CALL nv_bpmp_send_mrq(nv_state_t *nv, NvU32 mrq, const void *req, NvU32 req_size,
                                       void *resp, NvU32 resp_size, NvS32 *ret, NvS32 *api_ret) {
    return NV_ERR_NOT_SUPPORTED;
}
NV_STATUS NV_API_CALL nv_tegra_dce_register_ipc_client(NvU32 type, void *data, nvTegraDceClientIpcCallback cb, NvU32 *handle) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_tegra_dce_client_ipc_send_recv(NvU32 handle, void *msg, NvU32 len) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_tegra_dce_unregister_ipc_client(NvU32 handle) { return NV_ERR_NOT_SUPPORTED; }
NvU32 NV_API_CALL nv_tegra_get_rm_interface_type(NvU32 type) { return 0; }
NV_STATUS NV_API_CALL nv_imp_get_import_data(TEGRA_IMP_IMPORT_DATA *d) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_imp_get_uefi_data(nv_state_t *nv, NvU32 *iso, NvU32 *floor) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_imp_enable_disable_rfl(nv_state_t *nv, NvBool on) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_imp_icc_set_bw(nv_state_t *nv, NvU32 avg, NvU32 floor) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_enable_clk(nv_state_t *nv, TEGRASOC_WHICH_CLK c) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_disable_clk(nv_state_t *nv, TEGRASOC_WHICH_CLK c) {}
NV_STATUS NV_API_CALL nv_get_max_freq(nv_state_t *nv, TEGRASOC_WHICH_CLK c, NvU32 *f) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_set_freq(nv_state_t *nv, TEGRASOC_WHICH_CLK c, NvU32 f) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_get_syncpoint_aperture(NvU32 id, NvU64 *base, NvU64 *offset, NvU32 *size) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_get_disp_smmu_stream_ids(nv_state_t *nv, NvU32 *iso, NvU32 *niso) { *iso = *niso = 0; }
NV_STATUS NV_API_CALL nv_get_tegra_brightness_level(nv_state_t *nv, NvU32 *level) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_set_tegra_brightness_level(nv_state_t *nv, NvU32 level) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_get_num_dpaux_instances(nv_state_t *nv, NvU32 *n) { *n = 0; return NV_OK; }
void NV_API_CALL nv_control_soc_irqs(nv_state_t *nv, NvBool enable) {}
nv_soc_irq_type_t NV_API_CALL nv_get_current_irq_type(nv_state_t *nv) { return NV_SOC_IRQ_INVALID_TYPE; }
NV_STATUS NV_API_CALL nv_get_current_irq_priv_data(nv_state_t *nv, NvU32 *data) { return NV_ERR_NOT_SUPPORTED; }
NvBool NV_API_CALL nv_pci_tegra_pm_init(nv_state_t *nv) { return NV_FALSE; }
void NV_API_CALL nv_pci_tegra_pm_deinit(nv_state_t *nv) {}
NV_STATUS NV_API_CALL os_tegra_igpu_perf_boost(void *handle, NvBool enable, NvU32 ms) { return NV_ERR_NOT_SUPPORTED; }

/* ---------------- NUMA, EGM, CXL ----------------
 * GPU memory onlined as a NUMA node and extended GPU memory exist on coherent
 * platforms (Grace Hopper) only. As Linux without CONFIG_NUMA / memory hotplug. */
NV_STATUS NV_API_CALL os_alloc_pages_node(NvS32 nid, NvU32 size, NvU32 flag, NvU64 *addr) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL os_get_numa_node_memory_usage(NvS32 nid, NvU64 *free, NvU64 *total) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL os_numa_add_gpu_memory(void *h, NvU64 off, NvU64 size, NvU32 *nid) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL os_numa_remove_gpu_memory(void *h, NvU64 off, NvU64 size, NvU32 nid) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL os_numa_memblock_size(NvU64 *size) { return NV_ERR_INVALID_STATE; } /* never set (NV_ESC_SYS_PARAMS) */
NV_STATUS NV_API_CALL os_offline_page_at_address(NvU64 address) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_get_egm_info(nv_state_t *nv, NvU64 *phys, NvU64 *size, NvS32 *nid) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_pci_cxl_set_caching(nv_state_t *nv, NvBool on) {}
NV_STATUS NV_API_CALL os_iommu_sva_bind(void *arg, void **handle, NvU32 *pasid) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL os_iommu_sva_unbind(void *handle) {}

/* ---------------- cgroups, IMEX, vGPU, crash log ----------------
 * No cgroups (Linux without the misc/dmem controllers: "none", uncharged), no IMEX
 * channels (multi-node memory export), no vGPU host, no kernel crash-log records. */
NvU32 NV_API_CALL os_cgroup_implementation(void) { return OS_CGROUP_IMPL_NONE; }
void *NV_API_CALL os_cgroup_for_pid(int pid, void *pidInfo) { return NULL; }
void *NV_API_CALL os_cgroup_get_from_fd(NvU32 fd) { return NULL; }
void NV_API_CALL os_cgroup_put(void *cgroup) {}
void *NV_API_CALL os_dmem_cgroup_register_region(NvU64 size, const char *name) { return NULL; }
void NV_API_CALL os_dmem_cgroup_unregister_region(void *region) {}
NV_STATUS NV_API_CALL os_dmem_cgroup_try_charge(void *region, NvU64 size, void **pool, void **limit) { return NV_OK; }
void NV_API_CALL os_dmem_cgroup_uncharge(void *pool, NvU64 size) {}
NvS32 NV_API_CALL os_imex_channel_count(void) { return 0; }
NvS32 NV_API_CALL os_imex_channel_get(NvU64 descriptor) { return -1; }
NV_STATUS NV_API_CALL os_call_vgpu_vfio(void *data, NvU32 cmd) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL os_inject_vgx_msi(NvU16 guest, NvU64 addr, NvU32 data) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL os_add_record_for_crashLog(void *buf, NvU32 size) {}
void NV_API_CALL os_delete_record_for_crashLog(void *buf) {}

/* ---------------- I2C ----------------
 * RM exposes the GPU's DDC/I2C buses to the OS's I2C core. We have none: as
 * nv-i2c.c without CONFIG_I2C. */
void *NV_API_CALL nv_i2c_add_adapter(nv_state_t *nv, NvU32 port) { return NULL; }
void NV_API_CALL nv_i2c_del_adapter(nv_state_t *nv, void *data) {}
NV_STATUS NV_API_CALL nv_i2c_transfer(nv_state_t *nv, NvU32 port, NvU8 addr, nv_i2c_msg_t *msgs, int n) { return NV_OK; }
void NV_API_CALL nv_i2c_unregister_clients(nv_state_t *nv) {}
NV_STATUS NV_API_CALL nv_i2c_bus_status(nv_state_t *nv, NvU32 port, NvS32 *scl, NvS32 *sda) { return NV_ERR_GENERIC; }

/* ---------------- dma-buf, peer-to-peer, UVM ----------------
 * No dma-buf framework (os_dma_buf_enabled is false), no peer GPUs or third-party
 * PCIe peers, and no nvidia-uvm module to forward faults to. */
NV_STATUS NV_API_CALL nv_dma_import_dma_buf(nv_dma_device_t *d, struct dma_buf *buf, NvBool ro, NvU32 *size,
                                            struct sg_table **sgt, nv_dma_buf_t **h) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_dma_import_from_fd(nv_dma_device_t *d, NvS32 fd, NvBool ro, NvU32 *size,
                                            struct sg_table **sgt, nv_dma_buf_t **h) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_dma_release_dma_buf(nv_dma_buf_t *h) {}
NV_STATUS NV_API_CALL nv_dma_import_sgt(nv_dma_device_t *d, struct sg_table *sgt, struct drm_gem_object *gem) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_dma_release_sgt(struct sg_table *sgt, struct drm_gem_object *gem) {}
NV_STATUS NV_API_CALL nv_dma_map_peer(nv_dma_device_t *d, nv_dma_device_t *peer, NvU8 bar, NvU64 pages, NvU64 *va) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_dma_unmap_peer(nv_dma_device_t *d, NvU64 pages, NvU64 va) {}
void *NV_API_CALL nv_dma_get_dev_pagemap(NvU64 pfn) { return NULL; }
void NV_API_CALL nv_dma_put_dev_pagemap(void *pgmap) {}
NvBool NV_API_CALL nv_grdma_pci_topology_supported(nv_state_t *nv, nv_dma_device_t *d) { return NV_FALSE; }
NV_STATUS NV_API_CALL nv_register_peer_io_mem(nv_state_t *nv, NvU64 *phys, NvU64 pages, void **priv) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_unregister_peer_io_mem(nv_state_t *nv, void *priv) {}
void NV_API_CALL nv_schedule_uvm_isr(nv_state_t *nv) {}
NV_STATUS NV_API_CALL nv_schedule_uvm_drain_p2p(NvU8 *uuid) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_schedule_uvm_resume_p2p(NvU8 *uuid) {}
NV_STATUS NV_API_CALL nv_acquire_fabric_mgmt_cap(int fd, int *duped_fd) { return NV_ERR_NOT_SUPPORTED; }

/* ---------------- runtime power management ----------------
 * No runtime D3 (RTD3) or GC6: the GPU stays powered while the system runs, as
 * Linux with NVreg_DynamicPowerManagement=0 / without CONFIG_PM. */
NvBool NV_API_CALL nv_dynamic_power_available(nv_state_t *nv) { return NV_FALSE; }
void NV_API_CALL nv_allow_runtime_suspend(nv_state_t *nv) {}
void NV_API_CALL nv_disallow_runtime_suspend(nv_state_t *nv) {}
NV_STATUS NV_API_CALL nv_indicate_idle(nv_state_t *nv) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_indicate_not_idle(nv_state_t *nv) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL nv_idle_holdoff(nv_state_t *nv) {}
void NV_API_CALL nv_audio_dynamic_power(nv_state_t *nv) {}

/* ---------------- temporary files ----------------
 * RM saves video memory to an unlinked temporary file across suspend
 * (NVreg_TemporaryFilePath). No suspend here, so no file: RM's callers handle the
 * error. The other three are only reached with a file. */
NV_STATUS NV_API_CALL os_open_temporary_file(void **ppFile) { return NV_ERR_NOT_SUPPORTED; }
void NV_API_CALL os_close_file(void *pFile) {}
NV_STATUS NV_API_CALL os_write_file(void *pFile, NvU8 *pBuffer, NvU64 size, NvU64 offset) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL os_read_file(void *pFile, NvU8 *pBuffer, NvU64 size, NvU64 offset) { return NV_ERR_NOT_SUPPORTED; }
