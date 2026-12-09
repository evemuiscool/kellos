/* dlopen/dlsym/dlclose and dlerror, with musl's dynamic linker. */
#include <stdio.h>
#include <dlfcn.h>

int host_value(void) { return 3; }

int main(void) {
    void *h = dlopen("plugin.so", RTLD_NOW);
    if (!h) { printf("dlopen failed: %s\n", dlerror()); return 1; }
    int *loaded = dlsym(h, "plugin_loaded");
    int (*compute)(int) = (int (*)(int))dlsym(h, "plugin_compute");
    if (!loaded || !compute) { printf("dlsym failed: %s\n", dlerror()); return 1; }
    printf("plugin_loaded=%d\n", *loaded);
    int a = compute(10), b = compute(10);
    printf("compute=%d,%d\n", a, b);
    printf("missing=%s\n", dlsym(h, "no_such_symbol") ? "found?!" : "null");
    void *bad = dlopen("libnothere.so", RTLD_NOW);
    printf("nothere=%s\n", bad ? "loaded?!" : "null");
    dlclose(h);
    printf("dltest done\n");
    return 0;
}
