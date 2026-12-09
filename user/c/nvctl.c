/* Talks to NVIDIA's resource manager through /dev/nvidiactl the way NVIDIA's own
 * user-space libraries start: check the driver version, list GPUs, allocate an RM
 * client, ask it for the driver's build version, free it. Built against NVIDIA's
 * ioctl headers (third_party/nvidia-open, from tools/build-nvidia.sh); without them it
 * only says so. Prints the version and exits 0 when everything matched.
 *
 *   nvctl            run the checks
 *   nvctl EXPECTED   also require the build version to be EXPECTED */
#include "sys.h"

#if __has_include("nv-ioctl.h") && __has_include("nvos.h")
#include "nv-ioctl.h"
#include "nv_escape.h"
#include "nvos.h"
#include "nvstatus.h"
#include "class/cl0000.h"
#include "ctrl/ctrl0000/ctrl0000system.h"
#include "ctrl/ctrl0000/ctrl0000gpu.h"

#define NV_IOCTL(nr, T) _IOWR_NV(NV_IOCTL_MAGIC, nr, sizeof(T))
#define _IOWR_NV(type, nr, size) ((3UL << 30) | ((unsigned long)(size) << 16) | ((unsigned long)(type) << 8) | (nr))

static long ioctl(int fd, unsigned long req, void *arg) { return syscall3(SYS_ioctl, fd, req, arg); }

static int failures;
static void fail(const char *what, long v) {
    print("nvctl: FAIL ");
    print(what);
    print(" (");
    print_num(v);
    print(")\n");
    failures++;
}
#define CHECK(c, v) do { if (!(c)) fail(#c, (long)(v)); } while (0)

static void nv_hex(unsigned long long v, int digits) {
    char b[17];
    for (int i = digits - 1; i >= 0; i--, v >>= 4) b[i] = "0123456789abcdef"[v & 0xf];
    b[digits] = 0;
    print(b);
}
static void copy(char *d, const char *s) { while ((*d++ = *s++)) {} }

/* An RM control call on `object` of `client`: returns the ioctl result, status in *st. */
static long rm_control(int fd, NvHandle client, NvHandle object, NvU32 cmd, void *params, NvU32 size, NvU32 *st) {
    NVOS54_PARAMETERS p = { .hClient = client, .hObject = object, .cmd = cmd,
                            .params = (NvP64)(unsigned long)params, .paramsSize = size };
    long r = ioctl(fd, NV_IOCTL(NV_ESC_RM_CONTROL, NVOS54_PARAMETERS), &p);
    *st = p.status;
    return r;
}

int main(int argc, char **argv) {
    const char *expected = argc > 1 ? argv[1] : 0;

    int fd = open("/dev/nvidiactl", O_RDWR, 0);
    if (fd < 0) { fail("open /dev/nvidiactl", fd); return 1; }

    /* 1. Version check, as libnvidia-* do first: query, then strict match. */
    nv_ioctl_rm_api_version_t ver = { .cmd = NV_RM_API_VERSION_CMD_QUERY };
    long r = ioctl(fd, NV_IOCTL(NV_ESC_CHECK_VERSION_STR, nv_ioctl_rm_api_version_t), &ver);
    CHECK(r == 0 && ver.reply == NV_RM_API_VERSION_REPLY_RECOGNIZED, r);
    char rm_version[NV_RM_API_VERSION_STRING_LENGTH];
    copy(rm_version, ver.versionString);

    nv_ioctl_rm_api_version_t strict = { .cmd = NV_RM_API_VERSION_CMD_STRICT };
    copy(strict.versionString, rm_version);
    r = ioctl(fd, NV_IOCTL(NV_ESC_CHECK_VERSION_STR, nv_ioctl_rm_api_version_t), &strict);
    CHECK(r == 0, r);

    nv_ioctl_rm_api_version_t wrong = { .cmd = NV_RM_API_VERSION_CMD_STRICT };
    copy(wrong.versionString, "1.2.3");
    r = ioctl(fd, NV_IOCTL(NV_ESC_CHECK_VERSION_STR, nv_ioctl_rm_api_version_t), &wrong);
    CHECK(r == -22 && streq(wrong.versionString, rm_version), r); /* EINVAL, RM's version back */

    /* 2. The GPU list (empty in QEMU; the probed GPUs on bare metal). */
    static nv_ioctl_card_info_t cards[32];
    for (int i = 0; i < 32; i++) cards[i].valid = 1;
    r = ioctl(fd, NV_IOCTL(NV_ESC_CARD_INFO, nv_ioctl_card_info_t[32]), cards);
    CHECK(r == 0, r);
    int ncards = 0;
    for (int i = 0; i < 32; i++) ncards += cards[i].valid != 0;

    /* 3. An RM client: the root of every object a process allocates. */
    NVOS21_PARAMETERS alloc = { .hClass = NV01_ROOT_CLIENT };
    r = ioctl(fd, NV_IOCTL(NV_ESC_RM_ALLOC, NVOS21_PARAMETERS), &alloc);
    CHECK(r == 0 && alloc.status == NV_OK && alloc.hObjectNew != 0, alloc.status);
    NvHandle client = alloc.hObjectNew;

    /* 4. Ask RM for its build version. */
    static NV0000_CTRL_SYSTEM_GET_BUILD_VERSION_V2_PARAMS bv;
    NvU32 st;
    r = rm_control(fd, client, client, NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2, &bv, sizeof bv, &st);
    CHECK(r == 0 && st == NV_OK, st);
    CHECK(streq(bv.driverVersionBuffer, rm_version), 0);
    if (expected) CHECK(streq(bv.driverVersionBuffer, expected), 0);
    char build_version[sizeof bv.driverVersionBuffer];
    copy(build_version, bv.driverVersionBuffer);

    /* 5. The GPUs RM knows (none probed in QEMU). */
    static NV0000_CTRL_GPU_GET_ATTACHED_IDS_PARAMS ids;
    r = rm_control(fd, client, client, NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS, &ids, sizeof ids, &st);
    CHECK(r == 0 && st == NV_OK, st);
    unsigned ngpus = 0;
    while (ngpus < NV0000_CTRL_GPU_MAX_ATTACHED_GPUS && ids.gpuIds[ngpus] != NV0000_CTRL_GPU_INVALID_ID) ngpus++;

    /* 6. Errors come back as RM status codes: a client that doesn't exist. */
    r = rm_control(fd, client + 1, client + 1, NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2, &bv, sizeof bv, &st);
    CHECK(r == 0 && st == NV_ERR_INVALID_CLIENT, st);

    /* 7. Free the client; using it afterwards fails. */
    NVOS00_PARAMETERS fr = { .hRoot = client, .hObjectParent = client, .hObjectOld = client };
    r = ioctl(fd, NV_IOCTL(NV_ESC_RM_FREE, NVOS00_PARAMETERS), &fr);
    CHECK(r == 0 && fr.status == NV_OK, fr.status);
    r = rm_control(fd, client, client, NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2, &bv, sizeof bv, &st);
    CHECK(st == NV_ERR_INVALID_CLIENT, st);

    /* 8. A second client, left for close() to clean up. */
    NVOS21_PARAMETERS alloc2 = { .hClass = NV01_ROOT_CLIENT };
    r = ioctl(fd, NV_IOCTL(NV_ESC_RM_ALLOC, NVOS21_PARAMETERS), &alloc2);
    CHECK(r == 0 && alloc2.status == NV_OK, alloc2.status);

    /* 9. Unknown escapes are refused. */
    r = ioctl(fd, NV_IOCTL(0x7f, NvU32), &st);
    CHECK(r == -22, r);
    CHECK(close(fd) == 0, 0);

    print("nvctl: RM ");
    print(build_version);
    print(", ");
    print_num(ncards);
    print(" cards, ");
    print_num(ngpus);
    print(" GPUs attached\n");
    /* One line per probed GPU, as on the bare-metal log. */
    for (int i = 0; i < 32; i++) {
        if (!cards[i].valid) continue;
        print("nvctl: /dev/nvidia");
        print_num(cards[i].minor_number);
        print(" ");
        nv_hex(cards[i].pci_info.domain, 4);
        print(":");
        nv_hex(cards[i].pci_info.bus, 2);
        print(":");
        nv_hex(cards[i].pci_info.slot, 2);
        print(".0 ");
        nv_hex(cards[i].pci_info.vendor_id, 4);
        print(":");
        nv_hex(cards[i].pci_info.device_id, 4);
        print(" regs 0x");
        nv_hex(cards[i].reg_address, 8);
        print(" fb 0x");
        nv_hex(cards[i].fb_address, 8);
        print(" (");
        print_num((long)(cards[i].fb_size >> 20));
        print(" MiB)\n");
    }
    if (failures) return 1;
    print("nvctl: ok\n");
    return 0;
}

#else
int main(void) {
    print("nvctl: built without NVIDIA's headers (run tools/build-nvidia.sh)\n");
    return 2;
}
#endif
