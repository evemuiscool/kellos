/* Fork 5 CPU-bound children; they run concurrently thanks to preemption.
 * Each exits with its index; the parent checks the statuses add up. */
#include "sys.h"

int main(void) {
    int n = 5;
    for (int i = 1; i <= n; i++) {
        long pid = fork();
        if (pid < 0) { print("fork failed\n"); return 1; }
        if (pid == 0) {
            volatile unsigned long x = 0;
            for (unsigned long k = 0; k < 2000000UL * (unsigned long)(6 - i); k++) x += k;
            print("  child "); print_num(i); print(" (pid "); print_num(getpid());
            print(", parent "); print_num(getppid()); print(") finished\n");
            exit(i);
        }
    }
    int sum = 0, st;
    for (int i = 0; i < n; i++) {
        long pid = wait4(-1, &st, 0, 0);
        if (pid < 0) { print("wait4 failed\n"); return 1; }
        sum += WEXITSTATUS(st);
    }
    if (wait4(-1, &st, 0, 0) >= 0) { print("expected ECHILD\n"); return 1; }
    print(sum == 15 ? "all 5 children reaped, exit codes sum to 15\n" : "MISMATCH\n");
    return sum == 15 ? 0 : 1;
}
