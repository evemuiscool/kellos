/* kill [-SIGNUM] pid... */
#include "sys.h"
int main(int argc, char **argv) {
    int sig = SIGTERM, i = 1, rc = 0;
    if (argc > 1 && argv[1][0] == '-') { sig = (int)parse_num(argv[1] + 1); i = 2; }
    if (i >= argc) { print("usage: kill [-SIG] pid...\n"); return 1; }
    for (; i < argc; i++) {
        long r = kill(parse_num(argv[i]), sig);
        if (r < 0) { print("kill: "); print(argv[i]); print(": "); print(strerror(r)); print("\n"); rc = 1; }
    }
    return rc;
}
