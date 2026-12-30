/* G0.2: 64 GiB managed arena at one address in two processes, used by a kernel, memcpy, memset. */
#include "arena.h"
#define N (1u << 20)
static const char ptx[] =
".version 7.0\n.target sm_75\n.address_size 64\n"
".visible .entry fill(.param .u64 p, .param .u32 v){\n"
".reg .u64 %a,%o; .reg .u32 %t,%c,%n,%i,%x,%v;\n"
"ld.param.u64 %a,[p]; ld.param.u32 %v,[v];\n"
"mov.u32 %t,%tid.x; mov.u32 %c,%ctaid.x; mov.u32 %n,%ntid.x; mad.lo.u32 %i,%c,%n,%t;\n"
"mul.wide.u32 %o,%i,4; add.u64 %a,%a,%o; add.u32 %x,%i,%v; st.global.u32 [%a],%x; ret; }\n";

static void body(int id, int go, int done)
{
    CUdevice d; CUcontext c; CUmodule m; CUfunction f; char b = 0;
    CK(cuInit(0)); CK(cuDeviceGet(&d, 0)); 
    CK(cuCtxCreate(&c, 0, d));
    size_t v0 = vram_used();
    steer_log = id == 0;
    CUdeviceptr p = arena_new();
    steer_log = 0;
    size_t v1 = vram_used();
    printf("[%d] arena %#llx steered=%d vram before %zu MiB after %zu MiB\n", id, (unsigned long long)p, steered, v0, v1);
    REQ(p == ARENA_BASE); REQ(v1 - v0 < 64);
    CUresult adv = cuMemAdvise(p, ARENA_LEN, CU_MEM_ADVISE_SET_PREFERRED_LOCATION, d);
    printf("[%d] cuMemAdvise preferred=GPU: %d\n", id, adv);
    REQ(write(done, &b, 1) == 1); REQ(read(go, &b, 1) == 1); /* both arenas alive from here */
    CK(cuModuleLoadData(&m, ptx)); CK(cuModuleGetFunction(&f, m, "fill"));
    CUdeviceptr far = p + ARENA_LEN - (4ull << 20); /* top of the arena too */
    CUdeviceptr at[2] = { p, far };
    uint32_t *h = malloc(N * 4), seed = 1000 * (id + 1);
    for (int k = 0; k < 2; k++) {
        void *args[] = { &at[k], &seed };
        CK(cuLaunchKernel(f, N / 256, 1, 1, 256, 1, 1, 0, 0, args, 0)); CK(cuCtxSynchronize());
        CK(cuMemcpyDtoH(h, at[k], N * 4));
        for (uint32_t i = 0; i < N; i++) REQ(h[i] == i + seed);
    }
    printf("[%d] kernel write + DtoH ok\n", id);
    for (uint32_t i = 0; i < N; i++) h[i] = i * 7 + seed;
    CUdeviceptr q = p + (100ull << 20) + 4096; /* first touch of these pages is a copy */
    CK(cuMemcpyHtoD(q, h, N * 4)); CK(cuMemcpyDtoD(q + (64ull << 20), q, N * 4));
    memset(h, 0, N * 4); CK(cuMemcpyDtoH(h, q + (64ull << 20), N * 4));
    for (uint32_t i = 0; i < N; i++) REQ(h[i] == i * 7 + seed);
    CK(cuMemsetD32(p + (300ull << 20), 0xabcd0000 + id, N)); CK(cuMemcpyDtoH(h, p + (300ull << 20), N * 4));
    for (uint32_t i = 0; i < N; i++) REQ(h[i] == 0xabcd0000 + id);
    printf("[%d] HtoD, DtoD, memset ok; vram now %zu MiB\n", id, vram_used());
    CK(cuCtxDestroy(c));
}

int main(void)
{
    int go[2], done[2], st, bad = 0; char b[2];
    REQ(!pipe(go) && !pipe(done));
    for (int i = 0; i < 2; i++) if (!fork()) { body(i, go[0], done[1]); fflush(stdout); _exit(0); }
    close(done[1]);
    int n = 0; while (n < 2) { int r = read(done[0], b, 2 - n); if (r <= 0) break; n += r; }
    if (write(go[1], "xx", 2) != 2) bad = 1;
    for (int i = 0; i < 2; i++) { wait(&st); bad |= st; }
    puts(bad ? "G0.2 FAIL" : "G0.2 PASS");
    return !!bad;
}
