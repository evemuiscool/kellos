/* Puts our own pixels on the monitor through NVKMS (/dev/nvidia-modeset), the way a
 * display server does it:
 *
 *   1. bring the GPU up (hold /dev/nvidia0 open) and allocate an NVKMS device;
 *   2. pick a connected display and a mode NVKMS validates for it (the monitor's
 *      preferred mode, or the WxH asked for, falling back to 1920x1080 and 1280x720);
 *   3. allocate two scanout surfaces in video memory through RM (/dev/nvidiactl),
 *      map them through BAR1 and draw a test pattern into each;
 *   4. export each surface to an fd (OS_UNIX_EXPORT_OBJECT_TO_FD) and register it
 *      with NVKMS (REGISTER_SURFACE; user space must name memory by fd);
 *   5. GRAB_OWNERSHIP, SET_MODE (commit) showing surface A, then FLIP between A and B
 *      once a second, drawing a moving marker into the hidden one before each flip;
 *   6. RELEASE_OWNERSHIP (NVKMS restores the console: our GOP framebuffer), free all.
 *
 *   nvscan VERSION [WxH|-] [SECONDS]   VERSION is the driver version NVKMS must match
 *
 * Every step is logged to stdout and the kernel log (/dev/kmsg): while NVKMS owns the
 * screen the console is invisible, and on bare metal the log reaches the USB stick.
 * Exits 0 when every step worked, also when there is no GPU ("nvscan: no GPU"). */
#include "sys.h"

void *memset(void *d, int c, size_t n); /* crt.c */

#if __has_include("nvkms-api.h") && __has_include("nv-ioctl.h")
#include "nv-ioctl.h"
#include "nv_escape.h"
#include "nvos.h"
#include "nvstatus.h"
#include "class/cl0000.h"
#include "class/cl0080.h"
#include "class/cl003e.h"
#include "class/cl0040.h"
#include "ctrl/ctrl0000/ctrl0000gpu.h"
#include "ctrl/ctrl0000/ctrl0000unix.h"
#include "nv-unix-nvos-params-wrappers.h"
#include "nvkms-api.h"
#include "nvkms-ioctl.h"

#define NV_IOCTL(nr, T) ((3UL << 30) | ((unsigned long)sizeof(T) << 16) | ((unsigned long)NV_IOCTL_MAGIC << 8) | (nr))
#define NVKMS_IOCTL ((3UL << 30) | ((unsigned long)sizeof(struct NvKmsIoctlParams) << 16) | \
                     ((unsigned long)NVKMS_IOCTL_MAGIC << 8) | NVKMS_IOCTL_CMD)
#define MAP_SHARED 1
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

static int failures;

static void fail(const char *what, long v) {
    out("nvscan: FAIL ");
    out(what);
    out(" (");
    out_num(v);
    out(")\n");
    failures++;
}

static void copy(char *d, const char *s, size_t n) {
    size_t i = 0;
    for (; i + 1 < n && s[i]; i++) d[i] = s[i];
    d[i] = 0;
}

static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void sleep_ms(long ms) {
    struct timespec ts = { .tv_sec = ms / 1000, .tv_nsec = (ms % 1000) * 1000000 };
    nanosleep(&ts);
}

/* ---------------- RM (/dev/nvidiactl) ---------------- */

static int ctl = -1;
static NvHandle client;
static const NvHandle hDevice = 0xcaf00001;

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

static void rm_free(NvHandle parent, NvHandle handle) {
    NVOS00_PARAMETERS f = { .hRoot = client, .hObjectParent = parent, .hObjectOld = handle };
    long r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_FREE, NVOS00_PARAMETERS), &f);
    if (r != 0 || f.status != NV_OK) fail("RM_FREE", f.status);
}

/* A scanout surface: video memory (contiguous, ISO, pitch-linear, as nvidia-drm
 * allocates scanout buffers), its CPU mapping through BAR1, and its NVKMS handle. */
struct surface {
    NvHandle hMem;
    NvU64 size;
    volatile NvU64 *map;
    int mapfd;
    NvP64 cookie;
    NvKmsSurfaceHandle kms;
};

static const char *gpu_dev = "/dev/nvidia0";

static int surface_alloc(struct surface *s, NvHandle hMem, NvU32 pitch, NvU32 height) {
    s->hMem = hMem;
    NV_MEMORY_ALLOCATION_PARAMS ap = {
        .owner = client,
        .type = NVOS32_TYPE_PRIMARY,
        .flags = NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE | NVOS32_ALLOC_FLAGS_FORCE_MEM_GROWS_UP,
        .alignment = 0x1000,
        .attr = DRF_DEF(OS32, _ATTR, _LOCATION, _VIDMEM) | DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS) |
                DRF_DEF(OS32, _ATTR, _FORMAT, _PITCH),
        .attr2 = DRF_DEF(OS32, _ATTR2, _GPU_CACHEABLE, _NO) | DRF_DEF(OS32, _ATTR2, _ISO, _YES),
        .size = (NvU64)pitch * height,
    };
    NvU32 st = rm_alloc(hDevice, hMem, NV01_MEMORY_LOCAL_USER, &ap);
    if (st != NV_OK) { fail("alloc video memory for a surface", st); return -1; }
    s->size = ap.size;

    /* As nvctl: RM records the mapping on a fresh fd of the GPU, which is mmap()ed. */
    s->mapfd = open(gpu_dev, O_RDWR, 0);
    if (s->mapfd < 0) { fail("open the mapping fd", s->mapfd); return -1; }
    nv_ioctl_nvos33_parameters_with_fd m = { .params = { .hClient = client, .hDevice = hDevice, .hMemory = hMem,
                                                         .offset = 0, .length = s->size }, .fd = s->mapfd };
    long r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_MAP_MEMORY, nv_ioctl_nvos33_parameters_with_fd), &m);
    if (r != 0 || m.params.status != NV_OK) { fail("RM_MAP_MEMORY", m.params.status); return -1; }
    s->cookie = m.params.pLinearAddress;
    void *p = mmap(0, s->size, PROT_READ | PROT_WRITE, MAP_SHARED, s->mapfd, 0);
    if ((long)p < 0 && (long)p > -4096) { fail("mmap a surface", (long)p); return -1; }
    s->map = p;
    return 0;
}

static void surface_free(struct surface *s) {
    if (s->map) {
        munmap((void *)s->map, s->size);
        NVOS34_PARAMETERS u = { .hClient = client, .hDevice = hDevice, .hMemory = s->hMem, .pLinearAddress = s->cookie };
        long r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_UNMAP_MEMORY, NVOS34_PARAMETERS), &u);
        if (r != 0 || u.status != NV_OK) fail("RM_UNMAP_MEMORY", u.status);
    }
    if (s->mapfd > 0) close(s->mapfd);
    if (s->size) rm_free(hDevice, s->hMem);
}

/* ---------------- drawing (X8R8G8B8: 0x00RRGGBB) ---------------- */

static NvU32 row[8192];

/* Copy one row into the surface: 64-bit stores, BAR1 is slow to reach. */
static void put_row(struct surface *s, NvU32 pitch, NvU32 y, NvU32 x0, NvU32 n) {
    volatile NvU64 *d = (volatile NvU64 *)((volatile char *)s->map + (NvU64)y * pitch + x0 * 4);
    const NvU64 *src = (const NvU64 *)(row + x0);
    for (NvU32 i = 0; i < n / 2; i++) d[i] = src[i];
}

static const NvU32 bars[8] = { 0xffffff, 0xffff00, 0x00ffff, 0x00ff00, 0xff00ff, 0xff0000, 0x0000ff, 0x000000 };

/* Pattern A: eight colour bars over a grey ramp. Pattern B: a blue/orange
 * checkerboard. Both with a 16-pixel white border, so a wrong pitch, offset or
 * overscan shows at once. */
static void draw(struct surface *s, int pattern, NvU32 w, NvU32 h, NvU32 pitch) {
    for (NvU32 y = 0; y < h; y++) {
        int border_row = y < 16 || y >= h - 16;
        for (NvU32 x = 0; x < w; x++) {
            NvU32 c;
            if (border_row || x < 16 || x >= w - 16) c = 0xffffff;
            else if (pattern == 0) {
                if (y < h * 7 / 10) c = bars[x * 8 / w];
                else { NvU32 g = x * 255 / (w - 1); c = g << 16 | g << 8 | g; }
            } else {
                c = ((x / 120) ^ (y / 120)) & 1 ? 0xff8000 : 0x0040c0;
            }
            row[x] = c;
        }
        put_row(s, pitch, y, 0, w);
    }
}

/* A marker square that moves along the bottom with each flip. */
static void draw_marker(struct surface *s, NvU32 w, NvU32 h, NvU32 pitch, int step, NvU32 colour) {
    NvU32 size = h / 10, x0 = 32 + (NvU32)step * (size + size / 4);
    if (x0 + size > w - 32) return;
    for (NvU32 x = 0; x < size; x++) row[x0 + x] = colour;
    for (NvU32 y = h - 32 - size; y < h - 32; y++) put_row(s, pitch, y, x0 & ~1u, size);
}

/* Read a surface back: the CPU really reaches it. */
static int check(struct surface *s, NvU32 pitch, NvU32 y, NvU32 x, NvU32 want) {
    volatile NvU32 *p = (volatile NvU32 *)((volatile char *)s->map + (NvU64)y * pitch + x * 4);
    return *p == want;
}

/* ---------------- NVKMS ---------------- */

static int kfd = -1;

/* One NVKMS command (request in, reply out). Fails with -EPERM, reply filled in. */
static long nvkms(NvU32 cmd, void *params, NvU32 size) {
    struct NvKmsIoctlParams p = { .cmd = cmd, .size = size, .address = (NvU64)(unsigned long)params };
    return ioctl(kfd, NVKMS_IOCTL, &p);
}

static struct NvKmsAllocDeviceParams alloc;
static struct NvKmsQueryDispParams disp;
static struct NvKmsQueryDpyDynamicDataParams dpyd;
static struct NvKmsValidateModeIndexParams vmode;
static struct NvKmsSetModeParams sm;
static struct NvKmsFlipParams fp;
static struct NvKmsFlipRequestOneHead fh;

static NvKmsDeviceHandle dev;
static NvKmsDispHandle dh;
static NvU32 num_heads;

static void print_mode(const struct NvKmsMode *m) {
    out_num(m->timings.hVisible);
    out("x");
    out_num(m->timings.vVisible);
    out(" @ ");
    out_num(m->timings.RRx1k / 1000);
    out(".");
    NvU32 frac = m->timings.RRx1k % 1000;
    if (frac < 100) out("0");
    if (frac < 10) out("0");
    out_num(frac);
    out(" Hz, ");
    out_num((long)(m->timings.pixelClockHz / 1000));
    out(" kHz");
}

/* The SET_MODE request for head 0 driving `dpy` with `m`; the other heads off. With
 * `surf` 0 the main layer shows nothing (validating the mode alone). */
static void build_set_mode(NVDpyId dpy, const struct NvKmsMode *m, NvKmsSurfaceHandle surf, NvBool commit) {
    memset(&sm, 0, sizeof sm);
    sm.request.deviceHandle = dev;
    sm.request.commit = commit;
    sm.request.requestedDispsBitMask = 1;
    struct NvKmsSetModeOneDispRequest *d = &sm.request.disp[0];
    d->requestedHeadsBitMask = (1u << num_heads) - 1;
    struct NvKmsSetModeOneHeadRequest *h = &d->head[0];
    h->dpyIdList = nvAddDpyIdToEmptyDpyIdList(dpy);
    h->mode = *m;
    h->modeValidationParams.overrides = NVKMS_MODE_VALIDATION_NO_RRX1K_CHECK;
    h->viewPortSizeIn.width = m->timings.hVisible;
    h->viewPortSizeIn.height = m->timings.vVisible;
    struct NvKmsFlipCommonParams *f = &h->flip;
    f->layer[NVKMS_MAIN_LAYER].surface.specified = NV_TRUE;
    f->layer[NVKMS_MAIN_LAYER].surface.handle[NVKMS_LEFT] = surf;
    f->layer[NVKMS_MAIN_LAYER].syncObjects.specified = NV_TRUE;       /* none */
    f->layer[NVKMS_MAIN_LAYER].completionNotifier.specified = NV_TRUE; /* none */
    f->layer[NVKMS_MAIN_LAYER].sizeIn.specified = NV_TRUE;
    f->layer[NVKMS_MAIN_LAYER].sizeIn.val.width = m->timings.hVisible;
    f->layer[NVKMS_MAIN_LAYER].sizeIn.val.height = m->timings.vVisible;
    f->layer[NVKMS_MAIN_LAYER].sizeOut.specified = NV_TRUE;
    f->layer[NVKMS_MAIN_LAYER].sizeOut.val.width = m->timings.hVisible;
    f->layer[NVKMS_MAIN_LAYER].sizeOut.val.height = m->timings.vVisible;
}

static void print_set_mode_status(void) {
    out("nvscan:   status ");
    out_num(sm.reply.status);
    out(", disp 0 status ");
    out_num(sm.reply.disp[0].status);
    out(", heads");
    for (NvU32 i = 0; i < num_heads; i++) {
        out(" ");
        out_num(sm.reply.disp[0].head[i].status);
    }
    out("\n");
}

static int set_mode(NVDpyId dpy, const struct NvKmsMode *m, NvKmsSurfaceHandle surf, NvBool commit) {
    build_set_mode(dpy, m, surf, commit);
    long r = nvkms(NVKMS_IOCTL_SET_MODE, &sm, sizeof sm);
    return r == 0 && sm.reply.status == NVKMS_SET_MODE_STATUS_SUCCESS ? 0 : -1;
}

static int flip_to(NvKmsSurfaceHandle surf) {
    memset(&fh, 0, sizeof fh);
    fh.sd = 0;
    fh.head = 0;
    fh.flip.layer[NVKMS_MAIN_LAYER].surface.specified = NV_TRUE;
    fh.flip.layer[NVKMS_MAIN_LAYER].surface.handle[NVKMS_LEFT] = surf;
    memset(&fp, 0, sizeof fp);
    fp.request.deviceHandle = dev;
    fp.request.pFlipHead = (NvU64)(unsigned long)&fh;
    fp.request.numFlipHeads = 1;
    fp.request.commit = NV_TRUE;
    long r = nvkms(NVKMS_IOCTL_FLIP, &fp, sizeof fp);
    if (r != 0 || fp.reply.flipResult != NV_KMS_FLIP_RESULT_SUCCESS) {
        fail("FLIP (flipResult)", fp.reply.flipResult);
        return -1;
    }
    return 0;
}

/* Export RM memory `hMem` to a new /dev/nvidiactl fd and register that with NVKMS. */
static int surface_register(struct surface *s, NvU32 w, NvU32 h, NvU32 pitch) {
    int efd = open("/dev/nvidiactl", O_RDWR, 0);
    if (efd < 0) { fail("open the export fd", efd); return -1; }
    NV0000_CTRL_OS_UNIX_EXPORT_OBJECT_TO_FD_PARAMS e = {
        .object = { .type = NV0000_CTRL_OS_UNIX_EXPORT_OBJECT_TYPE_RM,
                    .data.rmObject = { .hDevice = hDevice, .hParent = hDevice, .hObject = s->hMem } },
        .fd = efd,
    };
    NvU32 st = rm_control(client, NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD, &e, sizeof e);
    if (st != NV_OK) { fail("OS_UNIX_EXPORT_OBJECT_TO_FD", st); close(efd); return -1; }

    static struct NvKmsRegisterSurfaceParams rs;
    memset(&rs, 0, sizeof rs);
    rs.request.deviceHandle = dev;
    rs.request.useFd = NV_TRUE;
    rs.request.planes[0].u.fd = efd;
    rs.request.planes[0].offset = 0;
    rs.request.planes[0].pitch = pitch;
    rs.request.planes[0].rmObjectSizeInBytes = s->size;
    rs.request.widthInPixels = w;
    rs.request.heightInPixels = h;
    rs.request.layout = NvKmsSurfaceMemoryLayoutPitch;
    rs.request.format = NvKmsSurfaceMemoryFormatX8R8G8B8;
    rs.request.noDisplayCaching = NV_TRUE; /* the CPU writes it while it's on screen */
    rs.request.isoType = NVKMS_MEMORY_ISO;
    long r = nvkms(NVKMS_IOCTL_REGISTER_SURFACE, &rs, sizeof rs);
    close(efd); /* NVKMS holds its own duplicate of the memory now */
    if (r != 0) { fail("REGISTER_SURFACE", r); return -1; }
    s->kms = rs.reply.surfaceHandle;
    return 0;
}

static void surface_unregister(struct surface *s) {
    if (!s->kms) return;
    struct NvKmsUnregisterSurfaceParams u = { .request = { .deviceHandle = dev, .surfaceHandle = s->kms } };
    long r = nvkms(NVKMS_IOCTL_UNREGISTER_SURFACE, &u, sizeof u);
    if (r != 0) fail("UNREGISTER_SURFACE", r);
    s->kms = 0;
}

/* ---------------- choosing a display and a mode ---------------- */

static NVDpyId dpy;
static struct NvKmsMode mode;

static int parse_size(const char *s, NvU32 *w, NvU32 *h) {
    long a = 0, b = 0;
    if (!(*s >= '0' && *s <= '9')) return 0;
    while (*s >= '0' && *s <= '9') a = a * 10 + (*s++ - '0');
    if (*s++ != 'x') return 0;
    while (*s >= '0' && *s <= '9') b = b * 10 + (*s++ - '0');
    if (*s || !a || !b) return 0;
    *w = a;
    *h = b;
    return 1;
}

/* The valid mode of `dpy` that is `w`x`h` with the highest refresh up to 60.5 Hz (any
 * refresh if none is that low); `w` 0 = the preferred mode. */
static int find_mode(NvU32 w, NvU32 h, struct NvKmsMode *m) {
    int found = 0;
    for (NvU32 i = 0; i < 1024; i++) {
        memset(&vmode, 0, sizeof vmode);
        vmode.request.deviceHandle = dev;
        vmode.request.dispHandle = dh;
        vmode.request.dpyId = dpy;
        vmode.request.modeIndex = i;
        if (nvkms(NVKMS_IOCTL_VALIDATE_MODE_INDEX, &vmode, sizeof vmode) != 0) {
            fail("VALIDATE_MODE_INDEX", i);
            return 0;
        }
        if (vmode.reply.end) break;
        if (!vmode.reply.valid) continue;
        const struct NvKmsMode *c = &vmode.reply.mode;
        if (w == 0) {
            if (vmode.reply.preferredMode) { *m = *c; return 1; }
            continue;
        }
        if (c->timings.hVisible != w || c->timings.vVisible != h) continue;
        NvU32 rr = c->timings.RRx1k, best = found ? m->timings.RRx1k : 0;
        int better = !found || (rr <= 60500 && (best > 60500 || rr > best)) || (best > 60500 && rr < best);
        if (better) { *m = *c; found = 1; }
    }
    return found;
}

/* Find a connected dpy on disp 0 (the first one). */
static int find_dpy(void) {
    memset(&disp, 0, sizeof disp);
    disp.request.deviceHandle = dev;
    disp.request.dispHandle = dh;
    long r = nvkms(NVKMS_IOCTL_QUERY_DISP, &disp, sizeof disp);
    if (r != 0) { fail("QUERY_DISP", r); return 0; }
    NVDpyId d;
    FOR_ALL_DPY_IDS(d, disp.reply.validDpys) {
        memset(&dpyd, 0, sizeof dpyd);
        dpyd.request.deviceHandle = dev;
        dpyd.request.dispHandle = dh;
        dpyd.request.dpyId = d;
        r = nvkms(NVKMS_IOCTL_QUERY_DPY_DYNAMIC_DATA, &dpyd, sizeof dpyd);
        if (r != 0) { fail("QUERY_DPY_DYNAMIC_DATA", r); continue; }
        if (dpyd.reply.connected) {
            dpy = d;
            out("nvscan: display ");
            out(dpyd.reply.name);
            out(" (dpy ");
            out_hex(nvDpyIdToNvU32(d));
            out(")\n");
            return 1;
        }
    }
    return 0;
}

/* Try the requested size, then the fallbacks, validating each (commit = FALSE). */
static int choose_mode(NvU32 want_w, NvU32 want_h) {
    static const NvU32 sizes[][2] = { { 0, 0 }, { 0, 0 }, { 1920, 1080 }, { 1280, 720 } };
    NvU32 tries[4][2];
    int n = 0;
    if (want_w) { tries[n][0] = want_w; tries[n][1] = want_h; n++; }
    for (int i = 1; i < 4; i++) { tries[n][0] = sizes[i][0]; tries[n][1] = sizes[i][1]; n++; }
    for (int i = 0; i < n; i++) {
        struct NvKmsMode m;
        if (!find_mode(tries[i][0], tries[i][1], &m)) continue;
        out("nvscan: validating ");
        print_mode(&m);
        out("\n");
        if (set_mode(dpy, &m, 0, NV_FALSE) == 0) {
            mode = m;
            return 1;
        }
        out("nvscan:   refused\n");
        print_set_mode_status();
    }
    return 0;
}

/* ---------------- main ---------------- */

int main(int argc, char **argv) {
    if (argc < 2) {
        out("usage: nvscan VERSION [WxH|-] [SECONDS]\n");
        return 2;
    }
    NvU32 want_w = 0, want_h = 0;
    if (argc > 2 && !streq(argv[2], "-") && !parse_size(argv[2], &want_w, &want_h)) {
        out("nvscan: bad size (want e.g. 1920x1080)\n");
        return 2;
    }
    long seconds = argc > 3 ? parse_num(argv[3]) : 10;
    if (seconds < 1) seconds = 1;

    kmsg = open("/dev/kmsg", O_WRONLY, 0);
    struct stat st;
    if (stat(gpu_dev, &st) != 0) {
        out("nvscan: no GPU\n");
        return 0;
    }

    /* 1. GPU up (held for the whole run), RM client + device, NVKMS device. */
    out("nvscan: opening /dev/nvidia0 (GPU bring-up)...\n");
    int gfd = open(gpu_dev, O_RDWR, 0);
    if (gfd < 0) { fail("open /dev/nvidia0 (see the kernel log for rm_init_adapter)", gfd); return 1; }
    ctl = open("/dev/nvidiactl", O_RDWR, 0);
    if (ctl < 0) { fail("open /dev/nvidiactl", ctl); return 1; }
    {
        NVOS21_PARAMETERS a = { .hClass = NV01_ROOT_CLIENT };
        long r = ioctl(ctl, NV_IOCTL(NV_ESC_RM_ALLOC, NVOS21_PARAMETERS), &a);
        if (r != 0 || a.status != NV_OK) { fail("alloc RM client", a.status); return 1; }
        client = a.hObjectNew;
    }
    static NV0000_CTRL_GPU_GET_ATTACHED_IDS_PARAMS ids;
    NvU32 s = rm_control(client, NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS, &ids, sizeof ids);
    if (s != NV_OK || ids.gpuIds[0] == NV0000_CTRL_GPU_INVALID_ID) { fail("GPU_GET_ATTACHED_IDS", s); return 1; }
    NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS info = { .gpuId = ids.gpuIds[0] };
    s = rm_control(client, NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &info, sizeof info);
    if (s != NV_OK) { fail("GPU_GET_ID_INFO_V2", s); return 1; }
    NV0080_ALLOC_PARAMETERS dp = { .deviceId = info.deviceInstance };
    s = rm_alloc(client, hDevice, NV01_DEVICE_0, &dp);
    if (s != NV_OK) { fail("alloc NV01_DEVICE_0", s); return 1; }

    kfd = open("/dev/nvidia-modeset", O_RDWR, 0);
    if (kfd < 0) { fail("open /dev/nvidia-modeset", kfd); return 1; }
    memset(&alloc, 0, sizeof alloc);
    copy(alloc.request.versionString, argv[1], sizeof alloc.request.versionString);
    alloc.request.deviceId.rmDeviceId = info.deviceInstance;
    alloc.request.no3d = NV_TRUE;
    long r = nvkms(NVKMS_IOCTL_ALLOC_DEVICE, &alloc, sizeof alloc);
    if (r != 0 || alloc.reply.status != NVKMS_ALLOC_DEVICE_STATUS_SUCCESS) {
        fail("ALLOC_DEVICE status", alloc.reply.status);
        return 1;
    }
    dev = alloc.reply.deviceHandle;
    dh = alloc.reply.dispHandles[0];
    num_heads = alloc.reply.numHeads;
    out("nvscan: NVKMS device: ");
    out_num(num_heads);
    out(" heads\n");

    /* 2. Display and mode. */
    struct surface sa = { 0 }, sb = { 0 };
    int owner = 0;
    if (!find_dpy()) { fail("no connected display", 0); goto out; }
    if (!choose_mode(want_w, want_h)) { fail("no mode NVKMS accepts", 0); goto out; }
    NvU32 w = mode.timings.hVisible, h = mode.timings.vVisible;
    NvU32 pitch = (w * 4 + 255) & ~255u;
    out("nvscan: mode ");
    print_mode(&mode);
    out(", pitch ");
    out_num(pitch);
    out("\n");
    if (w > 8192) { fail("mode too wide for the row buffer", w); goto out; }

    /* 3. Two surfaces in video memory, drawn through BAR1. */
    long t = now_ms();
    if (surface_alloc(&sa, 0xcaf00100, pitch, h) || surface_alloc(&sb, 0xcaf00101, pitch, h)) goto out;
    draw(&sa, 0, w, h, pitch);
    draw(&sb, 1, w, h, pitch);
    if (!check(&sa, pitch, 0, 0, 0xffffff) || !check(&sa, pitch, h / 2, w * 5 / 16, 0x00ffff) ||
        !check(&sb, pitch, 200, 200, 0x0040c0)) {
        fail("surface read-back", 0);
        goto out;
    }
    out("nvscan: 2 surfaces of ");
    out_num((long)(sa.size >> 10));
    out(" KiB in video memory, drawn in ");
    out_num(now_ms() - t);
    out(" ms\n");

    /* 4. Registered with NVKMS through exported fds. */
    if (surface_register(&sa, w, h, pitch) || surface_register(&sb, w, h, pitch)) goto out;
    out("nvscan: surfaces registered\n");

    /* 5. Ownership, the modeset (surface A), then flips. */
    struct NvKmsGrabOwnershipParams go = { .request = { .deviceHandle = dev } };
    r = nvkms(NVKMS_IOCTL_GRAB_OWNERSHIP, &go, sizeof go);
    if (r != 0) { fail("GRAB_OWNERSHIP", r); goto out; }
    owner = 1;
    out("nvscan: taking the display for ");
    out_num(seconds);
    out(" s\n");
    t = now_ms();
    if (set_mode(dpy, &mode, sa.kms, NV_TRUE) != 0) {
        fail("SET_MODE commit", sm.reply.status);
        print_set_mode_status();
        goto out;
    }
    out("nvscan: SET_MODE ok in ");
    out_num(now_ms() - t);
    out(" ms (hw head ");
    out_num(sm.reply.disp[0].head[0].hwHead);
    out(sm.reply.disp[0].head[0].usingHeadSurface ? ", headSurface" : "");
    out("), showing colour bars\n");

    int flips = 0;
    for (long i = 1; i < seconds; i++) {
        sleep_ms(1000);
        struct surface *next = i & 1 ? &sb : &sa;
        draw_marker(next, w, h, pitch, (int)i, 0xff0000 ^ (NvU32)(i * 0x2468));
        if (flip_to(next->kms) != 0) break;
        flips++;
    }
    sleep_ms(1000);
    out("nvscan: ");
    out_num(flips);
    out(" flips ok\n");

out:
    /* 6. Give the screen back (NVKMS restores the console), free everything. */
    if (owner) {
        struct NvKmsReleaseOwnershipParams ro = { .request = { .deviceHandle = dev } };
        t = now_ms();
        r = nvkms(NVKMS_IOCTL_RELEASE_OWNERSHIP, &ro, sizeof ro);
        if (r != 0) fail("RELEASE_OWNERSHIP", r);
        else {
            out("nvscan: ownership released, console restored in ");
            out_num(now_ms() - t);
            out(" ms\n");
        }
    }
    surface_unregister(&sa);
    surface_unregister(&sb);
    struct NvKmsFreeDeviceParams fr = { .request = { .deviceHandle = dev } };
    r = nvkms(NVKMS_IOCTL_FREE_DEVICE, &fr, sizeof fr);
    if (r != 0) fail("FREE_DEVICE", r);
    close(kfd);
    surface_free(&sa);
    surface_free(&sb);
    close(ctl);  /* frees the RM client */
    close(gfd);  /* last close: the GPU is shut down */
    if (failures) return 1;
    out("nvscan: ok\n");
    return 0;
}

#else
int main(void) {
    print("nvscan: built without NVIDIA's headers (run tools/build-nvidia.sh)\n");
    return 1;
}
#endif
