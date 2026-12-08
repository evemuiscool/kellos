/* ping [-c count] host : ICMP echo through a Linux-style "ping socket"
 * (SOCK_DGRAM + IPPROTO_ICMP: no root needed, the kernel fills in the identifier). */
#include "net.h"

static void print_ms(long us) {
    print_num(us / 1000); print(".");
    long f = us % 1000;
    if (f < 100) print("0");
    if (f < 10) print("0");
    print_num(f);
}

static unsigned short cksum(unsigned char *p, int n) {
    unsigned long s = 0;
    for (int i = 0; i + 1 < n; i += 2) s += p[i] << 8 | p[i + 1];
    if (n & 1) s += p[n - 1] << 8;
    while (s >> 16) s = (s & 0xffff) + (s >> 16);
    return ~s;
}

int main(int argc, char **argv) {
    long count = 4;
    const char *host = 0;
    for (int i = 1; i < argc; i++) {
        if (streq(argv[i], "-c") && i + 1 < argc) count = parse_num(argv[++i]);
        else host = argv[i];
    }
    if (!host) { print("usage: ping [-c count] host\n"); return 2; }
    unsigned char ip[4];
    int rc = resolve(host, ip);
    if (rc < 0) { print("ping: "); print(host); print(": "); print(resolve_error(rc)); print("\n"); return 2; }
    int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    if (fd < 0) { print("ping: socket: "); print(strerror(fd)); print("\n"); return 2; }
    set_timeout_ms(fd, 1000);
    struct sockaddr_in to = make_addr(ip, 0), from;

    print("PING "); print(host); print(" ("); print_ip(ip); print(") 56(84) bytes of data.\n");
    long sent = 0, recvd = 0, min = 1L << 62, max = 0, sum = 0, start = monotonic_us();
    for (long seq = 1; count <= 0 || seq <= count; seq++) {
        unsigned char pkt[64] = {8, 0, 0, 0, 0, 0, seq >> 8, seq};
        long t0 = monotonic_us();
        for (int i = 0; i < 8; i++) pkt[8 + i] = t0 >> (8 * i);
        for (int i = 16; i < 64; i++) pkt[i] = i;
        unsigned short c = cksum(pkt, 64);
        pkt[2] = c >> 8; pkt[3] = c;
        long r = sendto(fd, pkt, sizeof pkt, &to);
        if (r < 0) { print("ping: sendto: "); print(strerror(r)); print("\n"); return 2; }
        sent++;
        unsigned char reply[1500];
        for (;;) {
            long n = recvfrom(fd, reply, sizeof reply, &from);
            if (n < 0) { print("Request timeout for icmp_seq="); print_num(seq); print("\n"); break; }
            if (n < 8 || reply[0] != 0 || (reply[6] << 8 | reply[7]) != (seq & 0xffff)) continue;
            long rtt = monotonic_us() - t0;
            recvd++; sum += rtt;
            if (rtt < min) min = rtt;
            if (rtt > max) max = rtt;
            print_num(n); print(" bytes from "); print_ip(from.addr);
            print(": icmp_seq="); print_num(seq); print(" time="); print_ms(rtt); print(" ms\n");
            /* wait out the rest of the second */
            long left = 1000000 - (monotonic_us() - t0);
            if (left > 0 && seq != count) { struct timespec ts = {0, left * 1000}; nanosleep(&ts); }
            break;
        }
    }
    print("\n--- "); print(host); print(" ping statistics ---\n");
    print_num(sent); print(" packets transmitted, "); print_num(recvd); print(" received, ");
    print_num(sent ? (sent - recvd) * 100 / sent : 0); print("% packet loss, time ");
    print_num((monotonic_us() - start) / 1000); print("ms\n");
    if (recvd) {
        print("rtt min/avg/max = "); print_ms(min); print("/"); print_ms(sum / recvd); print("/"); print_ms(max); print(" ms\n");
    }
    return recvd ? 0 : 1;
}
