/* kplugin.so: a shared library built against the Kellos libc (tools/build-dynamic.sh),
 * loaded with dlopen by kclibtest. Has dynamic TLS and a constructor. */
#include <sys/syscall.h>

static __thread int tls = 7;
static int ready;

__attribute__((constructor)) static void init(void) { ready = 1; }

int kplugin_compute(int x) { return ready ? x * 2 + tls++ : -1; }

/* Which C library's headers it was compiled with. */
const char *kplugin_libc(void) {
#ifdef __KELLOS_SYSCALL_ABI
    return "kellos libc";
#else
    return "another libc";
#endif
}
