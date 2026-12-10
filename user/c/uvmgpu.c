/* nvidia-uvm with a real GPU (bare metal): what CUDA asks of UVM before it runs any
 * kernel, driven by hand through /dev/nvidiactl and /dev/nvidia-uvm:
 *
 *   1. RM: bring the GPU up (open /dev/nvidia0), client, device, subdevice, the GPU's
 *      UUID (GPU_GET_GID_INFO, binary SHA-1: what UVM keys GPUs by)
 *   2. UVM_INITIALIZE, UVM_REGISTER_GPU: UVM retains the GPU: its own RM device,
 *      memory manager, copy-engine channels, fault buffers, interrupts
 *   3. an RM GPU VA space (FERMI_VASPACE_A, externally owned, page faulting) and
 *      UVM_REGISTER_GPU_VASPACE: UVM takes over its page tables
 *   4. managed memory written on the CPU, UVM_MIGRATE to the GPU (UVM's copy engines
 *      move it into video memory, GPU page tables map it), read back on the CPU (a CPU
 *      fault: UVM copies it back), UVM_MIGRATE to the GPU and explicitly back to the CPU
 *   5. unregister and free everything, twice (2 rounds: GPU release and re-retain)
 *
 * GPU faults themselves need a GPU running code: that is user/cuda/cudatest.cu.
 * Every line also goes to /dev/kmsg, so it lands in the USB log on bare metal.
 *
 *   uvmgpu [N]   use /dev/nvidiaN (default 0)
 * Exit 0 = all good; "uvmgpu: ok" last. */
#include "sys.h"

#if __has_include("uvm_linux_ioctl.h") && __has_include("nv-ioctl.h")
#include "uvm_linux_ioctl.h"
#include "nv-ioctl.h"
#include "nv_escape.h"
#include "nvos.h"
#include "nvstatus.h"
#include "class/cl0000.h"
#include "class/cl0080.h"
#include "class/cl2080.h"
#include "class/cl90f1.h"
#include "ctrl/ctrl0000/ctrl0000gpu.h"
#include "ctrl/ctrl2080/ctrl2080gpu.h"

#define NV_IOCTL(nr, T) _IOWR_NV(NV_IOCTL_MAGIC, nr, sizeof(T))
#define _IOWR_NV(type, nr, size) ((3UL << 30) | ((unsigned long)(size) << 16) | ((unsigned long)(type) << 8) | (nr))
#define MAP_SHARED 1
#define MAP_FIXED 0x10
#define PROT_NONE 0
#define CLOCK_MONOTONIC 1

static long ioctl(int fd, unsigned long req, void *arg) { return syscall3(SYS_ioctl, fd, req, arg); }

/* ---------------- output: stdout + /dev/kmsg ---------------- */

static int kmsg = -1;
static char line_buf[256];
static size_t line_len;

static void out(const char *s) {
    write(1, s, strlen(s));
    for (; *s; s++) {
        if (*s == '\n') {
            if (kmsg >= 0 && line_len) write(kmsg, line_buf, line_len);
            line_len = 0;
        } else if (line_len < sizeof line_buf) {
            line_buf[line_len++] = *s;
        }
    }
}

static void out_num(long v) {
    char buf[24];
    int i = 23;
    buf[i] = 0;
    unsigned long u = v < 0 ? -(unsigned long)v : (unsigned long)v;
    do { buf[--i] = '0' + u % 10; u /= 10; } while (u);
    if (v < 0) buf[--i] = '-';
    out(buf + i);
}

static void out_hex(unsigned long v) {
    char buf[17];
    int i = 16;
    buf[i] = 0;
    do { buf[--i] = "0123456789abcdef"[v & 15]; v >>= 4; } while (v);
    out("0x");
    out(buf + i);
}

static void out_uuid(const NvU8 *u) {
    char b[48];
    int o = 0;
    for (int i = 0; i < 16; i++) {
        if (i == 4 || i == 6 || i == 8 || i == 10) b[o++] = '-';
        b[o++] = "0123456789abcdef"[u[i] >> 4];
        b[o++] = "0123456789abcdef"[u[i] & 15];
    }
    b[o] = 0;
    out("GPU-");
    out(b);
}

static int failures;

static void fail(const char *what, long v) {
    out("uvmgpu: FAIL ");
    out(what);
    out(" (");
    out_hex((unsigned long)v);
    out(")\n");
    failures++;
}

static void step(const char *s) {
    out("uvmgpu: ");
    out(s);
    out("\n");
}

static long now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000000 + ts.tv_nsec / 1000;
}

/* ---------------- RM (/dev/nvidiactl) ---------------- */

static int ctl = -1;
static NvHandle client;
static const NvHandle hDevice = 0xcaf00001, hSubdevice = 0xcaf00002, hVaSpace = 0xcaf00003;

static NvU32 rm_control(NvHandle object, NvU32 cmd, void *params, NvU32 size) {
    NVOS54_PARAMETERS p = { .hClient = client, .hObject = object, .cmd = cmd,
                            .params = (NvP64)(unsigned long)params, .paramsSize = size };
    long r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_CONTROL, NVOS54_PARAMETERS), &p);
    return r ? NV_ERR_GENERIC : p.status;
}

static NvU32 rm_alloc(NvHandle parent, NvHandle handle, NvU32 cls, void *params) {
    NVOS21_PARAMETERS a = { .hRoot = client, .hObjectParent = parent, .hObjectNew = handle, .hClass = cls,
                            .pAllocParms = (NvP64)(unsigned long)params };
    long r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_ALLOC, NVOS21_PARAMETERS), &a);
    return r ? NV_ERR_GENERIC : a.status;
}

static NvU32 rm_free(NvHandle parent, NvHandle handle) {
    NVOS00_PARAMETERS f = { .hRoot = client, .hObjectParent = parent, .hObjectOld = handle };
    long r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_FREE, NVOS00_PARAMETERS), &f);
    return r ? NV_ERR_GENERIC : f.status;
}

/* Client, device, subdevice and the GPU's UUID. Returns 0 on success. */
static int rm_open(NvU8 uuid[16]) {
    ctl = open("/dev/nvidiactl", O_RDWR, 0);
    if (ctl < 0) { fail("open /dev/nvidiactl", ctl); return -1; }
    NVOS21_PARAMETERS a = { .hClass = NV01_ROOT_CLIENT };
    if (ioctl(ctl, NV_IOCTL(NV_ESC_RM_ALLOC, NVOS21_PARAMETERS), &a) != 0 || a.status != NV_OK) {
        fail("alloc client", a.status);
        return -1;
    }
    client = a.hObjectNew;

    static NV0000_CTRL_GPU_GET_ATTACHED_IDS_PARAMS ids;
    NvU32 st = rm_control(client, NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS, &ids, sizeof ids);
    if (st != NV_OK || ids.gpuIds[0] == NV0000_CTRL_GPU_INVALID_ID) { fail("GPU_GET_ATTACHED_IDS (no GPU attached?)", st); return -1; }
    NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS info = { .gpuId = ids.gpuIds[0] };
    st = rm_control(client, NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &info, sizeof info);
    if (st != NV_OK) { fail("GPU_GET_ID_INFO_V2", st); return -1; }

    NV0080_ALLOC_PARAMETERS dev = { .deviceId = info.deviceInstance };
    st = rm_alloc(client, hDevice, NV01_DEVICE_0, &dev);
    if (st != NV_OK) { fail("alloc NV01_DEVICE_0", st); return -1; }
    NV2080_ALLOC_PARAMETERS sub = { .subDeviceId = 0 };
    st = rm_alloc(hDevice, hSubdevice, NV20_SUBDEVICE_0, &sub);
    if (st != NV_OK) { fail("alloc NV20_SUBDEVICE_0", st); return -1; }

    static NV2080_CTRL_GPU_GET_GID_INFO_PARAMS gid;
    gid.index = 0;
    gid.flags = NV2080_GPU_CMD_GPU_GET_GID_FLAGS_FORMAT_BINARY | NV2080_GPU_CMD_GPU_GET_GID_FLAGS_TYPE_SHA1;
    st = rm_control(hSubdevice, NV2080_CTRL_CMD_GPU_GET_GID_INFO, &gid, sizeof gid);
    if (st != NV_OK || gid.length != 16) { fail("GPU_GET_GID_INFO", st ? st : gid.length); return -1; }
    for (int i = 0; i < 16; i++) uuid[i] = gid.data[i];
    return 0;
}

/* ---------------- UVM ---------------- */

#define PAGE 4096UL
#define BIG (2UL << 20)
#define LEN (2 * BIG) /* two UVM blocks */

static int uvm = -1;

static NvU32 uvm_ioctl(unsigned long req, void *p, NV_STATUS *st) {
    long r = ioctl(uvm, req, p);
    if (r != 0) return (NvU32)r;
    return *st;
}

static unsigned long reserve(void) {
    unsigned long r = (unsigned long)mmap(0, LEN + BIG, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (r > -4096UL) return 0;
    return (r + BIG - 1) & ~(BIG - 1);
}

static NvU32 migrate(unsigned long a, unsigned long len, const NvU8 *dest) {
    UVM_MIGRATE_PARAMS m = { .base = a, .length = len, .cpuNumaNode = -1 };
    for (int i = 0; i < 16; i++) m.destinationUuid.uuid[i] = dest[i];
    return uvm_ioctl(UVM_MIGRATE, &m, &m.rmStatus);
}

static const NvU8 cpu_uuid[16] = { /* NV_PROCESSOR_UUID_CPU_DEFAULT */
    0xa6, 0x5e, 0x0f, 0x4e, 0xd7, 0xd4, 0x7b, 0xa2, 0x50, 0x47, 0x41, 0x2c, 0x14, 0x2a, 0x77, 0x73 };

static unsigned long pattern(unsigned long i, int round) { return 0x5eed000000000000UL ^ (i * 0x9e3779b97f4a7c15UL) ^ (unsigned long)round; }

/* One managed-memory round trip through video memory. */
static void managed(const NvU8 *gpu, int round) {
    unsigned long a = reserve();
    if (!a) { fail("reserve", 0); return; }
    long r = (long)mmap((void *)a, LEN, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, uvm, (long)a);
    if (r != (long)a) { fail("managed mmap", r); return; }
    volatile unsigned long *p = (volatile unsigned long *)a;
    unsigned long words = LEN / 8, bad = 0;

    for (unsigned long i = 0; i < words; i++) p[i] = pattern(i, round);

    long t = now_us();
    NvU32 st = migrate(a, LEN, gpu);
    if (st != NV_OK) { fail("UVM_MIGRATE to the GPU", st); goto out; }
    out("uvmgpu: migrated ");
    out_num(LEN >> 10);
    out(" KiB to video memory in ");
    out_num(now_us() - t);
    out(" us\n");

    /* CPU reads fault and bring it back a page (or block) at a time. */
    t = now_us();
    for (unsigned long i = 0; i < words; i++) if (p[i] != pattern(i, round)) bad++;
    if (bad) { fail("data after the CPU faulted it back (words wrong)", bad); goto out; }
    out("uvmgpu: CPU faulted it back intact in ");
    out_num(now_us() - t);
    out(" us\n");

    /* Change it, to the GPU again, then an explicit migrate back. */
    for (unsigned long i = 0; i < words; i += 512) p[i] = ~pattern(i, round);
    st = migrate(a, LEN, gpu);
    if (st != NV_OK) { fail("UVM_MIGRATE to the GPU (2nd)", st); goto out; }
    st = migrate(a, LEN, cpu_uuid);
    if (st != NV_OK) { fail("UVM_MIGRATE to the CPU", st); goto out; }
    for (unsigned long i = 0; i < words; i++)
        if (p[i] != (i % 512 ? pattern(i, round) : ~pattern(i, round))) bad++;
    if (bad) { fail("data after UVM_MIGRATE back (words wrong)", bad); goto out; }
    step("migrated to the GPU and back by UVM_MIGRATE intact");
out:
    munmap((void *)a, LEN);
}

static void round_trip(const NvU8 *gpu, int round) {
    out("uvmgpu: --- round ");
    out_num(round);
    out(" ---\n");
    uvm = open("/dev/nvidia-uvm", O_RDWR, 0);
    if (uvm < 0) { fail("open /dev/nvidia-uvm", uvm); return; }
    UVM_INITIALIZE_PARAMS ip = { .flags = 0 };
    NvU32 st = uvm_ioctl(UVM_INITIALIZE, &ip, &ip.rmStatus);
    if (st != NV_OK) { fail("UVM_INITIALIZE", st); goto out; }

    step("UVM_REGISTER_GPU...");
    long t = now_us();
    UVM_REGISTER_GPU_PARAMS rg = { .rmCtrlFd = -1 };
    for (int i = 0; i < 16; i++) rg.gpu_uuid.uuid[i] = gpu[i];
    st = uvm_ioctl(UVM_REGISTER_GPU, &rg, &rg.rmStatus);
    if (st != NV_OK) { fail("UVM_REGISTER_GPU (see the kernel log: nvidia-uvm)", st); goto out; }
    out("uvmgpu: GPU registered with UVM in ");
    out_num((now_us() - t) / 1000);
    out(" ms (numa ");
    out(rg.numaEnabled ? "on" : "off");
    out(")\n");

    step("FERMI_VASPACE_A + UVM_REGISTER_GPU_VASPACE...");
    NV_VASPACE_ALLOCATION_PARAMETERS vp = {
        .index = NV_VASPACE_ALLOCATION_INDEX_GPU_NEW,
        .flags = NV_VASPACE_ALLOCATION_FLAGS_IS_EXTERNALLY_OWNED | NV_VASPACE_ALLOCATION_FLAGS_ENABLE_PAGE_FAULTING,
        .bigPageSize = 64 << 10,
    };
    st = rm_alloc(hDevice, hVaSpace, FERMI_VASPACE_A, &vp);
    if (st != NV_OK) { fail("alloc FERMI_VASPACE_A", st); goto unreg; }
    UVM_REGISTER_GPU_VASPACE_PARAMS rv = { .rmCtrlFd = ctl, .hClient = client, .hVaSpace = hVaSpace };
    for (int i = 0; i < 16; i++) rv.gpuUuid.uuid[i] = gpu[i];
    st = uvm_ioctl(UVM_REGISTER_GPU_VASPACE, &rv, &rv.rmStatus);
    if (st != NV_OK) { fail("UVM_REGISTER_GPU_VASPACE", st); goto vas; }
    step("GPU VA space registered");

    managed(gpu, round);

    UVM_UNREGISTER_GPU_VASPACE_PARAMS uv = { 0 };
    for (int i = 0; i < 16; i++) uv.gpuUuid.uuid[i] = gpu[i];
    st = uvm_ioctl(UVM_UNREGISTER_GPU_VASPACE, &uv, &uv.rmStatus);
    if (st != NV_OK) fail("UVM_UNREGISTER_GPU_VASPACE", st);
vas:
    st = rm_free(hDevice, hVaSpace);
    if (st != NV_OK) fail("free the VA space", st);
unreg:;
    UVM_UNREGISTER_GPU_PARAMS ug = { 0 };
    for (int i = 0; i < 16; i++) ug.gpu_uuid.uuid[i] = gpu[i];
    st = uvm_ioctl(UVM_UNREGISTER_GPU, &ug, &ug.rmStatus);
    if (st != NV_OK) fail("UVM_UNREGISTER_GPU", st);
out:
    close(uvm); /* the last reference: UVM releases the GPU */
    uvm = -1;
}

int main(int argc, char **argv) {
    kmsg = open("/dev/kmsg", O_WRONLY, 0);
    unsigned minor = argc > 1 ? (unsigned)(argv[1][0] - '0') : 0;
    char path[] = "/dev/nvidia0";
    path[11] = '0' + minor;

    out("uvmgpu: opening ");
    out(path);
    out(" (GPU bring-up)...\n");
    int gfd = open(path, O_RDWR, 0);
    if (gfd < 0) { fail("open the GPU", gfd); return 1; }

    NvU8 uuid[16];
    if (rm_open(uuid) == 0) {
        out("uvmgpu: GPU 0 is ");
        out_uuid(uuid);
        out("\n");
        round_trip(uuid, 1);
        if (!failures) round_trip(uuid, 2);
    }
    if (client) {
        rm_free(hDevice, hSubdevice);
        rm_free(client, hDevice);
        rm_free(client, client);
    }
    close(ctl);
    close(gfd);
    if (failures) {
        out("uvmgpu: ");
        out_num(failures);
        out(" failure(s)\n");
        return 1;
    }
    out("uvmgpu: ok\n");
    return 0;
}

#else
int main(void) {
    print("uvmgpu: built without NVIDIA's headers (run tools/build-nvidia.sh)\n");
    return 1;
}
#endif
