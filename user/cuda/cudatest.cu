/* A first CUDA program for rust-os, built by tools/install-cuda.sh with NVIDIA's nvcc
 * (SASS for sm_75, the RTX 2080 Ti, so libcuda needs no JIT; cudart linked statically)
 * and run against NVIDIA's libcuda on our nvidia + nvidia-uvm. Each stage prints a
 * line before it starts, so the last line shows how far it got:
 *
 *   1. cuInit / device query                     (RM: /dev/nvidiactl, /dev/nvidia0)
 *   2. cudaMalloc + copies + a kernel            (channels, GPFIFO, semaphores)
 *   3. cudaMallocManaged: CPU writes, GPU kernel (UVM: GPU faults on managed memory),
 *      CPU reads back                            (UVM: CPU faults migrate it back)
 *
 * Every line also goes to /dev/kmsg (when there is one), so on bare metal it lands in
 * the kernel log on the USB stick.
 *
 * Exit 0 = all good; "cudatest: ok" last. */
#include <cstdarg>
#include <cstdio>
#include <fcntl.h>
#include <unistd.h>
#include <cuda_runtime.h>

static int kmsg = -1;
/* printf, to stdout and as one record to /dev/kmsg. */
__attribute__((format(printf, 1, 2))) static void say(const char *fmt, ...) {
    char buf[512];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    if (n < 0) return;
    if (n >= (int)sizeof buf) n = sizeof buf - 1;
    fwrite(buf, 1, n, stdout);
    if (kmsg >= 0) { ssize_t w = write(kmsg, buf, n); (void)w; }
}
#define printf say

#define CK(x) do { cudaError_t e_ = (x); if (e_ != cudaSuccess) { \
    printf("cudatest: FAIL %s: %s (%d)\n", #x, cudaGetErrorString(e_), (int)e_); return 1; } } while (0)

__global__ void add(const float *a, const float *b, float *c, int n) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < n) c[i] = a[i] + b[i];
}

__global__ void scale(float *x, float k, int n) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < n) x[i] = x[i] * k + (float)i;
}

static int check(const float *c, int n, float (*want)(int), const char *what) {
    int bad = 0;
    for (int i = 0; i < n; i++) if (c[i] != want(i)) { if (bad < 4) printf("cudatest: %s[%d] = %f, want %f\n", what, i, c[i], want(i)); bad++; }
    if (bad) printf("cudatest: FAIL %s: %d wrong\n", what, bad);
    return bad;
}
static float want_add(int i) { return (float)i + 2.0f * i; }
static float want_scale(int i) { return 1.5f * 3.0f + (float)i; }

int main() {
    setvbuf(stdout, NULL, _IONBF, 0);
    kmsg = open("/dev/kmsg", O_WRONLY | O_CLOEXEC);
    printf("cudatest: 1. cuInit + device query\n");
    int drv = 0, rt = 0, count = 0;
    CK(cudaDriverGetVersion(&drv));
    CK(cudaRuntimeGetVersion(&rt));
    printf("cudatest: driver API %d, runtime %d\n", drv, rt);
    CK(cudaGetDeviceCount(&count));
    cudaDeviceProp p;
    CK(cudaGetDeviceProperties(&p, 0));
    printf("cudatest: %d device(s); 0: %s, sm_%d%d, %zu MiB, %d SMs, managed memory %s\n", count, p.name, p.major,
           p.minor, p.totalGlobalMem >> 20, p.multiProcessorCount, p.managedMemory ? "yes" : "no");
    CK(cudaSetDevice(0));
    CK(cudaFree(0)); /* creates the context */
    printf("cudatest: context created\n");

    const int n = 1 << 20;
    const size_t bytes = n * sizeof(float);
    printf("cudatest: 2. device memory, copies, a kernel\n");
    {
        float *ha = (float *)malloc(bytes), *hb = (float *)malloc(bytes), *hc = (float *)malloc(bytes);
        for (int i = 0; i < n; i++) { ha[i] = (float)i; hb[i] = 2.0f * i; hc[i] = -1; }
        float *a, *b, *c;
        CK(cudaMalloc(&a, bytes));
        CK(cudaMalloc(&b, bytes));
        CK(cudaMalloc(&c, bytes));
        CK(cudaMemcpy(a, ha, bytes, cudaMemcpyHostToDevice));
        CK(cudaMemcpy(b, hb, bytes, cudaMemcpyHostToDevice));
        add<<<(n + 255) / 256, 256>>>(a, b, c, n);
        CK(cudaGetLastError());
        CK(cudaDeviceSynchronize());
        CK(cudaMemcpy(hc, c, bytes, cudaMemcpyDeviceToHost));
        if (check(hc, n, want_add, "vector add")) return 1;
        printf("cudatest: vector add of %d floats ok\n", n);
        CK(cudaFree(a)); CK(cudaFree(b)); CK(cudaFree(c));
        free(ha); free(hb); free(hc);
    }

    printf("cudatest: 3. managed memory (GPU faults)\n");
    {
        float *m;
        CK(cudaMallocManaged(&m, bytes));
        for (int i = 0; i < n; i++) m[i] = 3.0f;            /* CPU first touch */
        scale<<<(n + 255) / 256, 256>>>(m, 1.5f, n);        /* GPU faults it over */
        CK(cudaGetLastError());
        CK(cudaDeviceSynchronize());
        if (check(m, n, want_scale, "managed scale")) return 1; /* CPU faults it back */
        printf("cudatest: managed memory round trip of %d floats ok\n", n);
        CK(cudaFree(m));
    }

    printf("cudatest: ok\n");
    return 0;
}
