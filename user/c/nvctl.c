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
#include "class/cl0080.h"
#include "class/cl2080.h"
#include "ctrl/ctrl2080/ctrl2080gpu.h"
#include "ctrl/ctrl2080/ctrl2080fb.h"
#include "class/cl003e.h"
#include "class/cl0040.h"
#include "nv-unix-nvos-params-wrappers.h"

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

static long rm_alloc(int fd, NvHandle root, NvHandle parent, NvHandle handle, NvU32 cls, void *params, NvU32 *st) {
    NVOS21_PARAMETERS a = { .hRoot = root, .hObjectParent = parent, .hObjectNew = handle, .hClass = cls,
                            .pAllocParms = (NvP64)(unsigned long)params };
    long r = ioctl(fd, NV_IOCTL(NV_ESC_RM_ALLOC, NVOS21_PARAMETERS), &a);
    *st = a.status;
    return r;
}

#define MAP_SHARED 1

/* Map RM memory object `hMemory` into this process as NVIDIA's libraries do: RM
 * records the mapping on a fresh fd of `dev` (NV_ESC_RM_MAP_MEMORY), then that fd is
 * mmap()ed at offset 0. Returns the address (or 0); *mapfd and *cookie for unmapping. */
static volatile NvU32 *rm_map(int ctl, const char *dev, NvHandle client, NvHandle hDevice, NvHandle hMemory,
                              NvU64 size, int *mapfd, NvP64 *cookie) {
    *mapfd = open(dev, O_RDWR, 0);
    if (*mapfd < 0) { fail("open the mapping fd", *mapfd); return 0; }
    nv_ioctl_nvos33_parameters_with_fd m = { .params = { .hClient = client, .hDevice = hDevice, .hMemory = hMemory,
                                                         .offset = 0, .length = size }, .fd = *mapfd };
    long r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_MAP_MEMORY, nv_ioctl_nvos33_parameters_with_fd), &m);
    if (r != 0 || m.params.status != NV_OK) { fail("RM_MAP_MEMORY", m.params.status); close(*mapfd); return 0; }
    *cookie = m.params.pLinearAddress;
    void *p = mmap(0, size, PROT_READ | PROT_WRITE, MAP_SHARED, *mapfd, 0);
    if ((long)p < 0 && (long)p > -4096) { fail("mmap", (long)p); close(*mapfd); return 0; }
    return p;
}

static void rm_unmap(int ctl, NvHandle client, NvHandle hDevice, NvHandle hMemory, volatile NvU32 *p, NvU64 size,
                     int mapfd, NvP64 cookie) {
    munmap((void *)p, size);
    NVOS34_PARAMETERS u = { .hClient = client, .hDevice = hDevice, .hMemory = hMemory, .pLinearAddress = cookie };
    long r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_UNMAP_MEMORY, NVOS34_PARAMETERS), &u);
    CHECK(r == 0 && u.status == NV_OK, u.status);
    close(mapfd);
}

/* Allocate `size` bytes of class `cls` (video or system memory), map it, write a
 * pattern, unmap, map it again (a new fd and VMA) and check the pattern is still
 * there: the CPU really reaches that memory (for video memory: through BAR1). */
static void mem_test(int ctl, NvHandle client, NvHandle hDevice, const char *dev, NvU32 cls, NvU32 attr, NvU64 size,
                     const char *what) {
    const NvHandle hMem = 0xcaf00010;
    NvU32 st;
    NV_MEMORY_ALLOCATION_PARAMS ap = { .owner = client, .type = NVOS32_TYPE_IMAGE, .attr = attr, .size = size };
    long r = rm_alloc(ctl, client, hDevice, hMem, cls, &ap, &st);
    if (r != 0 || st != NV_OK) { fail(what, st); return; }
    size = ap.size;

    int mapfd;
    NvP64 cookie;
    volatile NvU32 *p = rm_map(ctl, dev, client, hDevice, hMem, size, &mapfd, &cookie);
    int bad = -1;
    if (p) {
        NvU64 words = size / 4;
        for (NvU64 i = 0; i < words; i += 61) p[i] = (NvU32)(0x5eed0000u ^ i);
        bad = 0;
        for (NvU64 i = 0; i < words; i += 61) bad += p[i] != (NvU32)(0x5eed0000u ^ i);
        rm_unmap(ctl, client, hDevice, hMem, p, size, mapfd, cookie);
        p = rm_map(ctl, dev, client, hDevice, hMem, size, &mapfd, &cookie);
        if (p) {
            for (NvU64 i = 0; i < words; i += 61) bad += p[i] != (NvU32)(0x5eed0000u ^ i);
            rm_unmap(ctl, client, hDevice, hMem, p, size, mapfd, cookie);
        } else {
            bad = -1;
        }
    }
    CHECK(bad == 0, bad);

    NVOS00_PARAMETERS f = { .hRoot = client, .hObjectParent = hDevice, .hObjectOld = hMem };
    r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_FREE, NVOS00_PARAMETERS), &f);
    CHECK(r == 0 && f.status == NV_OK, f.status);
    if (bad == 0) {
        print("nvctl: ");
        print(what);
        print(": ");
        print_num((long)(size >> 10));
        print(" KiB mapped, written and read back\n");
    }
}

/* Bring up GPU `minor` and ask it for its name and memory size, as a CUDA or GL
 * driver starts: open /dev/nvidiaN (the kernel runs rm_init_adapter on the first
 * open: GSP boot, memory, engines), then on the control device a client, the GPU's
 * device and subdevice objects, and two control calls on the subdevice. */
static void gpu_test(unsigned minor) {
    char path[] = "/dev/nvidia\0\0\0";
    if (minor >= 100) { path[11] = '0' + minor / 100; path[12] = '0' + minor / 10 % 10; path[13] = '0' + minor % 10; }
    else if (minor >= 10) { path[11] = '0' + minor / 10; path[12] = '0' + minor % 10; }
    else path[11] = '0' + minor;

    print("nvctl: opening ");
    print(path);
    print(" (GPU bring-up)...\n");
    int gfd = open(path, O_RDWR, 0);
    if (gfd < 0) { fail("open GPU (see the kernel log for rm_init_adapter)", gfd); return; }
    print("nvctl: GPU initialised\n");

    int fd = open("/dev/nvidiactl", O_RDWR, 0);
    if (fd < 0) { fail("open /dev/nvidiactl", fd); close(gfd); return; }
    NvU32 st;
    NvHandle client = 0;
    {
        NVOS21_PARAMETERS a = { .hClass = NV01_ROOT_CLIENT };
        long r = ioctl(fd, NV_IOCTL(NV_ESC_RM_ALLOC, NVOS21_PARAMETERS), &a);
        if (r != 0 || a.status != NV_OK) { fail("alloc client", a.status); goto out; }
        client = a.hObjectNew;
    }

    static NV0000_CTRL_GPU_GET_ATTACHED_IDS_PARAMS ids;
    long r = rm_control(fd, client, client, NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS, &ids, sizeof ids, &st);
    if (r != 0 || st != NV_OK || ids.gpuIds[0] == NV0000_CTRL_GPU_INVALID_ID) { fail("GPU_GET_ATTACHED_IDS", st); goto out; }

    NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS info = { .gpuId = ids.gpuIds[0] };
    r = rm_control(fd, client, client, NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &info, sizeof info, &st);
    if (r != 0 || st != NV_OK) { fail("GPU_GET_ID_INFO_V2", st); goto out; }

    const NvHandle hDevice = 0xcaf00001, hSubdevice = 0xcaf00002;
    NV0080_ALLOC_PARAMETERS dev = { .deviceId = info.deviceInstance };
    r = rm_alloc(fd, client, client, hDevice, NV01_DEVICE_0, &dev, &st);
    if (r != 0 || st != NV_OK) { fail("alloc NV01_DEVICE_0", st); goto out; }
    NV2080_ALLOC_PARAMETERS sub = { .subDeviceId = 0 };
    r = rm_alloc(fd, client, hDevice, hSubdevice, NV20_SUBDEVICE_0, &sub, &st);
    if (r != 0 || st != NV_OK) { fail("alloc NV20_SUBDEVICE_0", st); goto out; }

    static NV2080_CTRL_GPU_GET_NAME_STRING_PARAMS name;
    name.gpuNameStringFlags = NV2080_CTRL_GPU_GET_NAME_STRING_FLAGS_TYPE_ASCII;
    r = rm_control(fd, client, hSubdevice, NV2080_CTRL_CMD_GPU_GET_NAME_STRING, &name, sizeof name, &st);
    if (r != 0 || st != NV_OK) { fail("GPU_GET_NAME_STRING", st); goto out; }

    static NV2080_CTRL_FB_GET_INFO_V2_PARAMS fb;
    fb.fbInfoListSize = 1;
    fb.fbInfoList[0].index = NV2080_CTRL_FB_INFO_INDEX_TOTAL_RAM_SIZE;
    r = rm_control(fd, client, hSubdevice, NV2080_CTRL_CMD_FB_GET_INFO_V2, &fb, sizeof fb, &st);
    if (r != 0 || st != NV_OK) { fail("FB_GET_INFO_V2", st); goto out; }

    print("nvctl: GPU ");
    print_num(minor);
    print(": ");
    print((const char *)name.gpuNameString.ascii);
    print(", ");
    print_num((long)(fb.fbInfoList[0].data >> 10)); /* KiB -> MiB */
    print(" MiB video memory\n");

    /* Memory the CPU maps: video memory through BAR1 (/dev/nvidiaN), and system
     * memory RM allocated (/dev/nvidiactl). */
    mem_test(fd, client, hDevice, path, NV01_MEMORY_LOCAL_USER,
             DRF_DEF(OS32, _ATTR, _LOCATION, _VIDMEM) | DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS),
             1 << 20, "video memory");
    mem_test(fd, client, hDevice, "/dev/nvidiactl", NV01_MEMORY_SYSTEM,
             DRF_DEF(OS32, _ATTR, _LOCATION, _PCI) | DRF_DEF(OS32, _ATTR, _COHERENCY, _CACHED),
             64 << 10, "system memory");

out:
    close(fd); /* frees the client and its objects */
    close(gfd); /* last close: the GPU is shut down again */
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
    /* Then bring each GPU up (bare metal only: QEMU has none). */
    for (int i = 0; i < 32; i++)
        if (cards[i].valid) gpu_test(cards[i].minor_number);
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
