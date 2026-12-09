/* printf-family formatting: C99 conversions d i u o x X c s p %, flags - + space # 0,
 * width and precision (numbers or *), lengths hh h l ll z t j L q. %n is refused. */
#include <rustos/kernel.h>

struct out { char *buf; size_t size, len; };

static void put(struct out *o, char c) {
    if (o->len + 1 < o->size) o->buf[o->len] = c;
    o->len++;
}

static void pad(struct out *o, char c, int n) { while (n-- > 0) put(o, c); }

enum { F_LEFT = 1, F_PLUS = 2, F_SPACE = 4, F_ALT = 8, F_ZERO = 16, F_UPPER = 32 };

static void number(struct out *o, unsigned long long v, bool neg, unsigned base, int flags, int width, int prec) {
    const char *digits = (flags & F_UPPER) ? "0123456789ABCDEF" : "0123456789abcdef";
    char tmp[24];
    int n = 0;
    if (v == 0 && prec == 0) {
        /* "%.0d" of 0 prints nothing ("%#.0o" prints "0") */
    } else {
        do { tmp[n++] = digits[v % base]; v /= base; } while (v);
    }
    char sign = neg ? '-' : (flags & F_PLUS) ? '+' : (flags & F_SPACE) ? ' ' : 0;
    const char *prefix = "";
    if (flags & F_ALT) {
        if (base == 16 && n && !(n == 1 && tmp[0] == '0')) prefix = (flags & F_UPPER) ? "0X" : "0x";
        else if (base == 8 && (n == 0 || tmp[n - 1] != '0') && prec <= n) prefix = "0";
    }
    int digits_n = prec > n ? prec : n;
    int plen = (int)strlen(prefix) + (sign ? 1 : 0);
    int padn = width - digits_n - plen;
    bool zero = (flags & F_ZERO) && !(flags & F_LEFT) && prec < 0;
    if (!(flags & F_LEFT) && !zero) pad(o, ' ', padn);
    if (sign) put(o, sign);
    for (const char *p = prefix; *p; p++) put(o, *p);
    if (zero) pad(o, '0', padn);
    pad(o, '0', digits_n - n);
    while (n) put(o, tmp[--n]);
    if (flags & F_LEFT) pad(o, ' ', padn);
}

int vsnprintf(char *buf, size_t size, const char *fmt, va_list ap) {
    struct out o = { buf, size, 0 };
    va_list args;
    va_copy(args, ap);
    for (const char *f = fmt; *f; f++) {
        if (*f != '%') { put(&o, *f); continue; }
        const char *start = f;
        int flags = 0, width = -1, prec = -1;
        for (;;) {
            char c = *++f;
            if (c == '-') flags |= F_LEFT;
            else if (c == '+') flags |= F_PLUS;
            else if (c == ' ') flags |= F_SPACE;
            else if (c == '#') flags |= F_ALT;
            else if (c == '0') flags |= F_ZERO;
            else break;
        }
        if (*f == '*') {
            width = va_arg(args, int);
            if (width < 0) { flags |= F_LEFT; width = -width; }
            f++;
        } else if (*f >= '0' && *f <= '9') {
            width = 0;
            while (*f >= '0' && *f <= '9') width = width * 10 + (*f++ - '0');
        }
        if (*f == '.') {
            f++;
            if (*f == '*') { prec = va_arg(args, int); f++; if (prec < 0) prec = -1; }
            else { prec = 0; while (*f >= '0' && *f <= '9') prec = prec * 10 + (*f++ - '0'); }
        }
        int len = 0; /* -2 hh, -1 h, 0 int, 1 long, 2 long long, 3 size_t/ptrdiff_t/intmax_t */
        for (;; f++) {
            if (*f == 'h') len = len == -1 ? -2 : -1;
            else if (*f == 'l') len = len == 1 ? 2 : 1;
            else if (*f == 'L' || *f == 'q') len = 2;
            else if (*f == 'z' || *f == 't' || *f == 'j') len = 3;
            else break;
        }
        char conv = *f;
        unsigned long long u;
        long long s;
        switch (conv) {
        case 'd': case 'i':
            if (len >= 2) s = va_arg(args, long long);
            else if (len == 1) s = va_arg(args, long);
            else s = va_arg(args, int);
            if (len == -1) s = (short)s;
            if (len == -2) s = (signed char)s;
            number(&o, s < 0 ? -(unsigned long long)s : (unsigned long long)s, s < 0, 10, flags, width, prec);
            break;
        case 'u': case 'o': case 'x': case 'X':
            if (len >= 2) u = va_arg(args, unsigned long long);
            else if (len == 1) u = va_arg(args, unsigned long);
            else u = va_arg(args, unsigned int);
            if (len == -1) u = (unsigned short)u;
            if (len == -2) u = (unsigned char)u;
            if (conv == 'X') flags |= F_UPPER;
            number(&o, u, false, conv == 'u' ? 10 : conv == 'o' ? 8 : 16, flags & ~(F_PLUS | F_SPACE), width, prec);
            break;
        case 'p': {
            void *p = va_arg(args, void *);
            if (!p) {
                const char *nil = "(null)";
                int n = 6;
                if (!(flags & F_LEFT)) pad(&o, ' ', width - n);
                while (*nil) put(&o, *nil++);
                if (flags & F_LEFT) pad(&o, ' ', width - n);
            } else {
                number(&o, (unsigned long)p, false, 16, (flags & F_LEFT) | F_ALT, width, prec);
            }
            break;
        }
        case 'c': {
            char c = (char)va_arg(args, int);
            if (!(flags & F_LEFT)) pad(&o, ' ', width - 1);
            put(&o, c);
            if (flags & F_LEFT) pad(&o, ' ', width - 1);
            break;
        }
        case 's': {
            const char *str = va_arg(args, const char *);
            if (!str) str = "(null)";
            int n = (int)(prec >= 0 ? strnlen(str, (size_t)prec) : strlen(str));
            if (!(flags & F_LEFT)) pad(&o, ' ', width - n);
            for (int i = 0; i < n; i++) put(&o, str[i]);
            if (flags & F_LEFT) pad(&o, ' ', width - n);
            break;
        }
        case '%':
            put(&o, '%');
            break;
        default:
            /* Unknown (or %n, or a trailing '%'): print the directive as written. */
            for (const char *p = start; p <= f && *p; p++) put(&o, *p);
            if (!*f) f--;
            break;
        }
    }
    va_end(args);
    if (size) buf[o.len < size ? o.len : size - 1] = 0;
    return (int)o.len;
}

int snprintf(char *buf, size_t size, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, size, fmt, ap);
    va_end(ap);
    return n;
}

int vscnprintf(char *buf, size_t size, const char *fmt, va_list ap) {
    int n = vsnprintf(buf, size, fmt, ap);
    if (size == 0) return 0;
    return (size_t)n < size ? n : (int)(size - 1);
}

int scnprintf(char *buf, size_t size, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vscnprintf(buf, size, fmt, ap);
    va_end(ap);
    return n;
}

int sprintf(char *buf, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, INT_MAX, fmt, ap);
    va_end(ap);
    return n;
}

char *kvasprintf(gfp_t flags, const char *fmt, va_list ap) {
    va_list ap2;
    va_copy(ap2, ap);
    int n = vsnprintf(NULL, 0, fmt, ap2);
    va_end(ap2);
    char *s = kmalloc((size_t)n + 1, flags);
    if (s) vsnprintf(s, (size_t)n + 1, fmt, ap);
    return s;
}

char *kasprintf(gfp_t flags, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    char *s = kvasprintf(flags, fmt, ap);
    va_end(ap);
    return s;
}
