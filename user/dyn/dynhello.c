/* A dynamically linked (PIE) program using musl's libc.so and libdemo.so. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <elf.h>
#include <link.h>
#include <sys/auxv.h>

extern int demo_counter;
int demo_ctor_ran(void);
int demo_tls_bump(void);
const char *demo_greeting(const char *);
int demo_apply(int (*)(int), int);
void *demo_alloc_and_fill(size_t);

static int twice(int x) { return 2 * x; }

static int count_libs(struct dl_phdr_info *info, size_t size, void *data) {
    (void)size;
    if (info->dlpi_name && strstr(info->dlpi_name, "libdemo.so")) ++*(int *)data;
    return 0;
}

int main(int argc, char **argv) {
    printf("%s\n", demo_greeting("rust-os"));
    printf("ctor=%d counter=%d\n", demo_ctor_ran(), demo_counter);
    int a = demo_tls_bump(), b = demo_tls_bump();
    printf("tls=%d,%d\n", a, b);
    printf("apply=%d\n", demo_apply(twice, 20));
    char *p = demo_alloc_and_fill(5);
    printf("alloc=%.5s\n", p);
    free(p);
    int found = 0;
    dl_iterate_phdr(count_libs, &found);
    printf("phdr_libdemo=%d\n", found);
    printf("pie=%d at_base=%d execfn=%s\n", (unsigned long)main > 0x100000000UL,
           getauxval(AT_BASE) != 0, (char *)getauxval(AT_EXECFN));
    printf("argc=%d argv0=%s\n", argc, argv[0]);
    return 0;
}
