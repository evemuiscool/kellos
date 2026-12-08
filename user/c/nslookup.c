#include "net.h"
int main(int argc, char **argv) {
    if (argc != 2) { print("usage: nslookup name\n"); return 2; }
    unsigned char ns[4], ip[4];
    nameserver(ns);
    print("Server:  "); print_ip(ns); print("\n");
    int rc = resolve(argv[1], ip);
    if (rc < 0) { print("** "); print(argv[1]); print(": "); print(resolve_error(rc)); print("\n"); return 1; }
    print("Name:    "); print(argv[1]); print("\nAddress: "); print_ip(ip); print("\n");
    return 0;
}
