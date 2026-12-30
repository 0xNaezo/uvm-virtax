/* G0.6: VRAM cost of an idle CUDA context, 0..8 processes. */
#include "arena.h"
static long used(void)
{
    long v = -1; FILE *f = popen("nvidia-smi --query-gpu=memory.used --format=csv,noheader,nounits", "r");
    if (fscanf(f, "%ld", &v) != 1) v = -1;
    pclose(f); return v;
}
int main(void)
{
    int hold[2], up[2]; char b; pid_t k[8]; long base = used(), prev = base;
    REQ(!pipe(hold) && !pipe(up));
    printf("0 contexts: %ld MiB\n", base); fflush(stdout);
    for (int i = 0; i < 8; i++) {
        if (!(k[i] = fork())) {
            CUdevice d; CUcontext c; close(hold[1]);
            CK(cuInit(0)); CK(cuDeviceGet(&d, 0)); CK(cuCtxCreate(&c, 0, d)); arena_new(); REQ(steered);
            REQ(write(up[1], "x", 1) == 1); if (read(hold[0], &b, 1) < 0) _exit(1);
            _exit(0);
        }
        REQ(read(up[0], &b, 1) == 1);
        long v = used(); printf("%d contexts: %ld MiB (+%ld)\n", i + 1, v, v - prev); fflush(stdout); prev = v;
    }
    printf("G0.6 per context: %ld MiB\n", (prev - base) / 8);
    close(hold[1]); while (wait(0) > 0);
    return 0;
}
