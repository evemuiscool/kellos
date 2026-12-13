/* ABI personality of a dynamically linked program (tests/abi.rs). Built twice by
 * tools/build-dynamic.sh: dynabi (unbranded) and kdynabi (with user/kellos/note.S in
 * the main executable; the dynamic linker and libraries stay unbranded). Prints its
 * personality from /proc/self/status, calls into libdemo.so, and forks a child that
 * reports its own. */
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/wait.h>

const char *demo_greeting(const char *);

static void report(const char *who) {
    char line[256], abi[64] = "<none>";
    FILE *f = fopen("/proc/self/status", "r");
    if (f) {
        while (fgets(line, sizeof line, f))
            if (sscanf(line, "Abi: %63s", abi) == 1) break;
        fclose(f);
    }
    printf("dyn %s abi=%s\n", who, abi);
    fflush(stdout);
}

int main(void) {
    report("self");
    printf("%s\n", demo_greeting("dynabi"));
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) { report("child"); _exit(0); }
    int st;
    if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st)) { printf("child failed\n"); return 1; }
    printf("dyn done\n");
    return 0;
}
