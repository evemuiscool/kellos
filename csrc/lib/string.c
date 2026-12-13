/* String functions (memcpy/memmove/memset/memcmp are Rust's compiler_builtins). */
#include <kellos/kernel.h>

void *memchr(const void *s, int c, size_t n) {
    const unsigned char *p = s;
    for (; n; n--, p++) if (*p == (unsigned char)c) return (void *)p;
    return NULL;
}

void *memscan(void *s, int c, size_t n) {
    unsigned char *p = s;
    while (n && *p != (unsigned char)c) p++, n--;
    return p;
}

size_t strlen(const char *s) { const char *p = s; while (*p) p++; return (size_t)(p - s); }
size_t strnlen(const char *s, size_t max) { size_t n = 0; while (n < max && s[n]) n++; return n; }

int strcmp(const char *a, const char *b) {
    while (*a && *a == *b) a++, b++;
    return (unsigned char)*a - (unsigned char)*b;
}

int strncmp(const char *a, const char *b, size_t n) {
    for (; n; n--, a++, b++) {
        if (*a != *b) return (unsigned char)*a - (unsigned char)*b;
        if (!*a) return 0;
    }
    return 0;
}

static int lower(int c) { return c >= 'A' && c <= 'Z' ? c + 32 : c; }

int strncasecmp(const char *a, const char *b, size_t n) {
    for (; n; n--, a++, b++) {
        int x = lower((unsigned char)*a), y = lower((unsigned char)*b);
        if (x != y) return x - y;
        if (!x) return 0;
    }
    return 0;
}

int strcasecmp(const char *a, const char *b) { return strncasecmp(a, b, SIZE_MAX); }

char *strcpy(char *dst, const char *src) { char *d = dst; while ((*d++ = *src++)); return dst; }

char *strncpy(char *dst, const char *src, size_t n) {
    size_t i = 0;
    for (; i < n && src[i]; i++) dst[i] = src[i];
    for (; i < n; i++) dst[i] = 0;
    return dst;
}

size_t strlcpy(char *dst, const char *src, size_t size) {
    size_t len = strlen(src);
    if (size) {
        size_t n = len < size - 1 ? len : size - 1;
        memcpy(dst, src, n);
        dst[n] = 0;
    }
    return len;
}

long strscpy(char *dst, const char *src, size_t size) {
    if (!size) return -E2BIG;
    size_t len = strnlen(src, size);
    if (len == size) {
        memcpy(dst, src, size - 1);
        dst[size - 1] = 0;
        return -E2BIG;
    }
    memcpy(dst, src, len + 1);
    return (long)len;
}

char *strcat(char *dst, const char *src) { strcpy(dst + strlen(dst), src); return dst; }

char *strncat(char *dst, const char *src, size_t n) {
    char *d = dst + strlen(dst);
    while (n-- && *src) *d++ = *src++;
    *d = 0;
    return dst;
}

size_t strlcat(char *dst, const char *src, size_t size) {
    size_t dl = strnlen(dst, size);
    if (dl == size) return size + strlen(src);
    return dl + strlcpy(dst + dl, src, size - dl);
}

char *strchr(const char *s, int c) {
    for (;; s++) {
        if (*s == (char)c) return (char *)s;
        if (!*s) return NULL;
    }
}

char *strrchr(const char *s, int c) {
    const char *last = NULL;
    for (;; s++) {
        if (*s == (char)c) last = s;
        if (!*s) return (char *)last;
    }
}

char *strnchr(const char *s, size_t n, int c) {
    for (; n && *s; n--, s++) if (*s == (char)c) return (char *)s;
    return NULL;
}

char *strstr(const char *h, const char *n) {
    size_t nl = strlen(n);
    if (!nl) return (char *)h;
    for (; *h; h++) if (*h == *n && !strncmp(h, n, nl)) return (char *)h;
    return NULL;
}

size_t strspn(const char *s, const char *accept) {
    size_t n = 0;
    while (s[n] && strchr(accept, s[n])) n++;
    return n;
}

size_t strcspn(const char *s, const char *reject) {
    size_t n = 0;
    while (s[n] && !strchr(reject, s[n])) n++;
    return n;
}

char *strpbrk(const char *s, const char *accept) {
    s += strcspn(s, accept);
    return *s ? (char *)s : NULL;
}

char *strsep(char **sp, const char *delim) {
    char *s = *sp;
    if (!s) return NULL;
    char *e = s + strcspn(s, delim);
    if (*e) { *e = 0; *sp = e + 1; } else *sp = NULL;
    return s;
}

/* ---------------- number parsing ---------------- */

static unsigned int guess_base(const char **sp, unsigned int base) {
    const char *s = *sp;
    if (base == 0) {
        if (s[0] == '0' && lower(s[1]) == 'x') base = 16;
        else if (s[0] == '0') base = 8;
        else base = 10;
    }
    if (base == 16 && s[0] == '0' && lower(s[1]) == 'x') s += 2;
    *sp = s;
    return base;
}

static int digit(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    c = (char)lower(c);
    if (c >= 'a' && c <= 'z') return c - 'a' + 10;
    return 99;
}

/* Parse digits; *overflow set if the value didn't fit. */
static unsigned long long parse(const char *s, char **end, unsigned int base, bool *overflow, bool *any) {
    base = guess_base(&s, base);
    unsigned long long v = 0;
    *overflow = *any = false;
    for (int d; (d = digit(*s)) < (int)base; s++) {
        if (__builtin_mul_overflow(v, base, &v) || __builtin_add_overflow(v, (unsigned)d, &v)) *overflow = true;
        *any = true;
    }
    if (end) *end = (char *)s;
    return v;
}

unsigned long long simple_strtoull(const char *s, char **end, unsigned int base) {
    bool o, a;
    return parse(s, end, base, &o, &a);
}
unsigned long simple_strtoul(const char *s, char **end, unsigned int base) { return simple_strtoull(s, end, base); }
long simple_strtol(const char *s, char **end, unsigned int base) {
    if (*s == '-') return -(long)simple_strtoull(s + 1, end, base);
    return (long)simple_strtoull(s + (*s == '+'), end, base);
}

static int kstrtoull_(const char *s, unsigned int base, unsigned long long *res) {
    bool o, any;
    char *end;
    if (*s == '+') s++;
    unsigned long long v = parse(s, &end, base, &o, &any);
    if (!any) return -EINVAL;
    if (*end == '\n') end++;
    if (*end) return -EINVAL;
    if (o) return -ERANGE;
    *res = v;
    return 0;
}

int kstrtoul(const char *s, unsigned int base, unsigned long *res) {
    unsigned long long v;
    int e = kstrtoull_(s, base, &v);
    if (!e) *res = v;
    return e;
}

int kstrtol(const char *s, unsigned int base, long *res) {
    unsigned long long v;
    bool neg = *s == '-';
    int e = kstrtoull_(s + neg, base, &v);
    if (e) return e;
    if (neg ? v > (unsigned long long)LONG_MAX + 1 : v > LONG_MAX) return -ERANGE;
    *res = neg ? (long)(0 - v) : (long)v;
    return 0;
}

int kstrtouint(const char *s, unsigned int base, unsigned int *res) {
    unsigned long v;
    int e = kstrtoul(s, base, &v);
    if (e) return e;
    if (v > UINT_MAX) return -ERANGE;
    *res = (unsigned int)v;
    return 0;
}

int kstrtoint(const char *s, unsigned int base, int *res) {
    long v;
    int e = kstrtol(s, base, &v);
    if (e) return e;
    if (v > INT_MAX || v < INT_MIN) return -ERANGE;
    *res = (int)v;
    return 0;
}
