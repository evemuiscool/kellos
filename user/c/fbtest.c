/* Draws a box through a mapping of /dev/fb0 (tests/virtio/common.rs looks for it on the
 * host): colour 11aa55 at 192,8 to 223,39. */
#include "sys.h"

int main(void) {
    unsigned char fix[80];
    int fd = open("/dev/fb0", 2, 0);
    if (fd < 0 || syscall3(SYS_ioctl, fd, 0x4602, fix) < 0) { print("fbtest: no /dev/fb0\n"); return 1; }
    unsigned len = *(unsigned *)(fix + 24), pitch = *(unsigned *)(fix + 48);
    unsigned char *m = mmap(0, len, 3, 1, fd, 0);
    if ((long)m < 0 && (long)m > -4096) { print("fbtest: mmap failed\n"); return 1; }
    for (int y = 8; y < 40; y++)
        for (int x = 192; x < 224; x++) ((volatile unsigned *)(m + y * pitch))[x] = 0x11aa55;
    return 0;
}
