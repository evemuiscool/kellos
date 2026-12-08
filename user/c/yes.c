/* yes [text] : repeat forever (until the reader goes away: SIGPIPE) */
#include "sys.h"
int main(int argc, char **argv) {
    static char b[4096]; const char *s = argc > 1 ? argv[1] : "y"; long len = strlen(s), n = 0;
    while (n + len + 1 <= (long)sizeof b) { for (long i = 0; i < len; i++) b[n++] = s[i]; b[n++] = '\n'; }
    for (;;) if (write(1, b, n) < 0) return 1;
}
