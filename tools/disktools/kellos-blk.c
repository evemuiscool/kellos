/* kellos-blk: Kellos's block-device controls for the installer (tools/build-disktools.sh).
 *
 *   kellos-blk unlock DEV    make the whole disk DEV writable (KELLOS_BLKUNLOCK; only on an
 *                            installer boot image, until reboot)
 *   kellos-blk rrpart DEV    read DEV's partition table again (BLKRRPART)
 *   kellos-blk size DEV      DEV's size in bytes (BLKGETSIZE64)
 *   kellos-blk ro DEV        1 if DEV is read-only, else 0 (BLKROGET)
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define KELLOS_BLKUNLOCK 0x4B01
#define K_BLKRRPART 0x125F
#define K_BLKROGET 0x125E
#define K_BLKGETSIZE64 0x80081272UL

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: kellos-blk unlock|rrpart|size|ro DEV\n");
        return 2;
    }
    int fd = open(argv[2], O_RDONLY | O_CLOEXEC);
    if (fd < 0) { fprintf(stderr, "kellos-blk: %s: %s\n", argv[2], strerror(errno)); return 1; }
    const char *cmd = argv[1];
    int r;
    if (!strcmp(cmd, "unlock")) {
        r = ioctl(fd, KELLOS_BLKUNLOCK, 0);
    } else if (!strcmp(cmd, "rrpart")) {
        fsync(fd);
        r = ioctl(fd, K_BLKRRPART, 0);
    } else if (!strcmp(cmd, "size")) {
        uint64_t n = 0;
        r = ioctl(fd, K_BLKGETSIZE64, &n);
        if (r == 0) printf("%llu\n", (unsigned long long)n);
    } else if (!strcmp(cmd, "ro")) {
        int ro = 0;
        r = ioctl(fd, K_BLKROGET, &ro);
        if (r == 0) printf("%d\n", ro);
    } else {
        fprintf(stderr, "kellos-blk: unknown command %s\n", cmd);
        return 2;
    }
    if (r != 0) { fprintf(stderr, "kellos-blk: %s %s: %s\n", cmd, argv[2], strerror(errno)); return 1; }
    return 0;
}
