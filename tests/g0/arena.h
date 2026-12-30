/* Managed arena at a fixed address: libcuda's mmap of the uvm fd is steered to ARENA_BASE. */
#define _GNU_SOURCE
#include <cuda.h>
#include <dlfcn.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define ARENA_BASE 0x100000000000ull
#define ARENA_LEN (64ull << 30)
#define CK(x) do { CUresult r_ = (x); if (r_) { const char *n_ = "?"; cuGetErrorName(r_, &n_); \
    printf("FAIL %s:%d %s = %s\n", __FILE__, __LINE__, #x, n_); fflush(stdout); _exit(1); } } while (0)
#define REQ(c) do { if (!(c)) { printf("FAIL %s:%d %s errno=%d\n", __FILE__, __LINE__, #c, errno); fflush(stdout); _exit(1); } } while (0)

static int steer, steered, steer_log;

static void *steer_mmap(void *a, size_t l, int p, int f, int fd, off_t o)
{
    if (steer && steer_log)
        printf("  mmap(%p, %#zx, prot %d, flags %#x, fd %d, off %#llx)\n", a, l, p, f, fd, (unsigned long long)o);
    if (steer && l >= ARENA_LEN && !steered) {
        /* FIXED_NOREPLACE: fail loudly when the range is taken. */
        void *r = (void *)syscall(SYS_mmap, (void *)ARENA_BASE, l, p, (f & ~MAP_FIXED) | MAP_FIXED_NOREPLACE, fd,
                                  fd >= 0 ? (off_t)ARENA_BASE : o);
        if (r != MAP_FAILED) steered = 1;
        return r;
    }
    return (void *)syscall(SYS_mmap, a, l, p, f, fd, o);
}
void *mmap(void *a, size_t l, int p, int f, int fd, off_t o) { return steer_mmap(a, l, p, f, fd, o); }
void *mmap64(void *a, size_t l, int p, int f, int fd, off_t o) { return steer_mmap(a, l, p, f, fd, o); }

static CUdeviceptr arena_new(void)
{
    CUdeviceptr p = 0;
    steer = 1;
    CK(cuMemAllocManaged(&p, ARENA_LEN, CU_MEM_ATTACH_GLOBAL));
    steer = 0;
    return p;
}

static size_t vram_used(void)
{
    size_t f, t;
    CK(cuMemGetInfo(&f, &t));
    return (t - f) >> 20;
}

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec * 1e-9; }
