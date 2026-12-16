/* Syzkaller regression: connect() of a stream AF_UNIX socket to its own bound name took
 * the socket's lock for itself and for the target in one expression and panicked the
 * kernel ("taken recursively", net::unix::connect). Linux: ECONNREFUSED, it isn't
 * listening. Passes if every attempt returns that. */
#include "sys.h"

#define SYS_socket 41
#define SYS_connect 42
#define SYS_bind 49
#define AF_UNIX 1
#define SOCK_STREAM 1
#define SOCK_SEQPACKET 5
#define ECONNREFUSED 111

struct sockaddr_un { unsigned short family; char path[108]; };

static int fails;
static void try(int type, int abstract) {
    struct sockaddr_un a = { AF_UNIX, { 0 } };
    strcpy(a.path + abstract, "/tmp/repro_unixself");
    long len = 2 + abstract + strlen(a.path + abstract) + 1;
    unlink("/tmp/repro_unixself");
    int s = syscall3(SYS_socket, AF_UNIX, type, 0);
    long b = syscall3(SYS_bind, s, &a, len), c = syscall3(SYS_connect, s, &a, len);
    if (s < 0 || b != 0 || c != -ECONNREFUSED) {
        print("repro_unixself: FAIL type "); print_num(type); print(abstract ? " abstract" : " path");
        print(": bind "); print_num(b); print(", connect "); print_num(c); print("\n"); fails++;
    }
    close(s);
}

int main(void) {
    try(SOCK_STREAM, 0); try(SOCK_STREAM, 1);
    try(SOCK_SEQPACKET, 0); try(SOCK_SEQPACKET, 1);
    unlink("/tmp/repro_unixself");
    if (fails) return 1;
    print("repro_unixself: ok\n");
    return 0;
}
