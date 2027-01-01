/* maptest FILE: writes into FILE through a shared mapping of its second page.
 * maptest -r FILE: prints what a mapping of FILE starts with (tests/virtio/common.rs). */
#include "sys.h"

int main(int argc, char **argv) {
    int rd = argc == 3, fd = open(argv[argc - 1], rd ? 0 : 2, 0);
    if (argc < 2 || fd < 0) { print("maptest: can't open\n"); return 1; }
    char *m = mmap(0, rd ? 4096 : 3 * 4096, rd ? 1 : 3, 1, fd, 0);
    if ((long)m < 0 && (long)m > -4096) { print("maptest: mmap failed\n"); return 1; }
    if (rd) { print(m); print("\n"); return 0; }
    const char *t = "written through a mapping";
    for (int i = 0; t[i]; i++) m[4096 + i] = t[i];
    return 0;
}
