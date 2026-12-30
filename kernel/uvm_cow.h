/* Copy-on-write sharing of managed VRAM between processes: ioctls added to
 * /dev/nvidia-uvm by 0001-uvm-cow.patch. Shared by the kernel and userspace,
 * needs the nvidia-uvm directory of open-gpu-kernel-modules on the include
 * path. */
#ifndef _UVM_COW_H
#define _UVM_COW_H

#include "uvm_ioctl.h"

/* Shares [srcBase, srcBase + length) of another uvm fd with the fd the ioctl is
 * issued on, at dstBase. No data is copied: both sides are left read-only and
 * get their own copy of a 2 MiB block on the first write to it.
 *
 * Works on 2 MiB blocks: source blocks which were never touched are skipped,
 * the other ones are moved to the GPU as a whole. Neither side needs a GPU VA
 * space, so the caller does not have to be a CUDA process.
 *
 * The destination has to be empty. On error it may be left partially populated:
 * unmap it to drop what was shared. */
#define UVM_COW_CLONE                                                 UVM_IOCTL_BASE(1000)
typedef struct
{
    NvS32           srcUvmFd;                      // IN: source uvm fd
    NvU64           srcBase     NV_ALIGN_BYTES(8); // IN: 2 MiB aligned
    NvU64           dstBase     NV_ALIGN_BYTES(8); // IN: 2 MiB aligned
    NvU64           length      NV_ALIGN_BYTES(8); // IN: 2 MiB aligned
    NvProcessorUuid gpuUuid;                       // IN
    NvU64           sharedBytes NV_ALIGN_BYTES(8); // OUT
    NV_STATUS       rmStatus;                      // OUT
} UVM_COW_CLONE_PARAMS;

/* A block is reported as shared while it is unchanged since the last clone. A
 * populated block which is not shared is private and takes 2 MiB of VRAM at the
 * next clone, even if it is in system memory now. Block i is bit i % 8 of byte
 * i / 8 of the bitmap, which has to have room for all of them. */
#define UVM_COW_QUERY                                                 UVM_IOCTL_BASE(1001)
typedef struct
{
    NvU64           base         NV_ALIGN_BYTES(8); // IN: 2 MiB aligned
    NvU64           length       NV_ALIGN_BYTES(8); // IN: 2 MiB aligned
    NvProcessorUuid gpuUuid;                        // IN
    NvU64           bitmap       NV_ALIGN_BYTES(8); // IN: user pointer or 0, 1 bit per 2 MiB, 1 = shared
    NvU64           sharedBytes  NV_ALIGN_BYTES(8); // OUT
    NvU64           privateBytes NV_ALIGN_BYTES(8); // OUT
    NvU64           pinnedBytes  NV_ALIGN_BYTES(8); // OUT: all chunks of the GPU with cow_refs > 0
    NvU64           breakCount   NV_ALIGN_BYTES(8); // OUT: breaks since module load
    NV_STATUS       rmStatus;                       // OUT
} UVM_COW_QUERY_PARAMS;

#endif // _UVM_COW_H
