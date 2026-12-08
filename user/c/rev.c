/* rev: print each input line reversed. Interactive (a prompt, "quit") on a terminal. */
#include "sys.h"

static char in[4096];
static long ilen, ipos;
static int getc0(void) {
    if (ipos == ilen) { ilen = read(0, in, sizeof in); ipos = 0; if (ilen <= 0) { ilen = 0; return -1; } }
    return (unsigned char)in[ipos++];
}

int main(void) {
    static char buf[8192];
    int tty = isatty(0);
    if (tty) print("Type lines to reverse; 'quit' or Ctrl+D to stop.\n");
    for (;;) {
        if (tty) print("rev> ");
        long n = 0; int c;
        while ((c = getc0()) >= 0 && c != '\n') if (n < (long)sizeof buf - 1) buf[n++] = c;
        if (c < 0 && n == 0) { if (tty) print("\n"); break; }
        buf[n] = 0;
        if (tty && streq(buf, "quit")) break;
        for (long i = 0; i < n / 2; i++) { char t = buf[i]; buf[i] = buf[n - 1 - i]; buf[n - 1 - i] = t; }
        buf[n++] = '\n';
        write(1, buf, n);
        if (c < 0) break;
    }
    return 0;
}
