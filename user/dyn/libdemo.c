/* libdemo.so: a shared library linked into dynhello at build time. Exercises the
 * dynamic linker: exported functions and data (the program's copy relocation of
 * demo_counter), a constructor/destructor, thread-local storage in a shared object
 * (__tls_get_addr), calls back into libc, and a function pointer passed across. */
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

int demo_counter = 40;
static __thread int tls_calls = 100;
static int ctor_ran;

__attribute__((constructor)) static void demo_init(void) { ctor_ran = 1; demo_counter++; }
__attribute__((destructor)) static void demo_fini(void) { printf("libdemo: destructor ran\n"); fflush(stdout); }

int demo_ctor_ran(void) { return ctor_ran; }
int demo_tls_bump(void) { return ++tls_calls; }

const char *demo_greeting(const char *who) {
    static char buf[64];
    snprintf(buf, sizeof buf, "hello, %s, from libdemo.so", who);
    return buf;
}

int demo_apply(int (*f)(int), int x) { return f(x) + (int)strlen("abc"); }

void *demo_alloc_and_fill(size_t n) {
    char *p = malloc(n);
    if (p) memset(p, 'z', n);
    return p;
}
