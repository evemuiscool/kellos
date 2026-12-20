/* Drives a DRM/KMS device the way a display server does, with plain ioctls: names the
 * driver, picks the first connected connector and its preferred mode, makes two dumb
 * buffers, maps and fills them, sets the mode, flips between them waiting for each flip's
 * event with poll() and read(), shares a buffer as a dma-buf fd, and cleans up.
 *
 *   drmtest [/dev/dri/cardN [FLIPS]]     default card0, 10 flips
 *
 * Prints "drmtest: ok" and exits 0 when everything worked. */
#include "sys.h"

#if __has_include(<drm/drm_mode.h>)
#include <drm/drm.h>
#include <drm/drm_mode.h>

#define SYS_poll 7
#define SYS_lseek 8
#define PROT_RW 3
#define MAP_SHARED 1
struct pollfd { int fd; short events, revents; };

static int fd;
unsigned int crtcs[32], conns[32], encs[32], cencs[32];
struct drm_mode_modeinfo modes[256];
static long ioctl(int f, unsigned long req, void *arg) {
    long r;
    do r = syscall3(SYS_ioctl, f, req, arg); while (r == -4 || r == -11); /* as drmIoctl: EINTR, EAGAIN */
    return r;
}
static void die(const char *what, long r) {
    eprint("drmtest: "); eprint(what); eprint(": "); eprint(strerror(-r)); eprint(" ("); print_num(r); print(")\n");
    exit(1);
}
#define DO(req, arg) do { long r_ = ioctl(fd, req, arg); if (r_ < 0) die(#req, r_); } while (0)
static void zero(void *p, size_t n) { char *c = p; while (n--) *c++ = 0; }

struct buf { unsigned int handle, fb, pitch; unsigned long size; unsigned int *map; };

static void make(struct buf *b, unsigned int w, unsigned int h) {
    struct drm_mode_create_dumb c; zero(&c, sizeof c);
    c.width = w; c.height = h; c.bpp = 32;
    DO(DRM_IOCTL_MODE_CREATE_DUMB, &c);
    b->handle = c.handle; b->pitch = c.pitch; b->size = c.size;
    struct drm_mode_fb_cmd f; zero(&f, sizeof f);
    f.width = w; f.height = h; f.pitch = c.pitch; f.bpp = 32; f.depth = 24; f.handle = c.handle;
    DO(DRM_IOCTL_MODE_ADDFB, &f);
    b->fb = f.fb_id;
    struct drm_mode_map_dumb m; zero(&m, sizeof m);
    m.handle = c.handle;
    DO(DRM_IOCTL_MODE_MAP_DUMB, &m);
    b->map = mmap(0, b->size, PROT_RW, MAP_SHARED, fd, m.offset);
    if ((unsigned long)b->map > -4096UL) die("mmap of a dumb buffer", (long)b->map);
}

/* Four vertical bars (red, green, blue, white; inverted for the second buffer), the
 * row number in the low bits. */
static unsigned int pixel(int n, unsigned int x, unsigned int y, unsigned int w) {
    static const unsigned int c[4] = { 0xff0000, 0x00ff00, 0x0000ff, 0xffffff };
    return (c[x * 4 / w] ^ (n ? 0xffffff : 0)) ^ (y & 7);
}
static void fill(struct buf *b, int n, unsigned int w, unsigned int h) {
    for (unsigned int y = 0; y < h; y++)
        for (unsigned int x = 0; x < w; x++) b->map[y * (b->pitch / 4) + x] = pixel(n, x, y, w);
}
static int check(const unsigned int *map, unsigned int pitch, int n, unsigned int w, unsigned int h) {
    for (unsigned int y = 0; y < h; y += 13)
        for (unsigned int x = 0; x < w; x += 17)
            if ((map[y * (pitch / 4) + x] & 0xffffff) != pixel(n, x, y, w)) return 0;
    return 1;
}

int main(int argc, char **argv) {
    const char *path = argc > 1 ? argv[1] : "/dev/dri/card0";
    long flips = argc > 2 ? parse_num(argv[2]) : 10;
    fd = open(path, 2, 0);
    if (fd < 0) die(path, fd);

    char name[32];
    struct drm_version v; zero(&v, sizeof v);
    v.name = name; v.name_len = sizeof name - 1;
    DO(DRM_IOCTL_VERSION, &v);
    name[v.name_len < 31 ? v.name_len : 31] = 0;
    print("drmtest: driver "); print(name); print(" "); print_num(v.version_major); print("."); print_num(v.version_minor);
    print("\n");
    DO(DRM_IOCTL_SET_MASTER, 0);

    struct drm_mode_card_res res; zero(&res, sizeof res);
    res.crtc_id_ptr = (unsigned long)crtcs; res.count_crtcs = 32;
    res.connector_id_ptr = (unsigned long)conns; res.count_connectors = 32;
    res.encoder_id_ptr = (unsigned long)encs; res.count_encoders = 32;
    DO(DRM_IOCTL_MODE_GETRESOURCES, &res);

    struct drm_mode_modeinfo mode; zero(&mode, sizeof mode);
    unsigned int conn = 0, crtc = 0;
    for (unsigned int i = 0; i < res.count_connectors && !conn; i++) {
        struct drm_mode_get_connector c; zero(&c, sizeof c);
        c.connector_id = conns[i];
        DO(DRM_IOCTL_MODE_GETCONNECTOR, &c); /* counts (and probes) */
        unsigned int nm = c.count_modes;
        if (nm > 256) nm = 256;
        zero(&c, sizeof c);
        c.connector_id = conns[i];
        c.modes_ptr = (unsigned long)modes; c.count_modes = nm;
        c.encoders_ptr = (unsigned long)cencs; c.count_encoders = 32;
        DO(DRM_IOCTL_MODE_GETCONNECTOR, &c);
        print("drmtest: connector "); print_num(conns[i]); print(c.connection == 1 ? " connected, " : " not connected, ");
        print_num(c.count_modes); print(" modes\n");
        if (c.connection != 1 || !c.count_modes) continue;
        mode = modes[0];
        for (unsigned int k = 0; k < nm && k < c.count_modes; k++)
            if (modes[k].type & DRM_MODE_TYPE_PREFERRED) { mode = modes[k]; break; }
        /* Any CRTC one of its encoders can use. */
        for (unsigned int k = 0; k < c.count_encoders && !crtc; k++) {
            struct drm_mode_get_encoder e; zero(&e, sizeof e);
            e.encoder_id = cencs[k];
            DO(DRM_IOCTL_MODE_GETENCODER, &e);
            for (unsigned int j = 0; j < res.count_crtcs; j++)
                if (e.possible_crtcs & (1u << j)) { crtc = crtcs[j]; break; }
        }
        if (crtc) conn = conns[i];
    }
    if (!conn) { eprint("drmtest: nothing connected\n"); exit(1); }
    unsigned int w = mode.hdisplay, h = mode.vdisplay;
    print("drmtest: mode "); print(mode.name); print(" "); print_num(w); print("x"); print_num(h); print("@"); print_num(mode.vrefresh); print("\n");

    struct buf b[2];
    for (int i = 0; i < 2; i++) { make(&b[i], w, h); fill(&b[i], i, w, h); }
    if (!check(b[0].map, b[0].pitch, 0, w, h) || !check(b[1].map, b[1].pitch, 1, w, h)) { eprint("drmtest: a buffer reads back wrong\n"); exit(1); }

    struct drm_mode_crtc set; zero(&set, sizeof set);
    set.crtc_id = crtc; set.fb_id = b[0].fb;
    set.set_connectors_ptr = (unsigned long)&conn; set.count_connectors = 1;
    set.mode = mode; set.mode_valid = 1;
    DO(DRM_IOCTL_MODE_SETCRTC, &set);

    struct timespec t0, t1;
    clock_gettime(1, &t0);
    for (long i = 0; i < flips; i++) {
        struct drm_mode_crtc_page_flip pf; zero(&pf, sizeof pf);
        pf.crtc_id = crtc; pf.fb_id = b[(i + 1) & 1].fb; pf.flags = DRM_MODE_PAGE_FLIP_EVENT; pf.user_data = 1000 + i;
        DO(DRM_IOCTL_MODE_PAGE_FLIP, &pf);
        struct pollfd p = { fd, 1, 0 };
        long r = syscall3(SYS_poll, &p, 1, 2000);
        if (r != 1) die("poll for the flip event (timeout if success)", r);
        struct drm_event_vblank ev;
        r = read(fd, &ev, sizeof ev);
        if (r != sizeof ev || ev.base.type != DRM_EVENT_FLIP_COMPLETE || ev.user_data != (unsigned long)(1000 + i)) die("flip event", r);
    }
    clock_gettime(1, &t1);
    long ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
    print("drmtest: "); print_num(flips); print(" flips in "); print_num(ms); print(" ms\n");

    /* A dma-buf: the fd has the buffer's size, maps the same memory, and imports back
     * to the same handle. */
    unsigned long long cap_v[2] = { DRM_CAP_PRIME, 0 };
    DO(DRM_IOCTL_GET_CAP, cap_v);
    if (cap_v[1] & DRM_PRIME_CAP_EXPORT) {
        struct drm_prime_handle ph = { b[0].handle, 02000000 | 2 /* O_CLOEXEC | O_RDWR */, -1 };
        DO(DRM_IOCTL_PRIME_HANDLE_TO_FD, &ph);
        long size = syscall3(SYS_lseek, ph.fd, 0, 2);
        if (size < (long)(b[0].pitch * h)) die("size of the dma-buf", size);
        unsigned int *m = mmap(0, size, PROT_RW, MAP_SHARED, ph.fd, 0);
        if ((unsigned long)m > -4096UL) die("mmap of the dma-buf", (long)m);
        if (!check(m, b[0].pitch, 0, w, h)) { eprint("drmtest: the dma-buf has other contents\n"); exit(1); }
        munmap(m, size);
        struct drm_prime_handle back = { 0, 0, ph.fd };
        DO(DRM_IOCTL_PRIME_FD_TO_HANDLE, &back);
        if (back.handle != b[0].handle) { eprint("drmtest: the dma-buf imported as another buffer\n"); exit(1); }
        close(ph.fd);
        print("drmtest: dma-buf ok\n");
    }

    /* A fork shares the mapping. */
    long pid = fork(); int st = 0;
    if (pid == 0) { b[1].map[5] = 0x123456; exit(check(b[0].map, b[0].pitch, 0, w, h) ? 0 : 1); }
    wait4(pid, &st, 0, 0);
    if (st || b[1].map[5] != 0x123456) { eprint("drmtest: fork does not share the buffers\n"); exit(1); }

    if (argc > 3) { struct timespec s = { parse_num(argv[3]), 0 }; nanosleep(&s); } /* look at it */
    for (int i = 0; i < 2; i++) {
        DO(DRM_IOCTL_MODE_RMFB, &b[i].fb);
        munmap(b[i].map, b[i].size);
        struct drm_mode_destroy_dumb d = { b[i].handle };
        DO(DRM_IOCTL_MODE_DESTROY_DUMB, &d);
    }
    close(fd);
    print("drmtest: ok\n");
    return 0;
}
#else
int main(void) { print("drmtest: built without the DRM headers (linux-libc-dev)\n"); return 1; }
#endif
