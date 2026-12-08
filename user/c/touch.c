#include "sys.h"
int main(int argc, char **argv) {
    int rc = 0;
    for (int i = 1; i < argc; i++) {
        int fd = open(argv[i], O_WRONLY | O_CREAT, 0644);
        if (fd < 0) { print("touch: "); print(argv[i]); print(": "); print(strerror(fd)); print("\n"); rc = 1; }
        else close(fd);
    }
    return rc;
}
