/* G0.3: cuBLAS on the managed arena against plain device memory. Same buffers, same process. */
#include "arena.h"
#include <cublas_v2.h>
#define BL(x) do { cublasStatus_t s_ = (x); if (s_) { printf("FAIL %s = %d\n", #x, s_); _exit(1); } } while (0)
#define N 8192
#define V (256u << 20)
static cublasHandle_t h;
static int cmp(const void *a, const void *b) { double x = *(double *)a - *(double *)b; return (x > 0) - (x < 0); }
static double med(CUdeviceptr p, int gemm)
{
    float one = 1, z = 0; double t[15];
    float *a = (float *)p, *b = a + (size_t)N * N, *c = b + (size_t)N * N;
    for (int i = -3; i < 15; i++) { /* three warm-up rounds fault everything in */
        double s = now();
        if (gemm) for (int k = 0; k < 3; k++) BL(cublasSgemm(h, CUBLAS_OP_N, CUBLAS_OP_N, N, N, N, &one, a, N, b, N, &z, c, N));
        else for (int k = 0; k < 10; k++) BL(cublasSaxpy(h, V, &one, (float *)p, 1, (float *)p + V, 1));
        CK(cuCtxSynchronize());
        if (i >= 0) t[i] = now() - s;
    }
    qsort(t, 15, sizeof *t, cmp); return t[7];
}
int main(void)
{
    CUdevice d; CUcontext c; CUdeviceptr dev, ar; size_t sz = 2ull * V * 4;
    CK(cuInit(0)); CK(cuDeviceGet(&d, 0)); CK(cuCtxCreate(&c, 0, d)); BL(cublasCreate(&h));
    ar = arena_new(); REQ(ar == ARENA_BASE); CK(cuMemAdvise(ar, ARENA_LEN, CU_MEM_ADVISE_SET_PREFERRED_LOCATION, d));
    CK(cuMemAlloc(&dev, sz));
    CK(cuMemsetD32(dev, 0x3f000000, sz / 4)); CK(cuMemsetD32(ar, 0x3f000000, sz / 4));
    double g[2][2];
    for (int r = 0; r < 2; r++) { /* device, arena, device, arena: shows drift */
        g[0][0] = med(dev, 1); g[1][0] = med(ar, 1); g[0][1] = med(dev, 0); g[1][1] = med(ar, 0);
        printf("round %d SGEMM %d: device %.0f, arena %.0f GFLOP/s (%+.1f%%)\n", r, N, 6.0 * N * N * N / g[0][0] / 1e9,
               6.0 * N * N * N / g[1][0] / 1e9, 100 * (g[0][0] / g[1][0] - 1));
        printf("round %d SAXPY: device %.1f, arena %.1f GB/s (%+.1f%%)\n", r, 120.0 * V / g[0][1] / 1e9,
               120.0 * V / g[1][1] / 1e9, 100 * (g[0][1] / g[1][1] - 1));
    }
    return 0;
}
