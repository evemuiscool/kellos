/* rust-os glue for NVIDIA's resource manager: what RM asks about the machine
 * (firmware tables, chassis, power management). */
#include "nv-glue.h"

/* ---------------- firmware tables ---------------- */

NV_STATUS NV_API_CALL os_get_acpi_rsdp_from_uefi(NvU32 *pRsdpAddr) {
    if (pRsdpAddr == NULL) return NV_ERR_INVALID_STATE;
    u64 rsdp = rk_efi_booted() ? rk_acpi_rsdp() : 0;
    *pRsdpAddr = (NvU32)rsdp;
    return rsdp && rsdp <= 0xffffffffULL ? NV_OK : NV_ERR_NOT_SUPPORTED;
}

/* SMBIOS entry point: "_SM3_" (64-bit, SMBIOS 3) or "_SM_" (32-bit), on a 16-byte
 * boundary in the legacy BIOS area, with a byte checksum of zero. UEFI firmware
 * publishes it in the EFI configuration table instead, which the bootloader does not
 * hand over; most PC firmware also keeps the legacy copy. */
#define SMBIOS_LEGACY_BASE 0xF0000
#define SMBIOS_LEGACY_SIZE 0x10000

static bool checksum_ok(const u8 *p, size_t n) {
    u8 sum = 0;
    for (size_t i = 0; i < n; i++) sum += p[i];
    return sum == 0;
}

NV_STATUS NV_API_CALL os_get_smbios_header(NvU64 *pSmbsAddr) {
    const u8 *base = phys_to_virt(SMBIOS_LEGACY_BASE);
    for (size_t off = 0; off < SMBIOS_LEGACY_SIZE; off += 16) {
        const u8 *p = base + off;
        if (!memcmp(p, "_SM3_", 5) && p[6] <= 32 && checksum_ok(p, p[6])) {
            *pSmbsAddr = SMBIOS_LEGACY_BASE + off;
            return NV_OK;
        }
        if (!memcmp(p, "_SM_", 4) && p[5] <= 32 && checksum_ok(p, p[5])) {
            *pSmbsAddr = SMBIOS_LEGACY_BASE + off;
            return NV_OK;
        }
    }
    return NV_ERR_OPERATING_SYSTEM;
}

/* ---------------- chassis and power management ---------------- */

/* Linux reads the DMI chassis type (9 laptop, 10 notebook). The target machine is a
 * desktop; parse SMBIOS type 3 here if rust-os ever runs on a laptop GPU. */
NvBool NV_API_CALL nv_is_chassis_notebook(void) { return NV_FALSE; }

/* No S0ix/s2idle, no runtime power management: the GPU stays powered. */
NvBool NV_API_CALL nv_platform_supports_s0ix(void) { return NV_FALSE; }
NvBool NV_API_CALL nv_s2idle_pm_configured(void) { return NV_FALSE; }
NvBool NV_API_CALL os_supports_kernel_suspend_notifiers(void) { return NV_FALSE; }
