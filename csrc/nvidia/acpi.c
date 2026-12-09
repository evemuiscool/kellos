/* rust-os glue for NVIDIA's resource manager: ACPI methods. rust-os parses ACPI tables
 * but has no AML interpreter, so every method is unsupported - the same answers as
 * NVIDIA's own glue on a Linux kernel without ACPI events (kernel-open/nvidia/
 * nv-acpi.c, !NV_LINUX_ACPI_EVENTS_SUPPORTED). RM falls back to defaults for _DSM
 * power/mux data and reads the VBIOS from the GPU's ROM instead of _ROM. */
#include "nv-glue.h"

void NV_API_CALL nv_acpi_methods_init(NvU32 *handlePresent) { *handlePresent = 0; }
void NV_API_CALL nv_acpi_methods_uninit(void) {}

NV_STATUS NV_API_CALL nv_acpi_method(NvU32 acpi_method, NvU32 function, NvU32 subFunction,
                                     void *inParams, NvU16 inParamSize, NvU32 *outStatus,
                                     void *outData, NvU16 *outDataSize) {
    return NV_ERR_NOT_SUPPORTED;
}

NV_STATUS NV_API_CALL nv_acpi_dsm_method(nv_state_t *nv, NvU8 *pAcpiDsmGuid, NvU32 acpiDsmRev,
                                         NvBool acpiNvpcfDsmFunction, NvU32 acpiDsmSubFunction,
                                         void *pInParams, NvU16 inParamSize, NvU32 *outStatus,
                                         void *pOutData, NvU16 *pSize) {
    return NV_ERR_NOT_SUPPORTED;
}

NV_STATUS NV_API_CALL nv_acpi_d3cold_dsm_for_upstream_port(nv_state_t *nv, NvU8 *pAcpiDsmGuid,
                                                           NvU32 acpiDsmRev, NvU32 acpiDsmSubFunction,
                                                           NvU32 *data) {
    return NV_ERR_NOT_SUPPORTED;
}

NV_STATUS NV_API_CALL nv_acpi_ddc_method(nv_state_t *nv, void *pEdidBuffer, NvU32 *pSize, NvBool bReadMultiBlock) {
    return NV_ERR_NOT_SUPPORTED;
}

NV_STATUS NV_API_CALL nv_acpi_rom_method(nv_state_t *nv, NvU32 *pInData, NvU32 *pOutData) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_acpi_dod_method(nv_state_t *nv, NvU32 *pOutData, NvU32 *pSize) { return NV_ERR_NOT_SUPPORTED; }
NV_STATUS NV_API_CALL nv_acpi_get_powersource(NvU32 *ac_plugged) { return NV_ERR_NOT_SUPPORTED; }

NV_STATUS NV_API_CALL nv_acpi_mux_method(nv_state_t *nv, NvU32 *pInOut, NvU32 muxAcpiId, const char *pMethodName) {
    return NV_ERR_NOT_SUPPORTED;
}

NvBool NV_API_CALL nv_acpi_is_battery_present(void) { return NV_FALSE; }
