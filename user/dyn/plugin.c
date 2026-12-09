/* plugin.so: loaded at run time by dltest with dlopen. Uses dynamic TLS (a module
 * loaded after startup), calls a function exported by the main program (-rdynamic),
 * and has a constructor and destructor. */
#include <stdio.h>

int host_value(void); /* from dltest */
static __thread int tls = 7;
int plugin_loaded;

__attribute__((constructor)) static void init(void) { plugin_loaded = 1; }
__attribute__((destructor)) static void fini(void) { printf("plugin: destructor ran\n"); fflush(stdout); }

int plugin_compute(int x) { return x * host_value() + tls++; }
