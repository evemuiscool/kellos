/* Lists displays through NVKMS (/dev/nvidia-modeset), NVIDIA's display driver core,
 * the way a display server starts: allocate an NVKMS device for the first GPU, then
 * query its displays (disps), their connectors, and each display device (dpy) on
 * them: connected or not, the monitor's name from its EDID, and the modes it can run.
 * Nothing is changed on screen. Built against NVIDIA's NVKMS headers
 * (third_party/nvidia-open, from tools/build-nvidia.sh); without them it only says so.
 *
 *   nvkms VERSION   VERSION is the driver version NVKMS must match
 *
 * Exits 0 when every query worked, also when there is no GPU ("nvkms: no GPU"). */
#include "sys.h"

void *memset(void *d, int c, size_t n); /* crt.c */

#if __has_include("nvkms-api.h") && __has_include("nvkms-ioctl.h")
#include "nvkms-api.h"
#include "nvkms-ioctl.h"

#define NVKMS_IOCTL ((3UL << 30) | ((unsigned long)sizeof(struct NvKmsIoctlParams) << 16) | \
                     ((unsigned long)NVKMS_IOCTL_MAGIC << 8) | NVKMS_IOCTL_CMD)
#define MAX_MODES_SHOWN 8

static long ioctl(int fd, unsigned long req, void *arg) { return syscall3(SYS_ioctl, fd, req, arg); }

/* Output goes to stdout and, line by line, to the kernel log (/dev/kmsg): on bare
 * metal NVKMS may take the screen over, and the log reaches the USB stick. */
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
    out(buf + i);
}

static int fd, failures;

static void fail(const char *what, long v) {
    out("nvkms: FAIL ");
    out(what);
    out(" (");
    out_num(v);
    out(")\n");
    failures++;
}

/* One NVKMS command: its parameters are a request (in) followed by a reply (out).
 * A command that fails returns -EPERM; its reply is still filled in (ALLOC_DEVICE
 * says why in reply.status). */
static long nvkms(NvU32 cmd, void *params, NvU32 size) {
    struct NvKmsIoctlParams p = { .cmd = cmd, .size = size, .address = (NvU64)(unsigned long)params };
    return ioctl(fd, NVKMS_IOCTL, &p);
}

static void copy(char *d, const char *s, size_t n) {
    size_t i = 0;
    for (; i + 1 < n && s[i]; i++) d[i] = s[i];
    d[i] = 0;
}

/* "1920x1080 @ 60.000 Hz" */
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

/* The big parameter blocks live here, not on the stack. */
static struct NvKmsAllocDeviceParams alloc;
static struct NvKmsQueryDispParams disp;
static struct NvKmsQueryConnectorStaticDataParams conn;
static struct NvKmsQueryDpyStaticDataParams dpys;
static struct NvKmsQueryDpyDynamicDataParams dpyd;
static struct NvKmsValidateModeIndexParams vmode;

static void list_modes(NvKmsDeviceHandle dev, NvKmsDispHandle dh, NVDpyId dpy) {
    int shown = 0, valid = 0;
    for (NvU32 i = 0; i < 1024; i++) {
        memset(&vmode, 0, sizeof vmode);
        vmode.request.deviceHandle = dev;
        vmode.request.dispHandle = dh;
        vmode.request.dpyId = dpy;
        vmode.request.modeIndex = i;
        long r = nvkms(NVKMS_IOCTL_VALIDATE_MODE_INDEX, &vmode, sizeof vmode);
        if (r != 0) {
            fail("VALIDATE_MODE_INDEX", r);
            return;
        }
        if (vmode.reply.end) break;
        if (!vmode.reply.valid) continue;
        valid++;
        if (shown < MAX_MODES_SHOWN || vmode.reply.preferredMode) {
            out("nvkms:     mode ");
            print_mode(&vmode.reply.mode);
            if (vmode.reply.preferredMode) out(" (preferred)");
            if (vmode.reply.source == NvKmsModeSourceEdid) out(" [EDID]");
            out("\n");
            shown++;
        }
    }
    out("nvkms:     ");
    out_num(valid);
    out(" valid modes\n");
}

static void list_dpy(NvKmsDeviceHandle dev, NvKmsDispHandle dh, NVDpyId dpy) {
    memset(&dpys, 0, sizeof dpys);
    dpys.request.deviceHandle = dev;
    dpys.request.dispHandle = dh;
    dpys.request.dpyId = dpy;
    long r = nvkms(NVKMS_IOCTL_QUERY_DPY_STATIC_DATA, &dpys, sizeof dpys);
    if (r != 0) {
        fail("QUERY_DPY_STATIC_DATA", r);
        return;
    }

    memset(&dpyd, 0, sizeof dpyd);
    dpyd.request.deviceHandle = dev;
    dpyd.request.dispHandle = dh;
    dpyd.request.dpyId = dpy;
    r = nvkms(NVKMS_IOCTL_QUERY_DPY_DYNAMIC_DATA, &dpyd, sizeof dpyd);
    if (r != 0) {
        fail("QUERY_DPY_DYNAMIC_DATA", r);
        return;
    }

    out("nvkms:   dpy 0x");
    out_hex(nvDpyIdToNvU32(dpy));
    out(" ");
    out(dpyd.reply.name);
    out(dpyd.reply.connected ? ": connected" : ": not connected");
    if (dpyd.reply.connected) {
        out(", max ");
        out_num(dpyd.reply.maxWidthInPixels);
        out("x");
        out_num(dpyd.reply.maxHeightInPixels);
        out(", ");
        out_num(dpyd.reply.maxPixelClockKHz);
        out(" kHz pixel clock");
        if (dpyd.reply.physicalDimensions.widthInCM) {
            out(", ");
            out_num(dpyd.reply.physicalDimensions.widthInCM);
            out("x");
            out_num(dpyd.reply.physicalDimensions.heightInCM);
            out(" cm");
        }
    }
    out("\n");
    if (!dpyd.reply.connected) return;

    if (dpyd.reply.edid.valid) {
        /* The EDID summary NVKMS prints for X's log: show its first few lines. */
        char line[128];
        const char *s = dpyd.reply.edid.infoString;
        for (int n = 0; n < 6 && *s; n++) {
            size_t len = 0;
            while (s[len] && s[len] != '\n') len++;
            copy(line, s, len + 1 < sizeof line ? len + 1 : sizeof line);
            out("nvkms:     EDID ");
            out(line);
            out("\n");
            s += len;
            if (*s == '\n') s++;
        }
    } else {
        out("nvkms:     no valid EDID\n");
    }
    list_modes(dev, dh, dpy);
}

int main(int argc, char **argv) {
    if (argc < 2) {
        out("usage: nvkms VERSION\n");
        return 2;
    }
    /* The GPU's node exists once nvidia probed one (csrc/nvidia/nv-pci.c). NVKMS only
     * opens GPUs RM already has attached (nvkms-rm.c OpenDevice walks
     * GPU_GET_ATTACHED_IDS), so like X or nvidia-persistenced we hold /dev/nvidia0
     * open for the whole run: the first open brings the GPU up (rm_init_adapter),
     * the last close shuts it down. */
    kmsg = open("/dev/kmsg", O_WRONLY, 0);
    struct stat st;
    int have_gpu = stat("/dev/nvidia0", &st) == 0;
    int gfd = -1;
    if (have_gpu) {
        out("nvkms: opening /dev/nvidia0 (GPU bring-up)...\n");
        gfd = open("/dev/nvidia0", O_RDWR, 0);
        if (gfd < 0) {
            fail("open /dev/nvidia0 (see the kernel log for rm_init_adapter)", gfd);
            return 1;
        }
    }

    fd = open("/dev/nvidia-modeset", O_RDWR, 0);
    if (fd < 0) {
        fail("open /dev/nvidia-modeset", fd);
        return 1;
    }

    /* A wrong version is refused with VERSION_MISMATCH. */
    memset(&alloc, 0, sizeof alloc);
    copy(alloc.request.versionString, "0.0.0", sizeof alloc.request.versionString);
    long r = nvkms(NVKMS_IOCTL_ALLOC_DEVICE, &alloc, sizeof alloc);
    if (r != -1 || alloc.reply.status != NVKMS_ALLOC_DEVICE_STATUS_VERSION_MISMATCH)
        fail("ALLOC_DEVICE with a wrong version", r ? (long)alloc.reply.status : r);

    /* A malformed command is refused without harm. */
    r = nvkms(NVKMS_IOCTL_ALLOC_DEVICE, &alloc, 4);
    if (r == 0) fail("ALLOC_DEVICE with a short parameter block", r);

    /* The first GPU (RM device instance 0). */
    memset(&alloc, 0, sizeof alloc);
    copy(alloc.request.versionString, argv[1], sizeof alloc.request.versionString);
    alloc.request.deviceId.rmDeviceId = 0;
    /* No 3D engine (headSurface): plain display only, the least to bring up. */
    alloc.request.no3d = NV_TRUE;
    r = nvkms(NVKMS_IOCTL_ALLOC_DEVICE, &alloc, sizeof alloc);
    if (!have_gpu) {
        /* NVKMS must refuse cleanly (RM has no device instance 0). */
        if (r == 0 || alloc.reply.status == NVKMS_ALLOC_DEVICE_STATUS_SUCCESS) fail("ALLOC_DEVICE without a GPU", r);
        out("nvkms: no GPU (ALLOC_DEVICE status ");
        out_num(alloc.reply.status);
        out(")\n");
        close(fd);
        return failures ? 1 : 0;
    }
    if (r != 0 || alloc.reply.status != NVKMS_ALLOC_DEVICE_STATUS_SUCCESS) {
        fail("ALLOC_DEVICE status", alloc.reply.status);
        close(fd);
        close(gfd);
        return 1;
    }
    NvKmsDeviceHandle dev = alloc.reply.deviceHandle;
    out("nvkms: device allocated: ");
    out_num(alloc.reply.numDisps);
    out(" disp(s), ");
    out_num(alloc.reply.numHeads);
    out(" heads, max ");
    out_num(alloc.reply.maxWidthInPixels);
    out("x");
    out_num(alloc.reply.maxHeightInPixels);
    out("\n");

    int connected = 0;
    for (NvU32 d = 0; d < alloc.reply.numDisps; d++) {
        NvKmsDispHandle dh = alloc.reply.dispHandles[d];
        memset(&disp, 0, sizeof disp);
        disp.request.deviceHandle = dev;
        disp.request.dispHandle = dh;
        r = nvkms(NVKMS_IOCTL_QUERY_DISP, &disp, sizeof disp);
        if (r != 0) {
            fail("QUERY_DISP", r);
            continue;
        }
        out("nvkms: disp ");
        out_num(d);
        out(": ");
        out(disp.reply.gpuString);
        out(", ");
        out_num(disp.reply.numConnectors);
        out(" connectors\n");

        for (NvU32 c = 0; c < disp.reply.numConnectors; c++) {
            memset(&conn, 0, sizeof conn);
            conn.request.deviceHandle = dev;
            conn.request.dispHandle = dh;
            conn.request.connectorHandle = disp.reply.connectorHandles[c];
            r = nvkms(NVKMS_IOCTL_QUERY_CONNECTOR_STATIC_DATA, &conn, sizeof conn);
            if (r != 0) {
                fail("QUERY_CONNECTOR_STATIC_DATA", r);
                continue;
            }
            out("nvkms: connector ");
            out_num(c);
            out(": ");
            out(NvKmsConnectorTypeString(conn.reply.type));
            out("-");
            out_num(conn.reply.typeIndex);
            out(", dpy 0x");
            out_hex(nvDpyIdToNvU32(conn.reply.dpyId));
            out("\n");
        }

        NVDpyId dpy;
        FOR_ALL_DPY_IDS(dpy, disp.reply.validDpys) {
            list_dpy(dev, dh, dpy);
            if (dpyd.reply.connected) connected++;
        }
    }

    struct NvKmsFreeDeviceParams fr = { .request = { .deviceHandle = dev } };
    r = nvkms(NVKMS_IOCTL_FREE_DEVICE, &fr, sizeof fr);
    if (r != 0) fail("FREE_DEVICE", r);
    close(fd);
    close(gfd);

    out("nvkms: ");
    out_num(connected);
    out(" display(s) connected\n");
    if (failures) return 1;
    out("nvkms: ok\n");
    return 0;
}

#else
int main(void) {
    print("nvkms: built without NVIDIA's NVKMS headers (run tools/build-nvidia.sh)\n");
    return 1;
}
#endif
