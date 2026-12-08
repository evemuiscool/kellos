#include "sys.h"
int main(int argc, char **argv) {
    int rc = 0;
    if (argc < 2) { print("usage: mkdir dir...\n"); return 1; }
    for (int i = 1; i < argc; i++) {
        long r = mkdir(argv[i], 0755);
        if (r < 0) { print("mkdir: "); print(argv[i]); print(": "); print(strerror(r)); print("\n"); rc = 1; }
    }
    return rc;
}
