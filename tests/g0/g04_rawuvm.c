/* G0.4: a process without CUDA owns a managed range registered with the GPU. */
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>
#include "nvtypes.h"
#include "nvstatus.h"
#include "uvm_linux_ioctl.h"
#include "uvm_ioctl.h"
#define B 0x200000000000ull
#define L (64ull << 20)
#define IO(cmd, p) do { int r_ = ioctl(fd, cmd, &p); printf("%-18s ioctl %d rmStatus %#x\n", #cmd, r_, p.rmStatus); \
    if (r_ || p.rmStatus) { puts("G0.4 FAIL"); return 1; } } while (0)

int main(void)
{
    NvProcessorUuid u; char s[64]; FILE *f = popen("nvidia-smi --query-gpu=uuid --format=csv,noheader", "r");
    if (fscanf(f, "GPU-%63s", s) != 1) return 1;
    pclose(f);
    int n = 0; for (char *c = s; *c && n < 16; c++) if (*c != '-') { unsigned x; sscanf(c, "%2x", &x); u.uuid[n++] = x; c++; }
    /* RM lets a process register a GPU only while it holds the device node open (osIsGpuAccessible). */
    if (open("/dev/nvidia0", O_RDWR | O_CLOEXEC) < 0) { perror("nvidia0"); return 1; }
    int fd = open("/dev/nvidia-uvm", O_RDWR | O_CLOEXEC);
    UVM_INITIALIZE_PARAMS in = { 0 }; IO(UVM_INITIALIZE, in);
    UVM_REGISTER_GPU_PARAMS rg = { .gpu_uuid = u, .rmCtrlFd = -1 }; IO(UVM_REGISTER_GPU, rg);
    uint32_t *p = mmap((void *)B, L, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED_NOREPLACE, fd, B);
    if (p == MAP_FAILED) { perror("mmap"); puts("G0.4 FAIL"); return 1; }
    for (size_t i = 0; i < L / 4; i++) p[i] = i * 2654435761u;
    /* Without a GPU VA space UVM refuses to migrate to the GPU: report it, layers arrive through CLONE. */
    UVM_MIGRATE_PARAMS m = { .base = B, .length = L, .destinationUuid = u, .cpuNumaNode = -1 };
    int r = ioctl(fd, UVM_MIGRATE, &m); printf("UVM_MIGRATE to GPU  ioctl %d rmStatus %#x (0x26 expected)\n", r, m.rmStatus);
    size_t bad = 0; for (size_t i = 0; i < L / 4; i++) bad += p[i] != (uint32_t)(i * 2654435761u);
    printf("CPU mismatches: %zu\n", bad);
    int ok = !bad;
    puts(ok ? "G0.4 PASS" : "G0.4 FAIL"); return !ok;
}
