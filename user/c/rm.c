/* rm file...  (empty directories too) */
#include "sys.h"
int main(int argc, char **argv) {
    int rc = 0;
    if (argc < 2) { print("usage: rm path...\n"); return 1; }
    for (int i = 1; i < argc; i++) {
        long r = unlink(argv[i]);
        if (r == -EISDIR) r = rmdir(argv[i]);
        if (r < 0) { print("rm: "); print(argv[i]); print(": "); print(strerror(r)); print("\n"); rc = 1; }
    }
    return rc;
}
