/* G1: copy-on-write sharing of managed VRAM between processes.
 *
 * Every test runs in its own process, which has no CUDA of its own (just like
 * gpud). It forks CUDA workers and tells them which function to run next. All
 * workers have the arena at the same address. After each test nothing may be
 * left pinned on the GPU.
 *
 * ./g1 [test...]   all tests by default, except those which have to be named */
#include "../g0/arena.h"
#include <fcntl.h>
#include <signal.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include "nvtypes.h"
#include "nvstatus.h"
#include "uvm_linux_ioctl.h"
#include "uvm_test_ioctl.h"
#include "uvm_cow.h"

typedef uint64_t u64;

#define MB2 (2ull << 20)
#define A(block) (ARENA_BASE + (u64)(block) * MB2)
#define RAW 0x300000000000ull /* managed memory mapped without libcuda */
#define EQ(x, y) do { long long x_ = (x), y_ = (y); if (x_ != y_) { \
    printf("FAIL %s:%d %s = %lld, expected %s = %lld\n", __FILE__, __LINE__, #x, x_, #y, y_); \
    fflush(stdout); _exit(1); } } while (0)

static const NvProcessorUuid cpu = { { 0xa6, 0x5e, 0x0f, 0x4e, 0xd7, 0xd4, 0x7b, 0xa2,
                                       0x50, 0x47, 0x41, 0x2c, 0x14, 0x2a, 0x77, 0x73 } };
static NvProcessorUuid gpu;
static int uvmfd = -1; /* VA space of this process */

/* ---- ioctls ---- */

#define UVM(fd, cmd, p) ({ REQ(ioctl(fd, cmd, p) == 0); (p)->rmStatus; })

static NV_STATUS try_clone(int dst, u64 da, int src, u64 sa, u64 len, const NvProcessorUuid *uuid, u64 *shared)
{
    UVM_COW_CLONE_PARAMS p = { .srcUvmFd = src, .srcBase = sa, .dstBase = da, .length = len, .gpuUuid = *uuid };
    NV_STATUS st = UVM(dst, UVM_COW_CLONE, &p);
    *shared = p.sharedBytes;
    return st;
}

/* Returns the number of shared blocks */
static u64 clone_blocks(int dst, u64 da, int src, u64 sa, u64 blocks)
{
    u64 shared;
    EQ(try_clone(dst, da, src, sa, blocks * MB2, &gpu, &shared), NV_OK);
    return shared / MB2;
}

static UVM_COW_QUERY_PARAMS query(int fd, u64 base, u64 len, void *bitmap)
{
    UVM_COW_QUERY_PARAMS p = { .base = base, .length = len, .gpuUuid = gpu, .bitmap = (uintptr_t)bitmap };
    UVM(fd, UVM_COW_QUERY, &p);
    return p;
}

/* Bitmap of the shared blocks, at most 64 */
static u64 shared_mask(int fd, u64 base, u64 blocks)
{
    u64 bits = 0;
    UVM_COW_QUERY_PARAMS p = query(fd, base, blocks * MB2, &bits);
    EQ(p.rmStatus, NV_OK);
    EQ(p.sharedBytes, __builtin_popcountll(bits) * MB2);
    return bits;
}

static u64 breaks(int fd, u64 base) { return query(fd, base, MB2, NULL).breakCount; }
static u64 pinned(int fd, u64 base) { return query(fd, base, MB2, NULL).pinnedBytes / MB2; }

static u64 map_size; /* page size of the GPU mapping found by the last phys() */

/* Physical address of a page in VRAM, and how the GPU maps it (UVM_TEST_PTE_MAPPING_*, 0 if not) */
static u64 phys(int fd, u64 addr, int *mapping)
{
    static UVM_TEST_VA_RESIDENCY_INFO_PARAMS p;
    memset(&p, 0, sizeof(p));
    p.lookup_address = addr;
    EQ(UVM(fd, UVM_TEST_VA_RESIDENCY_INFO, &p), NV_OK);
    *mapping = map_size = 0;
    for (unsigned i = 0; i < p.mapped_on_count; i++)
        if (!memcmp(&p.mapped_on[i], &gpu, sizeof(gpu))) { *mapping = p.mapping_type[i]; map_size = p.page_size[i]; }
    for (unsigned i = 0; i < p.resident_on_count; i++)
        if (!memcmp(&p.resident_on[i], &gpu, sizeof(gpu))) return p.resident_physical_address[i];
    return -1;
}

static int same_page(int fd0, u64 a0, int fd1, u64 a1)
{
    int m0, m1;
    u64 p0 = phys(fd0, a0, &m0), p1 = phys(fd1, a1, &m1);
    REQ(p0 != (u64)-1 && p1 != (u64)-1);
    if (p0 != p1) return 0;
    REQ(m0 <= UVM_TEST_PTE_MAPPING_READ_ONLY && m1 <= UVM_TEST_PTE_MAPPING_READ_ONLY);
    return 1;
}

/* A VA space without a GPU VA space, as gpud has. RM lets a process register a
 * GPU only while it holds the device node open: main() does. */
static int raw_open(void)
{
    int fd = open("/dev/nvidia-uvm", O_RDWR | O_CLOEXEC);
    /* CUDA brings the GPU up without HMM, and UVM refuses to register it with HMM after that */
    UVM_INITIALIZE_PARAMS in = { .flags = UVM_INIT_FLAGS_DISABLE_HMM };
    UVM_REGISTER_GPU_PARAMS reg = { .gpu_uuid = gpu, .rmCtrlFd = -1 };
    REQ(fd >= 0);
    EQ(UVM(fd, UVM_INITIALIZE, &in), NV_OK);
    EQ(UVM(fd, UVM_REGISTER_GPU, &reg), NV_OK);
    return fd;
}

/* ---- functions for any process with uvmfd: int64_t f(a, b, c) ---- */

/* Word i of the block number n of a region is i * K + seed + n */
#define PAT(i, seed) ((uint32_t)((i) % (MB2 / 4)) * 2654435761u + (uint32_t)(seed) + (uint32_t)((i) / (MB2 / 4)))

static int64_t w_map(u64 a, u64 len, u64 unused)
{
    /* The uvm driver wants offset == address. Replaces what was there. */
    return mmap((void *)a, len, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, uvmfd, a) == (void *)a ? 0 : -errno;
}
static int64_t w_unmap(u64 a, u64 len, u64 unused) { return munmap((void *)a, len) ? -errno : 0; }

static int64_t w_cpu_fill(u64 a, u64 len, u64 seed)
{
    for (u64 i = 0; i < len / 4; i++) ((volatile uint32_t *)a)[i] = PAT(i, seed);
    return 0;
}
static int64_t w_cpu_check(u64 a, u64 len, u64 seed)
{
    int64_t bad = 0;
    for (u64 i = 0; i < len / 4; i++) bad += ((volatile uint32_t *)a)[i] != PAT(i, seed);
    return bad;
}

static int64_t w_migrate(u64 a, u64 len, u64 to_gpu)
{
    UVM_MIGRATE_PARAMS p = { .base = a, .length = len, .destinationUuid = to_gpu ? gpu : cpu, .cpuNumaNode = -1 };
    return UVM(uvmfd, UVM_MIGRATE, &p);
}
static int64_t w_discard(u64 a, u64 len, u64 flags)
{
    UVM_DISCARD_PARAMS p = { .base = a, .length = len, .flags = flags };
    return UVM(uvmfd, UVM_DISCARD, &p);
}
static int64_t w_accessed_by(u64 a, u64 len, u64 unused)
{
    UVM_SET_ACCESSED_BY_PARAMS p = { .requestedBase = a, .length = len, .accessedByUuid = gpu };
    return UVM(uvmfd, UVM_SET_ACCESSED_BY, &p);
}

/* ---- functions for CUDA workers ---- */

#define PTX_INDEX /* %i = index of the thread, returns if %i >= n */ \
    ".reg .u32 %i,%t0,%t1,%n,%x,%s,%v,%w,%k; .reg .u64 %p,%o,%r,%b; .reg .f32 %fx,%fy,%fs; .reg .pred %q;\n" \
    "mov.u32 %t0,%ctaid.x; mov.u32 %t1,%ntid.x; mov.u32 %i,%tid.x; mad.lo.u32 %i,%t0,%t1,%i;\n" \
    "ld.param.u64 %p,[p]; ld.param.u32 %n,[n]; setp.ge.u32 %q,%i,%n; @%q ret;\n"
#define PTX_PATTERN /* %x = PAT(%i, seed) */ \
    "ld.param.u32 %s,[seed];\n" \
    "and.b32 %x,%i,524287; mul.lo.u32 %x,%x,2654435761; add.u32 %x,%x,%s; shr.u32 %s,%i,19; add.u32 %x,%x,%s;\n" \
    "mul.wide.u32 %o,%i,4; add.u64 %p,%p,%o;\n"

static const char ptx[] =
".version 7.0\n.target sm_75\n.address_size 64\n"
".visible .entry fill(.param .u64 p, .param .u32 n, .param .u32 seed){\n" PTX_INDEX PTX_PATTERN
"st.global.u32 [%p],%x; ret; }\n"
/* out[0] += mismatches, out[1] = word 0 */
".visible .entry check(.param .u64 p, .param .u32 n, .param .u32 seed, .param .u64 out){\n" PTX_INDEX PTX_PATTERN
"ld.global.u32 %v,[%p]; ld.param.u64 %r,[out];\n"
"setp.eq.u32 %q,%i,0; @%q st.global.u32 [%r+4],%v;\n"
"setp.eq.u32 %q,%v,%x; @%q ret;\n"
"red.global.add.u32 [%r],1; ret; }\n"
".visible .entry poke(.param .u64 p, .param .u32 n, .param .u32 v){\n" PTX_INDEX
"ld.param.u32 %v,[v]; st.global.u8 [%p],%v; ret; }\n"
/* first word of each of n blocks = v */
".visible .entry touch(.param .u64 p, .param .u32 n, .param .u32 v){\n" PTX_INDEX
"ld.param.u32 %v,[v]; mul.wide.u32 %o,%i,2097152; add.u64 %p,%p,%o; st.global.u32 [%p],%v; ret; }\n"
/* 512x512: out = p * b, the inputs are integers. One thread per element. */
".visible .entry gemm(.param .u64 p, .param .u32 n, .param .u64 b, .param .u64 out){\n" PTX_INDEX
"ld.param.u64 %b,[b]; ld.param.u64 %r,[out]; mul.wide.u32 %o,%i,4; add.u64 %r,%r,%o;\n"
"shr.u32 %k,%i,9; mul.wide.u32 %o,%k,2048; add.u64 %p,%p,%o;\n"
"and.b32 %k,%i,511; mul.wide.u32 %o,%k,4; add.u64 %b,%b,%o;\n"
"mov.f32 %fs,0f00000000; mov.u32 %k,0;\n"
"loop: ld.global.u32 %v,[%p]; ld.global.u32 %w,[%b]; cvt.rn.f32.u32 %fx,%v; cvt.rn.f32.u32 %fy,%w;\n"
"fma.rn.f32 %fs,%fx,%fy,%fs; add.u64 %p,%p,4; add.u64 %b,%b,2048;\n"
"add.u32 %k,%k,1; setp.lt.u32 %q,%k,512; @%q bra loop;\n"
"st.global.f32 [%r],%fs; ret; }\n";

static CUmodule mod;
static CUdeviceptr out;
static uint32_t result[2]; /* of the last w_check */

static CUresult launch(const char *name, uint32_t threads, void **args)
{
    uint32_t bs = threads < 256 ? threads : 256;
    CUfunction f;
    CUresult r;
    CK(cuModuleGetFunction(&f, mod, name));
    if ((r = cuLaunchKernel(f, (threads + bs - 1) / bs, 1, 1, bs, 1, 1, 0, 0, args, 0))) return r;
    return cuCtxSynchronize();
}

/* These return 0 or the CUDA error */
static int64_t w_fill(u64 a, u64 len, u64 seed)
{
    CUresult r = 0;
    for (u64 off = 0; off < len && !r; off += 1ull << 30) { /* the word index is 32 bit */
        u64 p = a + off, left = len - off;
        uint32_t n = (left < 1ull << 30 ? left : 1ull << 30) / 4, s = seed + off / MB2;
        r = launch("fill", n, (void *[]){ &p, &n, &s });
    }
    return r;
}
static int64_t w_poke(u64 a, u64 byte, u64 unused)
{
    uint32_t n = 1, v = byte;
    return launch("poke", n, (void *[]){ &a, &n, &v });
}
static int64_t w_touch(u64 a, u64 blocks, u64 val)
{
    uint32_t n = blocks, v = val;
    return launch("touch", n, (void *[]){ &a, &n, &v });
}
static int64_t w_gemm(u64 a, u64 b, u64 c)
{
    uint32_t n = 512 * 512;
    return launch("gemm", n, (void *[]){ &a, &n, &b, &c });
}
static int64_t w_memset(u64 a, u64 len, u64 byte) { CUresult r = cuMemsetD8(a, byte, len); return r ? r : cuCtxSynchronize(); }
static int64_t w_dtod(u64 dst, u64 src, u64 len) { CUresult r = cuMemcpyDtoD(dst, src, len); return r ? r : cuCtxSynchronize(); }
static int64_t w_htod(u64 a, u64 len, u64 seed)
{
    uint32_t *h = malloc(len);
    CUresult r;
    REQ(h);
    w_cpu_fill((uintptr_t)h, len, seed);
    r = cuMemcpyHtoD(a, h, len);
    free(h);
    return r;
}

/* Number of mismatches, or the negative CUDA error */
static int64_t w_check(u64 a, u64 len, u64 seed)
{
    int64_t bad = 0;
    for (u64 off = 0; off < len; off += 1ull << 30) {
        u64 p = a + off, left = len - off;
        uint32_t n = (left < 1ull << 30 ? left : 1ull << 30) / 4, s = seed + off / MB2;
        CUresult r;
        CK(cuMemsetD32(out, 0, 2));
        if ((r = launch("check", n, (void *[]){ &p, &n, &s, &out }))) return -(int64_t)r;
        CK(cuMemcpyDtoH(result, out, sizeof(result)));
        bad += result[0];
    }
    return bad;
}
/* Same, for zeros: the pattern can't express them */
static int64_t w_nonzero(u64 a, u64 len, u64 unused)
{
    unsigned char *h = malloc(len);
    int64_t bad = 0;
    REQ(h);
    CK(cuMemcpyDtoH(h, a, len));
    for (u64 i = 0; i < len; i++) bad += h[i] != 0;
    free(h);
    return bad;
}
static int64_t w_hash(u64 a, u64 len, u64 unused)
{
    unsigned char *h = malloc(len);
    u64 x = 14695981039346656037ull;
    REQ(h);
    CK(cuMemcpyDtoH(h, a, len));
    for (u64 i = 0; i < len; i++) x = (x ^ h[i]) * 1099511628211ull;
    free(h);
    return x >> 1;
}

/* Write word 0 of a block while other processes do the same to their clones */
static int64_t w_race(u64 a, u64 val, u64 seed)
{
    int64_t r = w_touch(a, 1, val);
    if (r) return r;
    r = w_check(a, MB2, seed);
    return r == 1 && result[1] == (uint32_t)val ? 0 : 100000 + r;
}
/* Take GPU faults on own memory for the given time. Returns the number of rounds. */
static int64_t w_churn(u64 a, u64 len, u64 ms)
{
    double end = now() + ms * 1e-3;
    int64_t rounds = 0, r;
    for (; now() < end; rounds++) {
        if ((r = w_migrate(a, len, 0))) { printf("neighbour: migrate %#llx\n", (long long)r); return -1; }
        if ((r = w_fill(a, len, rounds)) || (r = w_check(a, len, rounds))) {
            printf("neighbour: round %lld: %lld\n", (long long)rounds, (long long)r);
            return -1;
        }
    }
    return rounds;
}
static int64_t w_vram_free(u64 a, u64 b, u64 c) { size_t f, t; CK(cuMemGetInfo(&f, &t)); return f; }
/* Allocate all VRAM which is left, returns how much that was */
static int64_t w_hog(u64 a, u64 b, u64 c)
{
    CUdeviceptr p;
    int64_t sum = 0;
    for (size_t sz = 1ull << 30; sz >= MB2; sz /= 2)
        while (!cuMemAlloc(&p, sz)) sum += sz;
    return sum;
}

/* ---- workers ---- */

typedef int64_t fn_t(u64, u64, u64);
struct call { fn_t *fn; u64 a, b, c; };
struct worker { pid_t pid; int sock, fd; }; /* fd: its uvm fd, duplicated into this process */

static void worker_main(int sock)
{
    CUdevice d;
    CUcontext ctx;
    struct call c;
    char path[64], name[64];

    prctl(PR_SET_PDEATHSIG, SIGKILL);
    CK(cuInit(0)); CK(cuDeviceGet(&d, 0)); CK(cuCtxCreate(&ctx, 0, d));
    CK(cuModuleLoadData(&mod, ptx)); CK(cuMemAlloc(&out, 8));
    EQ(arena_new(), ARENA_BASE);

    /* libcuda has several uvm fds, only one of them is the VA space */
    uvmfd = -1;
    for (int fd = 0; fd < 1024 && uvmfd < 0; fd++) {
        snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
        ssize_t l = readlink(path, name, sizeof(name) - 1);
        if (l < 0) continue;
        name[l] = 0;
        if (strcmp(name, "/dev/nvidia-uvm")) continue;
        UVM_COW_QUERY_PARAMS p = { .base = ARENA_BASE, .length = MB2, .gpuUuid = gpu };
        if (!ioctl(fd, UVM_COW_QUERY, &p) && p.rmStatus == NV_OK) uvmfd = fd;
    }
    REQ(uvmfd >= 0);
    REQ(write(sock, &uvmfd, sizeof(uvmfd)) == sizeof(uvmfd));

    while (read(sock, &c, sizeof(c)) == sizeof(c)) {
        int64_t r = c.fn(c.a, c.b, c.c);
        fflush(stdout);
        REQ(write(sock, &r, sizeof(r)) == sizeof(r));
    }
    _exit(0);
}

/* Once per test: the workers must not inherit the uvm fds of each other */
static struct worker *start(int n)
{
    static struct worker w[8];
    fflush(stdout);
    for (int i = 0; i < n; i++) {
        int sv[2];
        REQ(!socketpair(AF_UNIX, SOCK_STREAM, 0, sv));
        REQ((w[i].pid = fork()) >= 0);
        if (!w[i].pid) {
            for (int j = 0; j < i; j++) close(w[j].sock);
            close(sv[0]);
            worker_main(sv[1]);
        }
        close(sv[1]);
        w[i].sock = sv[0];
    }
    for (int i = 0; i < n; i++) {
        int remote, pidfd = syscall(SYS_pidfd_open, w[i].pid, 0);
        REQ(read(w[i].sock, &remote, sizeof(remote)) == sizeof(remote));
        REQ((w[i].fd = syscall(SYS_pidfd_getfd, pidfd, remote, 0)) >= 0);
        close(pidfd);
    }
    return w;
}

static void post(struct worker *w, fn_t *fn, u64 a, u64 b, u64 c)
{
    struct call m = { fn, a, b, c };
    REQ(write(w->sock, &m, sizeof(m)) == sizeof(m));
}
static int64_t done(struct worker *w)
{
    int64_t r;
    if (read(w->sock, &r, sizeof(r)) != sizeof(r)) { printf("FAIL worker %d died\n", w->pid); fflush(stdout); _exit(1); }
    return r;
}
static int64_t on(struct worker *w, fn_t *fn, u64 a, u64 b, u64 c) { post(w, fn, a, b, c); return done(w); }

static void kill_worker(struct worker *w)
{
    close(w->fd); /* the last reference to the VA space goes away with the process */
    kill(w->pid, SIGKILL);
    REQ(waitpid(w->pid, NULL, 0) == w->pid);
}

/* Changes one byte of a filled region, w_check() then reports one more mismatch */
static int64_t flip(struct worker *w, u64 region, u64 off, uint32_t seed)
{
    return on(w, w_poke, region + off, (PAT(off / 4, seed) >> off % 4 * 8 & 255) ^ 255, 0);
}

/* ---- positive tests ---- */

static void t_share(void)
{
    struct worker *s = start(2), *d = s + 1;
    UVM_COW_QUERY_PARAMS q;

    EQ(on(s, w_fill, A(0), 4 * MB2, 100), 0);
    u64 n = breaks(s->fd, A(0));
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), 5), 4); /* block 4 was never touched */
    for (int b = 0; b < 4; b++) {
        REQ(same_page(s->fd, A(b), d->fd, A(b)));
        EQ(map_size, MB2); /* before any fault */
    }
    EQ(on(d, w_check, A(0), 4 * MB2, 100), 0);
    EQ(on(s, w_check, A(0), 4 * MB2, 100), 0);
    /* Reads don't break the sharing, and don't make the pages writable (checked by same_page) */
    for (int b = 0; b < 4; b++) REQ(same_page(s->fd, A(b), d->fd, A(b)));
    EQ(shared_mask(s->fd, A(0), 5), 15);
    EQ(shared_mask(d->fd, A(0), 5), 15);
    q = query(d->fd, A(0), 5 * MB2, NULL);
    EQ(q.privateBytes, 0);
    EQ(q.pinnedBytes, 4 * MB2);
    EQ(q.breakCount, n);
}

static void write_one_byte(struct worker *writer, struct worker *other, struct worker *s, struct worker *d)
{
    int mapping;

    EQ(on(s, w_fill, A(0), 4 * MB2, 7), 0);
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), 4), 4);
    u64 n = breaks(s->fd, A(0));
    EQ(flip(writer, A(0), 2 * MB2 + 12345, 7), 0);
    EQ(on(other, w_check, A(0), 4 * MB2, 7), 0);
    EQ(on(writer, w_check, A(0), 4 * MB2, 7), 1);
    for (int b = 0; b < 4; b++) EQ(same_page(s->fd, A(b), d->fd, A(b)), b != 2);
    EQ(shared_mask(writer->fd, A(0), 4), 11);
    EQ(shared_mask(other->fd, A(0), 4), 15);
    phys(writer->fd, A(2), &mapping);
    EQ(mapping, UVM_TEST_PTE_MAPPING_READ_WRITE_ATOMIC);
    EQ(map_size, MB2);
    EQ(on(writer, w_fill, A(2), MB2, 9), 0); /* already private */
    EQ(breaks(s->fd, A(0)), n + 1);
    EQ(on(other, w_check, A(0), 4 * MB2, 7), 0);
}
static void t_write_dst(void) { struct worker *w = start(2); write_one_byte(w + 1, w, w, w + 1); }
static void t_write_src(void) { struct worker *w = start(2); write_one_byte(w, w + 1, w, w + 1); }

/* The clone computes the same bits, while the source overwrites its input */
static void t_gemm(void)
{
    struct worker *s = start(2), *d = s + 1;
    int64_t h;

    EQ(on(s, w_fill, A(0), MB2, 5), 0);
    EQ(on(s, w_gemm, A(0), A(0) + MB2 / 2, A(1)), 0);
    h = on(s, w_hash, A(1), MB2 / 2, 0);
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), 1), 1);
    post(d, w_gemm, A(0), A(0) + MB2 / 2, A(1));
    post(s, w_fill, A(0), MB2, 6);
    EQ(done(d), 0);
    EQ(done(s), 0);
    EQ(on(d, w_hash, A(1), MB2 / 2, 0), h);
}

/* The source is written while it is being cloned: the clone may have any mix of
 * old and new words, but it must not change after CLONE has returned */
static void t_busy(void)
{
    struct worker *s = start(2), *d = s + 1;

    for (int k = 0; k < 20; k++) {
        const u64 a = A(16 * k);
        EQ(on(s, w_fill, a, 16 * MB2, 1), 0);
        post(s, w_fill, a, 16 * MB2, 1000);
        usleep(10 * k);
        EQ(clone_blocks(d->fd, a, s->fd, a, 16), 16);
        int64_t h = on(d, w_hash, a, 16 * MB2, 0);
        EQ(done(s), 0);
        EQ(on(s, w_check, a, 16 * MB2, 1000), 0);
        EQ(on(d, w_hash, a, 16 * MB2, 0), h);
    }
}

/* Clone of a clone, 10 levels, alternating between two processes. Level k is at
 * A(2k) and changes one more byte of its first block than level k - 1. */
static void t_chain(void)
{
    struct worker *w = start(2);

    EQ(on(w, w_fill, A(0), 2 * MB2, 3), 0);
    for (int k = 1; k <= 10; k++) {
        EQ(clone_blocks(w[k & 1].fd, A(2 * k), w[~k & 1].fd, A(2 * k - 2), 2), 2);
        EQ(flip(&w[k & 1], A(2 * k), 4096 * k, 3), 0);
    }
    for (int k = 0; k <= 10; k++) {
        EQ(on(&w[k & 1], w_check, A(2 * k), MB2, 3), k);
        EQ(on(&w[k & 1], w_check, A(2 * k + 1), MB2, 4), 0);
        REQ(same_page(w[0].fd, A(1), w[k & 1].fd, A(2 * k + 1)));
    }
}

/* The source is killed in the middle of its work */
static void t_kill(void)
{
    struct worker *s = start(2), *d = s + 1;

    EQ(on(s, w_fill, A(0), 4 * MB2, 11), 0);
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), 4), 4);
    post(s, w_fill, A(0), 2048 * MB2, 12);
    usleep(20000);
    kill_worker(s);
    EQ(on(d, w_check, A(0), 4 * MB2, 11), 0);
    EQ(flip(d, A(0), 0, 11), 0);
    EQ(on(d, w_check, A(0), 4 * MB2, 11), 1);
}

/* Source blocks which are not on the GPU, or only in part */
static void t_cpu_source(void)
{
    struct worker *s = start(2), *d = s + 1;

    EQ(on(s, w_cpu_fill, A(0), 65536, 1), 0);
    EQ(on(s, w_fill, A(1), MB2, 2), 0);
    EQ(on(s, w_migrate, A(1), MB2, 0), 0);
    EQ(on(s, w_fill, A(2), MB2, 3), 0);
    EQ(on(s, w_cpu_check, A(2) + 4096, 4096, 3 + 1024 * 2654435761u), 0); /* moves one page to the CPU */
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), 3), 3);
    EQ(on(d, w_check, A(0), 65536, 1), 0);
    EQ(on(d, w_nonzero, A(0) + 65536, MB2 - 65536, 0), 0);
    EQ(on(d, w_check, A(1), 2 * MB2, 2), 0);
    EQ(on(s, w_check, A(1), 2 * MB2, 2), 0);
}

/* Allocations which have to be retried with the block lock dropped, as when VRAM is full */
static void retry(struct worker *w, u64 addr)
{
    UVM_TEST_VA_BLOCK_INJECT_ERROR_PARAMS p = {
        .lookup_address = addr, .page_table_allocation_retry_force_count = 2,
        .user_pages_allocation_retry_force_count = 2,
        .cpu_chunk_allocation_target_id = -1, .cpu_chunk_allocation_actual_id = -1,
    };
    EQ(UVM(w->fd, UVM_TEST_VA_BLOCK_INJECT_ERROR, &p), NV_OK);
}
static void t_retry(void)
{
    struct worker *s = start(2), *d = s + 1;

    EQ(on(s, w_cpu_fill, A(0), MB2, 15), 0);
    retry(s, A(0)); /* moving the source to the GPU */
    retry(d, A(0)); /* mapping the clone, creates the block */
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), 1), 1);
    retry(d, A(0)); /* breaking it */
    EQ(flip(d, A(0), 100, 15), 0);
    EQ(on(d, w_check, A(0), MB2, 15), 1);
    EQ(on(s, w_check, A(0), MB2, 15), 0);
    EQ(on(d, w_unmap, A(0), MB2, 0), 0);
    EQ(pinned(s->fd, A(0)), 1); /* v1: the last user of a chunk keeps it pinned */

    /* The split of a shared block has to break it, too */
    EQ(on(s, w_fill, A(1), MB2, 16), 0);
    EQ(clone_blocks(d->fd, A(1), s->fd, A(1), 1), 1);
    retry(d, A(1));
    EQ(on(d, w_unmap, A(1), 65536, 0), 0);
    EQ(on(d, w_nonzero, A(1) + 65536, 4, 0) > 0, 1);
    EQ(on(s, w_check, A(1), MB2, 16), 0);
}

/* A mapping policy asks for a writable mapping to the shared page. This is the
 * negative control: with uvm_cow_test_map_rw=1 the source sees the write. */
static void t_control(void)
{
    struct worker *s = start(2), *d = s + 1;

    EQ(on(s, w_fill, A(0), MB2, 21), 0);
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), 1), 1);
    EQ(on(d, w_accessed_by, A(0), MB2, 0), 0);
    EQ(flip(d, A(0), 4096, 21), 0);
    EQ(on(d, w_check, A(0), MB2, 21), 1);
    EQ(on(s, w_check, A(0), MB2, 21), 0);
}

/* ---- N1-N5 ---- */

static void t_n1_args(void)
{
    struct worker *s = start(2), *d = s + 1;
    NvProcessorUuid other = gpu;
    int null = open("/dev/null", O_RDWR), fresh = open("/dev/nvidia-uvm", O_RDWR);
    const u64 last = ARENA_LEN / MB2 - 1;
    u64 shared;

    other.uuid[3] ^= 1;
    REQ(null >= 0 && fresh >= 0);
    EQ(on(s, w_fill, A(0), 4 * MB2, 1), 0);
    EQ(on(s, w_fill, A(last), MB2, 1), 0);
    EQ(on(d, w_fill, A(9), MB2, 2), 0);

    const struct { int dst; u64 da; int src; u64 sa, len; const NvProcessorUuid *uuid; } bad[] = {
        { d->fd, A(0) + 4096, s->fd, A(0), MB2, &gpu },
        { d->fd, A(0), s->fd, A(0) + 65536, MB2, &gpu },
        { d->fd, A(0), s->fd, A(0), MB2 + 4096, &gpu },
        { d->fd, A(0), s->fd, A(0), 0, &gpu },
        { d->fd, A(0), s->fd, A(0), -MB2, &gpu },     /* overflow */
        { d->fd, A(0), s->fd, 0, MB2, &gpu },
        { d->fd, A(0), s->fd, RAW, MB2, &gpu },       /* source not managed */
        { d->fd, A(0), s->fd, A(last), 2 * MB2, &gpu }, /* only the first block is */
        { d->fd, RAW, s->fd, A(0), MB2, &gpu },       /* destination not managed */
        { d->fd, A(last), s->fd, A(0), 2 * MB2, &gpu },
        { d->fd, A(9), s->fd, A(0), MB2, &gpu },      /* destination not empty */
        { d->fd, A(8), s->fd, A(0), 2 * MB2, &gpu },  /* only the second block isn't */
        { d->fd, A(0), -1, A(0), MB2, &gpu },
        { d->fd, A(0), null, A(0), MB2, &gpu },
        { d->fd, A(0), fresh, A(0), MB2, &gpu },      /* not initialized */
        { d->fd, A(0), s->fd, A(0), MB2, &other },
        { d->fd, A(0), s->fd, A(0), MB2, &cpu },
        { s->fd, A(1), s->fd, A(0), 2 * MB2, &gpu },  /* overlap */
        { s->fd, A(0), s->fd, A(0), MB2, &gpu },
    };
    for (unsigned i = 0; i < sizeof(bad) / sizeof(*bad); i++) {
        NV_STATUS st = try_clone(bad[i].dst, bad[i].da, bad[i].src, bad[i].sa, bad[i].len, bad[i].uuid, &shared);
        if (st == NV_OK || shared || pinned(s->fd, A(0))) {
            printf("bad argument set %u: status %#x shared %llu pinned %llu\n", i, st, (long long)shared,
                   (long long)pinned(s->fd, A(0)));
            REQ(0);
        }
    }
    REQ(query(s->fd, A(0) + 4096, MB2, NULL).rmStatus);
    REQ(query(s->fd, A(0), 0, NULL).rmStatus);
    REQ(query(s->fd, A(last), 2 * MB2, NULL).rmStatus);
    REQ(query(s->fd, A(0), MB2, (void *)8).rmStatus);

    /* Neither side was affected */
    EQ(shared_mask(s->fd, A(0), 4), 0);
    EQ(on(d, w_check, A(9), MB2, 2), 0);
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), 4), 4);
    EQ(on(d, w_check, A(0), 4 * MB2, 1), 0);
}

/* Everything else than a kernel that modifies or moves a block on one side */
static void disturb(struct worker *w, struct worker *other, struct worker *s, struct worker *d, int b)
{
    EQ(on(s, w_fill, A(b), 6 * MB2, 50), 0);
    EQ(clone_blocks(d->fd, A(b), s->fd, A(b), 6), 6);

    EQ(on(w, w_migrate, A(b), MB2, 0), 0);
    EQ(on(w, w_cpu_check, A(b), MB2, 50), 0);
    EQ(on(w, w_migrate, A(b), MB2, 1), 0);
    EQ(on(w, w_check, A(b), MB2, 50), 0);

    EQ(on(w, w_cpu_fill, A(b + 1), MB2, 60), 0);
    EQ(on(w, w_check, A(b + 1), MB2, 60), 0);

    /* One page on the CPU, the rest is still shared. Both have to stay usable. */
    EQ(on(w, w_cpu_fill, A(b + 2) + 65536, 4096, 60), 0);
    EQ(shared_mask(w->fd, A(b), 6), 63 & ~7);
    EQ(on(w, w_poke, A(b + 2) + 65536, 0, 0), 0);
    EQ(on(w, w_check, A(b + 2), MB2, 52), 1024);
    EQ(flip(w, A(b + 2), 0, 52), 0);
    EQ(on(w, w_check, A(b + 2), MB2, 52), 1025);

    EQ(on(w, w_discard, A(b + 3), MB2, 0), 0);
    EQ(on(w, w_fill, A(b + 3), MB2, 60), 0);
    EQ(on(w, w_check, A(b + 3), MB2, 60), 0);
    EQ(on(w, w_discard, A(b + 4), MB2, UVM_DISCARD_FLAGS_UNMAP), 0);
    EQ(on(w, w_check, A(b + 4), MB2, 54), 0); /* the hint is ignored for shared blocks */

    EQ(on(w, w_unmap, A(b + 5) + MB2 / 2, MB2 / 2, 0), 0);
    EQ(on(w, w_check, A(b + 5), MB2 / 2, 55), 0);

    EQ(on(other, w_check, A(b), 6 * MB2, 50), 0);
    EQ(shared_mask(other->fd, A(b), 6), 63);
}
static void t_n2_neighbour(void)
{
    struct worker *w = start(2);
    disturb(w + 1, w, w, w + 1, 0);
    disturb(w, w + 1, w, w + 1, 8);
}

/* Copy Engine writes to shared pages: the channel has to survive the fault */
static void t_n3_ce(void)
{
    struct worker *s = start(2), *d = s + 1;

    EQ(on(s, w_fill, A(0), 4 * MB2, 30), 0);
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), 4), 4);
    EQ(on(d, w_fill, A(10), MB2, 40), 0);
    EQ(on(d, w_memset, A(0) + MB2 / 2, 65536, 0xab), 0);
    EQ(on(d, w_check, A(0), MB2, 30), 16384);
    EQ(on(d, w_htod, A(1), MB2, 41), 0);
    EQ(on(d, w_check, A(1), MB2, 41), 0);
    EQ(on(d, w_dtod, A(2), A(10), MB2), 0);
    EQ(on(d, w_check, A(2), MB2, 40), 0);
    EQ(on(d, w_dtod, A(11), A(3), MB2), 0); /* reads a shared page */
    EQ(on(d, w_check, A(11), MB2, 33), 0);
    EQ(shared_mask(d->fd, A(0), 4), 8);
    EQ(on(s, w_check, A(0), 4 * MB2, 30), 0);
}

/* Nearly all VRAM is pinned by a clone. Writes to it have to evict, while a
 * third process takes faults all the time. */
static void t_n4_full(void)
{
    struct worker *s = start(3), *d = s + 1, *n = s + 2;
    u64 blocks = on(s, w_vram_free, 0, 0, 0) / MB2 - 512; /* 1 GiB is left */
    const char *env = getenv("N4");
    int touch = env ? atoi(env) : 1024;
    int64_t rounds;

    EQ(on(s, w_fill, A(0), blocks * MB2, 1), 0);
    double t = now();
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), blocks), blocks);
    printf("  %llu blocks cloned in %.0f ms\n", (long long)blocks, (now() - t) * 1e3);
    post(n, w_churn, A(0), 64 * MB2, 6000);
    usleep(300000);
    t = now();
    EQ(on(d, w_touch, A(0), touch, 0), 0);
    printf("  %d blocks broken in %.0f ms\n", touch, (now() - t) * 1e3);
    EQ(on(d, w_check, A(0), touch * MB2, 1), touch);
    rounds = done(n);
    printf("  neighbour: %lld rounds\n", (long long)rounds);
    REQ(rounds > 1);
    EQ(on(s, w_check, A(0), blocks * MB2, 1), 0);
}

/* As above, but there is nothing left to evict: the writer gets an error, the
 * source keeps its data. Leaves an Xid of the writer in dmesg. */
static void t_n4_oom(void)
{
    struct worker *s = start(3), *d = s + 1, *h = s + 2;
    u64 blocks = on(s, w_vram_free, 0, 0, 0) / MB2 - 512;

    EQ(on(s, w_fill, A(0), blocks * MB2, 1), 0);
    EQ(clone_blocks(d->fd, A(0), s->fd, A(0), blocks), blocks);
    printf("  %lld MiB more allocated\n", (long long)on(h, w_hog, 0, 0, 0) >> 20);
    printf("  write to the clone: CUDA error %lld\n", (long long)on(d, w_touch, A(0), 1024, 0));
    EQ(on(s, w_check, A(0), blocks * MB2, 1), 0);
}

/* 8 processes write the same shared block at once, N5 times */
static void t_n5_race(void)
{
    struct worker *w = start(8);
    const char *env = getenv("N5");
    int repeats = env ? atoi(env) : 300;

    EQ(on(w, w_map, RAW, MB2, 0), 0);
    EQ(on(w, w_fill, RAW, MB2, 77), 0);
    double t = now();
    for (int k = 0; k < repeats; k++) {
        for (int i = 1; i < 8; i++) post(&w[i], w_map, RAW, MB2, 0); /* drops the old clone */
        for (int i = 1; i < 8; i++) EQ(done(&w[i]), 0);
        for (int i = 1; i < 8; i++) EQ(clone_blocks(w[i].fd, RAW, w->fd, RAW, 1), 1);
        for (int i = 0; i < 8; i++) post(&w[i], w_race, RAW, 1000 + 8 * k + i, 77); /* never 77, the original word */
        for (int i = 0; i < 8; i++) EQ(done(&w[i]), 0);
        if (k % 10000 == 9999) { printf("  %d repeats, %.0f s\n", k + 1, now() - t); fflush(stdout); }
    }
    printf("  %.2f ms per repeat\n", (now() - t) * 1e3 / repeats);
}

/* ---- without a GPU VA space on one side or on both: layers of gpud ---- */

/* CLONE into it. The layer outlives its source. */
static void t_layer_in(void)
{
    struct worker *s = start(2), *d = s + 1;

    uvmfd = raw_open();
    EQ(w_map(RAW, 4 * MB2, 0), 0);
    EQ(on(s, w_fill, A(0), 4 * MB2, 70), 0);
    EQ(clone_blocks(uvmfd, RAW, s->fd, A(0), 4), 4);
    for (int b = 0; b < 4; b++) REQ(same_page(uvmfd, RAW + b * MB2, s->fd, A(b)));
    EQ(on(s, w_fill, A(0), 4 * MB2, 71), 0);
    kill_worker(s);
    EQ(shared_mask(uvmfd, RAW, 4), 15);
    EQ(clone_blocks(d->fd, A(0), uvmfd, RAW, 4), 4);
    EQ(on(d, w_check, A(0), 4 * MB2, 70), 0);
}

/* CLONE out of it, twice */
static void t_layer_out(void)
{
    struct worker *w = start(2);

    uvmfd = raw_open();
    EQ(w_map(RAW, 4 * MB2, 0), 0);
    EQ(on(w, w_fill, A(8), 4 * MB2, 80), 0);
    EQ(clone_blocks(uvmfd, RAW, w->fd, A(8), 4), 4);
    for (int i = 0; i < 2; i++) EQ(clone_blocks(w[i].fd, A(0), uvmfd, RAW, 4), 4);
    EQ(on(&w[0], w_fill, A(0), 2 * MB2, 81), 0);
    EQ(shared_mask(w[0].fd, A(0), 4), 12);
    EQ(shared_mask(uvmfd, RAW, 4), 15);
    EQ(on(&w[1], w_check, A(0), 4 * MB2, 80), 0);
    EQ(w_unmap(RAW, 4 * MB2, 0), 0);
    EQ(on(&w[1], w_check, A(0), 4 * MB2, 80), 0);
    EQ(on(&w[0], w_check, A(2), 2 * MB2, 82), 0);
}

/* Read a layer on the CPU, through a temporary clone in the same VA space */
static void t_layer_read(void)
{
    struct worker *s = start(1);
    const u64 tmp = RAW + (1ull << 30);

    uvmfd = raw_open();
    EQ(w_map(RAW, 4 * MB2, 0), 0);
    EQ(on(s, w_fill, A(0), 4 * MB2, 90), 0);
    EQ(clone_blocks(uvmfd, RAW, s->fd, A(0), 4), 4);
    for (int b = 0; b < 4; b += 2) { /* a window of 2 blocks */
        EQ(w_map(tmp, 2 * MB2, 0), 0);
        EQ(clone_blocks(uvmfd, tmp, uvmfd, RAW + b * MB2, 2), 2);
        EQ(w_migrate(tmp, 2 * MB2, 0), 0);
        EQ(w_cpu_check(tmp, 2 * MB2, 90 + b), 0);
    }
    EQ(w_unmap(tmp, 2 * MB2, 0), 0);
    EQ(shared_mask(uvmfd, RAW, 4), 15);
    for (int b = 0; b < 4; b++) REQ(same_page(uvmfd, RAW + b * MB2, s->fd, A(b)));
    EQ(pinned(uvmfd, RAW), 4);
    EQ(on(s, w_check, A(0), 4 * MB2, 90), 0);
}

/* The way back: gpud writes the pages with the CPU, CLONE moves them to the GPU */
static void t_wake(void)
{
    struct worker *d = start(1);

    uvmfd = raw_open();
    EQ(w_map(RAW, 4 * MB2, 0), 0);
    EQ(w_cpu_fill(RAW, 2 * MB2 + 65536, 95), 0);
    EQ(clone_blocks(d->fd, A(0), uvmfd, RAW, 4), 3);
    REQ(same_page(uvmfd, RAW, d->fd, A(0)));
    EQ(on(d, w_check, A(0), 2 * MB2 + 65536, 95), 0);
    EQ(on(d, w_nonzero, A(2) + 65536, MB2 - 65536, 0), 0);
    EQ(on(d, w_fill, A(0), MB2, 96), 0);
    EQ(w_cpu_check(RAW, 2 * MB2 + 65536, 95), 0);
}

/* ---- */

static const struct { const char *name; void (*fn)(void); int seconds, by_name_only; } tests[] = {
    { "share", t_share, 30 },
    { "write_dst", t_write_dst, 30 },
    { "write_src", t_write_src, 30 },
    { "gemm", t_gemm, 30 },
    { "busy", t_busy, 60 },
    { "chain", t_chain, 30 },
    { "kill", t_kill, 30 },
    { "cpu_source", t_cpu_source, 30 },
    { "retry", t_retry, 30 },
    { "control", t_control, 30 },
    { "n1_args", t_n1_args, 30 },
    { "n2_neighbour", t_n2_neighbour, 30 },
    { "n3_ce", t_n3_ce, 30 },
    { "layer_in", t_layer_in, 30 },
    { "layer_out", t_layer_out, 30 },
    { "layer_read", t_layer_read, 30 },
    { "wake", t_wake, 30 },
    { "n5_race", t_n5_race, 0 },
    { "n4_full", t_n4_full, 120 },
    { "n4_oom", t_n4_oom, 120, 1 },
};

static void find_gpu(void)
{
    unsigned x;
    char s[64], *c = s;
    FILE *f = popen("nvidia-smi --query-gpu=uuid --format=csv,noheader -i 0", "r");
    REQ(f && fscanf(f, "GPU-%63s", s) == 1);
    pclose(f);
    for (int i = 0; i < 16; i++, c += 2) {
        if (*c == '-') c++;
        REQ(sscanf(c, "%2x", &x) == 1);
        gpu.uuid[i] = x;
    }
}

int main(int argc, char **argv)
{
    int failed = 0;

    find_gpu();
    REQ(open("/dev/nvidia0", O_RDWR | O_CLOEXEC) >= 0);
    uvmfd = raw_open();
    EQ(w_map(RAW, MB2, 0), 0);
    EQ(query(uvmfd, RAW, MB2, NULL).rmStatus, NV_OK);

    for (unsigned i = 0; i < sizeof(tests) / sizeof(*tests); i++) {
        int st, run = argc < 2 && !tests[i].by_name_only;
        u64 left = 0;
        for (int j = 1; j < argc; j++) run |= !strcmp(argv[j], tests[i].name);
        if (!run) continue;

        double t = now();
        fflush(stdout);
        pid_t pid = fork();
        REQ(pid >= 0);
        if (!pid) {
            alarm(tests[i].seconds); /* the workers die with their parent */
            tests[i].fn();
            fflush(stdout);
            _exit(0);
        }
        REQ(waitpid(pid, &st, 0) == pid);
        if (WIFSIGNALED(st)) printf("killed by signal %d\n", WTERMSIG(st));

        /* Processes with a lot of memory take a while to exit, up to a minute
         * with a debug build. A leak is what stays the same for 10 s. */
        u64 before = 0;
        for (int k = 0; k < 100 && (left = pinned(uvmfd, RAW)); k++, before = left) {
            if (left != before) k = 0;
            usleep(100000);
        }
        if (left) printf("LEAK: %llu blocks still pinned\n", (long long)left);
        printf("%s %s (%.1f s)\n", st || left ? "FAIL" : "PASS", tests[i].name, now() - t);
        failed |= st || left;
    }
    return failed;
}
