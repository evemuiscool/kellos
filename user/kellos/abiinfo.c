/* kellos_abi_info, the first Kellos-only system call (number 1024, docs/abi.md), from C.
 * Built by tools/build-dynamic.sh three ways (tests/kellos_libc.rs, tests/abi.rs):
 *
 *   kabiinfo, kabiinfo-static   with kellos-gcc: a Kellos program, calling the Kellos
 *                               libc's kellos_abi_info() from <kellos/abi.h>
 *   labiinfo                    with musl-gcc: a Linux program, making system call 1024
 *                               itself (musl knows no such call); the Linux personality
 *                               has no 1024, so it must get ENOSYS
 *
 *   abiinfo [short]             "short": ask for 8 bytes only (size + abi_version) */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>
#ifdef __KELLOS_SYSCALL_ABI /* the Kellos libc's <bits/syscall.h> */
#include <kellos/abi.h>
#else
#include <stdint.h>
struct kellos_abi_info {
	uint32_t size, abi_version, abi_min, abi_max, personality, cpus;
	uint64_t features;
	char release[32], build_id[64];
};
static int kellos_abi_info(struct kellos_abi_info *buf, size_t len)
{
	return syscall(1024, buf, len);
}
#endif

int main(int argc, char **argv)
{
	const char *self = strrchr(argv[0], '/') ? strrchr(argv[0], '/') + 1 : argv[0];
	struct kellos_abi_info info;
	memset(&info, 0xa5, sizeof info);
	size_t len = argc > 1 && !strcmp(argv[1], "short") ? 8 : sizeof info;
	int r = kellos_abi_info(&info, len);
	if (r < 0) {
		printf("%s kellos_abi_info: -1 errno=%d (%s)\n", self, errno, errno == ENOSYS ? "ENOSYS" : strerror(errno));
		return 2;
	}
	printf("%s kellos_abi_info: %d bytes, size=%u abi_version=%u\n", self, r, info.size, info.abi_version);
	if (len == 8) {
		/* Nothing past the 8 bytes asked for was written. */
		printf("%s short ok=%d\n", self, r == 8 && info.abi_min == 0xa5a5a5a5u);
		return 0;
	}
	printf("%s abi versions %u..%u personality=%s cpus=%u\n", self, info.abi_min, info.abi_max,
	       info.personality == 1 ? "kellos" : info.personality == 0 ? "linux" : "?", info.cpus);
	printf("%s features=%#llx%s%s%s%s%s%s\n", self, (unsigned long long)info.features,
	       info.features & 1 ? " linux-abi" : "", info.features & 2 ? " framebuffer" : "",
	       info.features & 4 ? " nvidia-gpu" : "", info.features & 8 ? " iommu" : "",
	       info.features & 16 ? " sound" : "", info.features & 32 ? " swap" : "");
	printf("%s release=%s build=%s\n", self, info.release, info.build_id);
	/* Bad arguments: too short a buffer, a bad pointer. */
	int e1 = kellos_abi_info(&info, 4) < 0 ? errno : 0;
	int e2 = kellos_abi_info((void *)8, sizeof info) < 0 ? errno : 0;
	printf("%s errors: len4=%s badptr=%s\n", self, e1 == EINVAL ? "EINVAL" : "?", e2 == EFAULT ? "EFAULT" : "?");
	return 0;
}
