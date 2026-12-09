/* A glibc program (built by the host's gcc, PIE, dynamically linked) for
 * tests/dynlink.rs: libc and libm through glibc's ld.so, dlopen, TLS, the aux vector. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <gnu/libc-version.h>
#include <link.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <time.h>
#include <unistd.h>

static __thread int tls = 5;

static int cmp(const void *a, const void *b) { return *(const int *)a - *(const int *)b; }

static int libs(struct dl_phdr_info *info, size_t size, void *data) {
    (void)size;
    if (strstr(info->dlpi_name, "libm.so.6")) ++*(int *)data;
    return 0;
}

int main(int argc, char **argv) {
    printf("glibc %s hello, argc=%d\n", gnu_get_libc_version(), argc);
    volatile double x = 2.0;
    printf("sqrt=%.4f\n", sqrt(x));
    void *h = dlopen("libm.so.6", RTLD_NOW);
    double (*cosp)(double) = h ? (double (*)(double))dlsym(h, "cos") : NULL;
    printf("dlopen cos(0)=%.1f\n", cosp ? cosp(0.0) : -1.0);
    printf("dlerror=%s\n", dlopen("libnothere.so.9", RTLD_NOW) ? "none" : "set");
    int v[] = {5, 3, 9, 1};
    qsort(v, 4, sizeof v[0], cmp);
    printf("sorted=%d%d%d%d\n", v[0], v[1], v[2], v[3]);
    printf("tls=%d\n", ++tls);
    int n = 0;
    dl_iterate_phdr(libs, &n);
    printf("libm_loaded=%d\n", n);
    printf("at_base=%d execfn=%s\n", getauxval(AT_BASE) != 0, (char *)getauxval(AT_EXECFN));
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    char *s = strdup("heap ok");
    printf("%s pid_ok=%d\n", s, getpid() > 0);
    free(s);
    return 0;
}
