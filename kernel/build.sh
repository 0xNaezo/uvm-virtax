#!/bin/bash
# Builds nvidia-uvm.ko 610.57.04 with the CoW patch into kernel/out/.
#
#   kernel/build.sh [TREE]      TREE: open-gpu-kernel-modules checkout, patched in place
#                               (default: cloned into kernel/out/src)
#   KERNEL_UNAME=6.14.0-37-generic   target kernel, default: the running one
#   UVM_BUILD_TYPE=debug             UVM_ASSERTs and the test-only module parameters
#   NOPATCH=1                        stock module; un-applies the patch if needed
#   JOBS=4
set -euo pipefail

VERSION=610.57.04
here=$(cd "$(dirname "$0")" && pwd)
out=$here/out
patch=$here/0001-uvm-cow.patch
mkdir -p "$out"
echo '*' > "$out/.gitignore"

tree=${1:-$out/src}
[ -e "$tree" ] || git clone -q --depth 1 --branch "$VERSION" \
    https://github.com/NVIDIA/open-gpu-kernel-modules "$tree"
grep -qx "NVIDIA_VERSION = $VERSION" "$tree/version.mk" || { echo "$tree is not $VERSION" >&2; exit 1; }

applied() { patch -d "$tree" -p1 -R -sf --dry-run < "$patch" >/dev/null; }
if [ -n "${NOPATCH:-}" ]; then
    ! applied || patch -d "$tree" -p1 -R -s < "$patch"
else
    applied || patch -d "$tree" -p1 -N -s < "$patch"
    # Same header for the kernel and for userspace; it is not part of the patch.
    cmp -s "$here/uvm_cow.h" "$tree/kernel-open/nvidia-uvm/uvm_cow.h" ||
        cp "$here/uvm_cow.h" "$tree/kernel-open/nvidia-uvm/"
fi

export KERNEL_UNAME=${KERNEL_UNAME:-$(uname -r)}
jobs=-j${JOBS:-$(nproc)}
# nvidia.ko has to come from the same tree: nvidia-uvm.ko takes its symbol versions.
make -C "$tree" "$jobs" -s kernel-open/nvidia/nv-kernel.o_binary
make -C "$tree/kernel-open" "$jobs" modules \
    NV_KERNEL_MODULES="nvidia nvidia-uvm" UVM_BUILD_TYPE="${UVM_BUILD_TYPE:-release}"

cp "$tree/kernel-open/nvidia-uvm.ko" "$out/"
modinfo -F vermagic "$out/nvidia-uvm.ko"
