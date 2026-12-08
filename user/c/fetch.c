/* fetch http://host[:port]/path [outfile] : HTTP/1.0 GET over TCP.
 * Without outfile the whole response (headers + body) goes to stdout;
 * with one, the body is saved to the file. */
#include "net.h"

int main(int argc, char **argv) {
    if (argc < 2 || argc > 3) { print("usage: fetch http://host[:port]/path [outfile]\n"); return 2; }
    const char *url = argv[1];
    if (url[0] == 'h' && url[1] == 't' && url[2] == 't' && url[3] == 'p' && url[4] == ':' && url[5] == '/' && url[6] == '/') url += 7;
    else if (has_char(url, ':') && url[0] == 'h') { print("fetch: only http:// is supported (no TLS)\n"); return 2; }
    static char host[256], path[1024], req[1500];
    int i = 0, port = 80;
    while (*url && *url != '/' && *url != ':' && i < 255) host[i++] = *url++;
    host[i] = 0;
    if (*url == ':') { url++; port = 0; while (*url >= '0' && *url <= '9') port = port * 10 + (*url++ - '0'); }
    strcpy(path, *url ? url : "/");

    unsigned char ip[4];
    int rc = resolve(host, ip);
    if (rc < 0) { print("fetch: "); print(host); print(": "); print(resolve_error(rc)); print("\n"); return 1; }
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) { print("fetch: socket: "); print(strerror(fd)); print("\n"); return 1; }
    struct sockaddr_in a = make_addr(ip, port);
    long t0 = monotonic_us();
    rc = connect(fd, &a);
    if (rc < 0) { print("fetch: connect: "); print(strerror(rc)); print("\n"); return 1; }

    req[0] = 0;
    strcat(req, "GET "); strcat(req, path); strcat(req, " HTTP/1.0\r\nHost: "); strcat(req, host);
    strcat(req, "\r\nUser-Agent: rust-os-fetch/0.1\r\nAccept: */*\r\nConnection: close\r\n\r\n");
    write(fd, req, strlen(req));

    int out = 1;
    if (argc == 3) {
        out = open(argv[2], O_WRONLY | O_CREAT | O_TRUNC, 0644);
        if (out < 0) { print("fetch: "); print(argv[2]); print(": "); print(strerror(out)); print("\n"); return 1; }
    }
    static char buf[4096];
    long n, total = 0, body = 0;
    int in_body = argc != 3, state = 0; /* state counts matched chars of "\r\n\r\n" */
    while ((n = read(fd, buf, sizeof buf)) > 0) {
        total += n;
        long k = 0;
        if (!in_body) {
            while (k < n && state < 4) {
                char c = buf[k++];
                state = (c == "\r\n\r\n"[state]) ? state + 1 : (c == '\r' ? 1 : 0);
            }
            if (state == 4) in_body = 1;
        }
        if (in_body && k < n) { write(out, buf + k, n - k); body += n - k; }
    }
    if (n < 0) { print("fetch: read: "); print(strerror(n)); print("\n"); }
    close(fd);
    if (argc == 3) {
        close(out);
        print("saved "); print_num(body); print(" bytes to "); print(argv[2]);
        print(" ("); print_num(total); print(" bytes received in "); print_num((monotonic_us() - t0) / 1000); print(" ms)\n");
    }
    return n < 0;
}
