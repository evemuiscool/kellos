/* sleep SECONDS (decimals allowed, e.g. 0.5) */
#include "sys.h"
int main(int argc, char **argv) {
    if (argc < 2) { print("usage: sleep seconds\n"); return 1; }
    const char *s = argv[1];
    long sec = 0, ns = 0, scale = 100000000;
    while (*s >= '0' && *s <= '9') sec = sec * 10 + (*s++ - '0');
    if (*s == '.') for (s++; *s >= '0' && *s <= '9' && scale; s++, scale /= 10) ns += (*s - '0') * scale;
    struct timespec t = {sec, ns};
    return nanosleep(&t) < 0;
}
