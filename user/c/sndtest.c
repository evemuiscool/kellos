/* Sound from user space, through the raw ALSA and OSS kernel interfaces (tests/sound.rs).
 *
 *   sndtest info            control device: card info, elements, PCM devices
 *   sndtest alsa HZ MS [mmap]  a sine tone on /dev/snd/pcmC0D0p: HW_REFINE, HW_PARAMS
 *                           (S16_LE stereo 48 kHz), SW_PARAMS, PREPARE, WRITEI_FRAMES (or
 *                           mmap + SYNC_PTR), DRAIN; checks the pointers and the time taken
 *   sndtest oss HZ MS       a sine tone on /dev/dsp as 16-bit mono at 22050 Hz (converted
 *                           and resampled in the kernel), then close (which drains)
 *   sndtest xrun            underrun: EPIPE, then PREPARE recovers
 *   sndtest mixer           Master volume through the control device and /dev/mixer
 *   sndtest busy            a second opener gets EBUSY
 *
 * Prints "ok ..." / "FAIL ..." lines; exit status: number of failures. */
#include "sys.h"

#define O_NONBLOCK 04000
#define MAP_SHARED 1
#define EPIPE 32
#define EBUSY 16

static int fails;
static void check(int ok, const char *what) { print(ok ? "ok " : "FAIL "); print(what); print("\n"); if (!ok) fails++; }
static long ioctl(int fd, unsigned long req, void *arg) { return syscall3(SYS_ioctl, fd, req, arg); }
static void *memset_(void *d, int c, size_t n) { unsigned char *p = d; while (n--) *p++ = (unsigned char)c; return d; }
static long now_ms(void) { struct timespec t; clock_gettime(1, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static void msleep(long ms) { struct timespec t = { ms / 1000, (ms % 1000) * 1000000 }; nanosleep(&t); }

/* ---- ALSA ABI (sound/asound.h) ---- */
struct snd_mask { unsigned bits[8]; };
struct snd_interval { unsigned min, max, flags; };
struct snd_pcm_hw_params {
    unsigned flags; struct snd_mask masks[3]; struct snd_mask mres[5];
    struct snd_interval intervals[12]; struct snd_interval ires[9];
    unsigned rmask, cmask, info, msbits, rate_num, rate_den; unsigned long fifo_size;
    unsigned char sync[16], reserved[48];
};
struct snd_pcm_sw_params {
    int tstamp_mode; unsigned period_step, sleep_min; unsigned long avail_min, xfer_align, start_threshold,
    stop_threshold, silence_threshold, silence_size, boundary; unsigned proto, tstamp_type; unsigned char reserved[56];
};
struct snd_pcm_status {
    int state; struct timespec trigger_tstamp, tstamp; unsigned long appl_ptr, hw_ptr; long delay;
    unsigned long avail, avail_max, overrange; int suspended_state; unsigned audio_tstamp_data;
    struct timespec audio_tstamp, driver_tstamp; unsigned audio_tstamp_accuracy; unsigned char reserved[52 - 2 * sizeof(struct timespec)];
};
struct snd_pcm_sync_ptr {
    unsigned flags;
    union { struct { int state, pad1; unsigned long hw_ptr; struct timespec tstamp; int suspended_state; struct timespec audio_tstamp; } status; unsigned char r[64]; } s;
    union { struct { unsigned long appl_ptr, avail_min; } control; unsigned char r[64]; } c;
};
struct snd_xferi { long result; void *buf; unsigned long frames; };
struct snd_ctl_card_info { int card, pad; char id[16], driver[16], name[32], longname[80], reserved_[16], mixername[80], components[128]; };
struct snd_ctl_elem_id { unsigned numid; int iface; unsigned device, subdevice; char name[44]; unsigned index; };
struct snd_ctl_elem_list { unsigned offset, space, used, count; struct snd_ctl_elem_id *pids; unsigned char reserved[50]; };
struct snd_ctl_elem_info { struct snd_ctl_elem_id id; int type; unsigned access, count; int owner; long value[128 / sizeof(long)]; unsigned char reserved[64]; };
struct snd_ctl_elem_value { struct snd_ctl_elem_id id; unsigned indirect; long value[128]; unsigned char reserved[128]; };
struct snd_pcm_info { unsigned device, subdevice; int stream, card; char id[64], name[80], subname[32]; int dev_class, dev_subclass; unsigned subdevices_count, subdevices_avail; unsigned char sync[16], reserved[64]; };

/* The structures with longs in them: their size, and so the number, depends on the word size. */
#define IOW(nr, type) (0x40000000UL | sizeof(type) << 16 | (nr))
#define IOR(nr, type) (0x80000000UL | sizeof(type) << 16 | (nr))
#define IOWR(nr, type) (0xc0000000UL | sizeof(type) << 16 | (nr))
#define PCM_PVERSION 0x80044100UL
#define PCM_INFO 0x81204101UL
#define PCM_HW_REFINE IOWR(0x4110, struct snd_pcm_hw_params)
#define PCM_HW_PARAMS IOWR(0x4111, struct snd_pcm_hw_params)
#define PCM_SW_PARAMS IOWR(0x4113, struct snd_pcm_sw_params)
#define PCM_STATUS IOR(0x4120, struct snd_pcm_status)
#define PCM_SYNC_PTR IOWR(0x4123, struct snd_pcm_sync_ptr)
#define PCM_PREPARE 0x4140UL
#define PCM_START 0x4142UL
#define PCM_DROP 0x4143UL
#define PCM_DRAIN 0x4144UL
#define PCM_WRITEI IOW(0x4150, struct snd_xferi)
#define CTL_PVERSION 0x80045500UL
#define CTL_CARD_INFO 0x81785501UL
#define CTL_ELEM_LIST IOWR(0x5510, struct snd_ctl_elem_list)
#define CTL_ELEM_INFO 0xc1105511UL
#define CTL_ELEM_READ IOWR(0x5512, struct snd_ctl_elem_value)
#define CTL_ELEM_WRITE IOWR(0x5513, struct snd_ctl_elem_value)
#define CTL_TLV_READ 0xc008551aUL
#define CTL_PCM_NEXT_DEVICE 0x80045530UL
#define CTL_PCM_INFO 0xc1205531UL
#define SOUND_MIXER_READ_VOLUME 0x80044d00UL
#define SOUND_MIXER_WRITE_VOLUME 0xc0044d00UL
#define SNDCTL_DSP_SPEED 0xc0045002UL
#define SNDCTL_DSP_SETFMT 0xc0045005UL
#define SNDCTL_DSP_CHANNELS 0xc0045006UL
#define SNDCTL_DSP_GETOSPACE 0x8010500cUL

enum { ACCESS, FORMAT, SUBFORMAT };
enum { SAMPLE_BITS = 8, FRAME_BITS, CHANNELS, RATE, PERIOD_TIME, PERIOD_SIZE, PERIOD_BYTES, PERIODS, BUFFER_TIME, BUFFER_SIZE, BUFFER_BYTES, TICK_TIME };
#define IV(p, k) ((p)->intervals[(k) - SAMPLE_BITS])

static void params_any(struct snd_pcm_hw_params *p) {
    memset_(p, 0, sizeof *p);
    for (int k = 0; k < 3; k++) for (int i = 0; i < 8; i++) p->masks[k].bits[i] = ~0u;
    for (int k = 0; k < 12; k++) { p->intervals[k].min = 0; p->intervals[k].max = ~0u; }
    p->rmask = ~0u; p->info = ~0u;
}
static void set_mask(struct snd_pcm_hw_params *p, int k, unsigned v) { memset_(&p->masks[k], 0, 32); p->masks[k].bits[v / 32] = 1u << (v % 32); }
static void set_iv(struct snd_pcm_hw_params *p, int k, unsigned v) { IV(p, k).min = v; IV(p, k).max = v; IV(p, k).flags = 4; }

/* ---- a sine without libm: Taylor series for the recurrence's cosine ---- */
static double cosine(double x) { double t = 1, s = 1; for (int i = 1; i < 12; i++) { t *= -x * x / ((2 * i - 1) * (2 * i)); s += t; } return s; }
struct osc { double c, y1, y2; };
static void osc_init(struct osc *o, double hz, double rate) {
    double w = 2 * 3.14159265358979 * hz / rate;
    o->c = 2 * cosine(w); o->y1 = 0; o->y2 = -cosine(w - 3.14159265358979 / 2); /* sin(-w) */
}
static short osc_next(struct osc *o) { double y = o->c * o->y1 - o->y2; o->y2 = o->y1; o->y1 = y; return (short)(y * 12000); }

static int open_pcm(int flags) {
    int fd = open("/dev/snd/pcmC0D0p", O_RDWR | flags, 0);
    if (fd < 0) { print("open pcmC0D0p: "); print(strerror(fd)); print("\n"); }
    return fd;
}

/* HW_PARAMS for S16_LE stereo at `rate`, `period` frames x `periods`. */
static int setup(int fd, unsigned access, unsigned rate, unsigned period, unsigned periods, unsigned long *boundary) {
    struct snd_pcm_hw_params p;
    params_any(&p);
    set_mask(&p, ACCESS, access); set_mask(&p, FORMAT, 2);
    set_iv(&p, CHANNELS, 2); set_iv(&p, RATE, rate); set_iv(&p, PERIOD_SIZE, period); set_iv(&p, PERIODS, periods);
    long r = ioctl(fd, PCM_HW_PARAMS, &p);
    if (r < 0) { print("HW_PARAMS: "); print(strerror(r)); print("\n"); return -1; }
    if (IV(&p, BUFFER_SIZE).min != period * periods || IV(&p, BUFFER_BYTES).min != period * periods * 4 || IV(&p, PERIOD_TIME).min == 0) {
        print("HW_PARAMS result: buffer "); print_num(IV(&p, BUFFER_SIZE).min); print(" bytes "); print_num(IV(&p, BUFFER_BYTES).min); print("\n");
        return -1;
    }
    struct snd_pcm_sw_params sw;
    memset_(&sw, 0, sizeof sw);
    sw.avail_min = period; sw.start_threshold = period * periods; sw.stop_threshold = period * periods;
    r = ioctl(fd, PCM_SW_PARAMS, &sw);
    if (r < 0) { print("SW_PARAMS: "); print(strerror(r)); print("\n"); return -1; }
    *boundary = sw.boundary;
    return 0;
}

static int cmd_info(void) {
    int fd = open("/dev/snd/controlC0", O_RDWR, 0);
    check(fd >= 0, "open controlC0");
    if (fd < 0) return fails;
    int v = 0;
    check(ioctl(fd, CTL_PVERSION, &v) == 0 && v >= 0x20000, "CTL_PVERSION");
    struct snd_ctl_card_info ci;
    check(ioctl(fd, CTL_CARD_INFO, &ci) == 0 && ci.card == 0, "CARD_INFO");
    print("card: id="); print(ci.id); print(" driver="); print(ci.driver); print(" name="); print(ci.name);
    print("\n  longname="); print(ci.longname); print("\n  mixer="); print(ci.mixername); print("\n");
    struct snd_ctl_elem_id ids[8];
    struct snd_ctl_elem_list l; memset_(&l, 0, sizeof l); l.space = 8; l.pids = ids;
    check(ioctl(fd, CTL_ELEM_LIST, &l) == 0 && l.count >= 1 && l.used == l.count, "ELEM_LIST");
    for (unsigned i = 0; i < l.used; i++) {
        struct snd_ctl_elem_info ei; memset_(&ei, 0, sizeof ei); ei.id.numid = ids[i].numid;
        long r = ioctl(fd, CTL_ELEM_INFO, &ei);
        print("  element "); print_num(ids[i].numid); print(" '"); print(ids[i].name); print("' type "); print_num(ei.type);
        print(" count "); print_num(ei.count); print(" range "); print_num(ei.value[0]); print(".."); print_num(ei.value[1]); print("\n");
        check(r == 0, "ELEM_INFO");
    }
    int dev = -1;
    check(ioctl(fd, CTL_PCM_NEXT_DEVICE, &dev) == 0 && dev == 0, "PCM_NEXT_DEVICE 0");
    check(ioctl(fd, CTL_PCM_NEXT_DEVICE, &dev) == 0 && dev == -1, "PCM_NEXT_DEVICE end");
    struct snd_pcm_info pi; memset_(&pi, 0, sizeof pi);
    check(ioctl(fd, CTL_PCM_INFO, &pi) == 0 && pi.subdevices_count == 1, "PCM_INFO playback");
    print("pcm 0: "); print(pi.id); print("\n");
    pi.stream = 1;
    check(ioctl(fd, CTL_PCM_INFO, &pi) < 0, "PCM_INFO capture: none");
    close(fd);

    fd = open_pcm(0);
    check(fd >= 0, "open pcm");
    if (fd < 0) return fails;
    struct snd_pcm_hw_params p; params_any(&p);
    check(ioctl(fd, PCM_HW_REFINE, &p) == 0, "HW_REFINE any");
    print("refined: rate "); print_num(IV(&p, RATE).min); print(".."); print_num(IV(&p, RATE).max);
    print(" channels "); print_num(IV(&p, CHANNELS).min); print(".."); print_num(IV(&p, CHANNELS).max);
    print(" formats "); print_hex(p.masks[FORMAT].bits[0]);
    print(" buffer bytes "); print_num(IV(&p, BUFFER_BYTES).min); print(".."); print_num(IV(&p, BUFFER_BYTES).max);
    print(" periods "); print_num(IV(&p, PERIODS).min); print(".."); print_num(IV(&p, PERIODS).max); print("\n");
    check(p.masks[FORMAT].bits[0] & 4, "S16_LE offered");
    /* An impossible request fails. */
    params_any(&p); set_iv(&p, CHANNELS, 7);
    check(ioctl(fd, PCM_HW_REFINE, &p) < 0, "7 channels refused");
    close(fd);
    return fails;
}

static int cmd_alsa(long hz, long ms, int use_mmap) {
    int fd = open_pcm(0);
    if (fd < 0) return 1;
    unsigned long boundary;
    const unsigned rate = 48000, period = 1024, periods = 4;
    if (setup(fd, use_mmap ? 0 : 3, rate, period, periods, &boundary) < 0) { check(0, "setup"); return fails; }
    check(boundary >= period * periods, "boundary");
    check(ioctl(fd, PCM_PREPARE, 0) == 0, "PREPARE");
    long total = rate * ms / 1000;
    struct osc o; osc_init(&o, hz, rate);
    static short buf[2 * 1024];
    short *ring = 0;
    if (use_mmap) {
        ring = mmap(0, period * periods * 4, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        check((long)ring > 0 || (long)ring < -4096, "mmap buffer");
        if ((long)ring < 0 && (long)ring > -4096) return fails;
        check((long)mmap(0, 4096, PROT_READ, MAP_SHARED, fd, 0x80000000L) < 0, "status page not mappable (SYNC_PTR instead)");
    }
    long t0 = now_ms(), done = 0;
    int started = 0;
    while (done < total) {
        long n = total - done; if (n > 1024) n = 1024;
        if (!use_mmap) {
            for (long i = 0; i < n; i++) buf[2 * i] = buf[2 * i + 1] = osc_next(&o);
            struct snd_xferi x = { 0, buf, (unsigned long)n };
            long r = ioctl(fd, PCM_WRITEI, &x);
            if (r < 0 || x.result != n) { print("WRITEI: "); print(strerror(r)); print(" result "); print_num(x.result); print("\n"); check(0, "WRITEI"); break; }
            done += n;
        } else {
            struct snd_pcm_sync_ptr sp; memset_(&sp, 0, sizeof sp);
            sp.flags = 2 | 4 | 1; /* APPL | AVAIL_MIN: read them; HWSYNC */
            if (ioctl(fd, PCM_SYNC_PTR, &sp) < 0) { check(0, "SYNC_PTR"); break; }
            unsigned long appl = sp.c.control.appl_ptr, hw = sp.s.status.hw_ptr;
            long avail = (long)(hw + period * periods - appl);
            if (sp.s.status.state == 4) { check(0, "mmap: unexpected underrun"); break; }
            if (avail < (long)n) {
                if (!started) { check(ioctl(fd, PCM_START, 0) == 0, "START"); started = 1; }
                msleep(5); continue;
            }
            for (long i = 0; i < n; i++) {
                unsigned long f = (appl + i) % (period * periods);
                ring[2 * f] = ring[2 * f + 1] = osc_next(&o);
            }
            memset_(&sp, 0, sizeof sp);
            sp.flags = 4; /* write appl_ptr, read avail_min */
            sp.c.control.appl_ptr = appl + n;
            if (ioctl(fd, PCM_SYNC_PTR, &sp) < 0 || sp.c.control.appl_ptr != appl + n) { check(0, "SYNC_PTR commit"); break; }
            done += n;
        }
    }
    if (use_mmap && !started) check(ioctl(fd, PCM_START, 0) == 0, "START");
    struct snd_pcm_status st;
    check(ioctl(fd, PCM_STATUS, &st) == 0 && st.state == 3, "STATUS: running");
    check(ioctl(fd, PCM_DRAIN, 0) == 0, "DRAIN");
    long took = now_ms() - t0;
    check(ioctl(fd, PCM_STATUS, &st) == 0, "STATUS");
    print("played "); print_num(done); print(" frames, hw_ptr "); print_num(st.hw_ptr); print(", appl_ptr "); print_num(st.appl_ptr);
    print(", state "); print_num(st.state); print(", "); print_num(took); print(" ms\n");
    check(st.state == 1, "state SETUP after drain");
    check(st.appl_ptr == (unsigned long)total && st.hw_ptr >= (unsigned long)total, "pointers");
    check(took >= ms * 6 / 10 && took <= ms * 3 + 500, "real-time playback");
    close(fd);
    return fails;
}

static int cmd_oss(long hz, long ms) {
    int fd = open("/dev/dsp", O_WRONLY, 0);
    check(fd >= 0, "open /dev/dsp");
    if (fd < 0) return fails;
    int v = 0x10; check(ioctl(fd, SNDCTL_DSP_SETFMT, &v) == 0 && v == 0x10, "SETFMT S16_LE");
    v = 1; check(ioctl(fd, SNDCTL_DSP_CHANNELS, &v) == 0 && v == 1, "CHANNELS 1");
    v = 22050; check(ioctl(fd, SNDCTL_DSP_SPEED, &v) == 0 && v == 22050, "SPEED 22050");
    int space[4]; check(ioctl(fd, SNDCTL_DSP_GETOSPACE, space) == 0 && space[3] > 0 && space[2] > 0, "GETOSPACE");
    long total = 22050 * ms / 1000, done = 0, t0 = now_ms();
    struct osc o; osc_init(&o, hz, 22050);
    static short buf[2048];
    while (done < total) {
        long n = total - done; if (n > 2048) n = 2048;
        for (long i = 0; i < n; i++) buf[i] = osc_next(&o);
        long w = write(fd, buf, n * 2);
        if (w != n * 2) { print("write: "); print_num(w); print("\n"); check(0, "write"); break; }
        done += n;
    }
    close(fd); /* drains */
    long took = now_ms() - t0;
    print("oss: "); print_num(done); print(" samples in "); print_num(took); print(" ms\n");
    check(took >= ms * 6 / 10 && took <= ms * 3 + 500, "real-time playback (close drains)");
    return fails;
}

static int cmd_xrun(void) {
    int fd = open_pcm(0);
    if (fd < 0) return 1;
    unsigned long boundary;
    if (setup(fd, 3, 48000, 512, 4, &boundary) < 0) { check(0, "setup"); return fails; }
    check(ioctl(fd, PCM_PREPARE, 0) == 0, "PREPARE");
    static short buf[2 * 2048];
    memset_(buf, 0, sizeof buf);
    struct snd_xferi x = { 0, buf, 2048 };
    check(ioctl(fd, PCM_WRITEI, &x) == 0 && x.result == 2048, "fill the buffer (starts)");
    msleep(200); /* 43 ms of audio: underrun */
    struct snd_pcm_status st;
    check(ioctl(fd, PCM_STATUS, &st) == 0 && st.state == 4, "STATUS: XRUN");
    x.result = 0;
    long r = ioctl(fd, PCM_WRITEI, &x);
    check(r == -EPIPE, "write after underrun: EPIPE");
    check(ioctl(fd, PCM_PREPARE, 0) == 0, "PREPARE recovers");
    x.frames = 1024;
    check(ioctl(fd, PCM_WRITEI, &x) == 0 && x.result == 1024, "write again");
    check(ioctl(fd, PCM_DROP, 0) == 0, "DROP");
    close(fd);
    return fails;
}

static int cmd_mixer(void) {
    int fd = open("/dev/snd/controlC0", O_RDWR, 0);
    if (fd < 0) { check(0, "open controlC0"); return fails; }
    struct snd_ctl_elem_info ei; memset_(&ei, 0, sizeof ei);
    ei.id.iface = 2; strcpy(ei.id.name, "Master Playback Volume");
    if (ioctl(fd, CTL_ELEM_INFO, &ei) < 0) { print("no Master volume\n"); close(fd); return fails; }
    long max = ei.value[1];
    struct snd_ctl_elem_value ev; memset_(&ev, 0, sizeof ev);
    ev.id.numid = ei.id.numid;
    check(ioctl(fd, CTL_ELEM_READ, &ev) == 0, "ELEM_READ");
    long l0 = ev.value[0], r0 = ev.value[1];
    print("volume "); print_num(l0); print("/"); print_num(r0); print(" of "); print_num(max); print("\n");
    ev.value[0] = max / 2; ev.value[1] = max / 4;
    check(ioctl(fd, CTL_ELEM_WRITE, &ev) == 0, "ELEM_WRITE");
    memset_(&ev.value, 0, sizeof ev.value);
    check(ioctl(fd, CTL_ELEM_READ, &ev) == 0 && ev.value[0] == max / 2 && ev.value[1] == max / 4, "read back");
    unsigned tlv[6] = { ei.id.numid, 16 };
    check(ioctl(fd, CTL_TLV_READ, tlv) == 0 && tlv[2] == 1 && tlv[3] == 8, "TLV dB scale");
    print("dB: min "); print_num((int)tlv[4]); print(" step "); print_num(tlv[5] & 0xffff); print(" (1/100 dB)\n");
    int m = open("/dev/mixer", O_RDWR, 0);
    check(m >= 0, "open /dev/mixer");
    int vol = 0;
    check(ioctl(m, SOUND_MIXER_READ_VOLUME, &vol) == 0 && (vol & 0xff) == (int)((max / 2 * 100 + max / 2) / max), "OSS reads the volume");
    vol = 100 | 100 << 8;
    check(ioctl(m, SOUND_MIXER_WRITE_VOLUME, &vol) == 0 && vol == (100 | 100 << 8), "OSS sets 100%");
    check(ioctl(fd, CTL_ELEM_READ, &ev) == 0 && ev.value[0] == max && ev.value[1] == max, "ALSA sees it");
    ev.value[0] = l0; ev.value[1] = r0;
    ioctl(fd, CTL_ELEM_WRITE, &ev);
    close(m);
    close(fd);
    return fails;
}

static int cmd_busy(void) {
    int fd = open_pcm(0);
    check(fd >= 0, "open pcm");
    int fd2 = open_pcm(O_NONBLOCK);
    check(fd2 == -EBUSY, "second pcm open: EBUSY");
    int d = open("/dev/dsp", O_WRONLY, 0);
    check(d == -EBUSY, "/dev/dsp while pcm open: EBUSY");
    close(fd);
    d = open("/dev/dsp", O_WRONLY, 0);
    check(d >= 0, "/dev/dsp after close");
    close(d);
    return fails;
}

int main(int argc, char **argv) {
    if (argc < 2) { eprint("usage: sndtest info|alsa HZ MS [mmap]|oss HZ MS|xrun|mixer|busy\n"); return 1; }
    if (streq(argv[1], "info")) return cmd_info();
    if (streq(argv[1], "alsa") && argc >= 4) return cmd_alsa(parse_num(argv[2]), parse_num(argv[3]), argc > 4 && streq(argv[4], "mmap"));
    if (streq(argv[1], "oss") && argc >= 4) return cmd_oss(parse_num(argv[2]), parse_num(argv[3]));
    if (streq(argv[1], "xrun")) return cmd_xrun();
    if (streq(argv[1], "mixer")) return cmd_mixer();
    if (streq(argv[1], "busy")) return cmd_busy();
    eprint("sndtest: bad arguments\n");
    return 1;
}
