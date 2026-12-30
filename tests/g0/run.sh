#!/bin/sh
# G0 checks. Usage: ./run.sh <open-gpu-kernel-modules dir> [cuda dir]
set -e
cd "$(dirname "$0")"; K=$1/kernel-open; C=${2:-/usr/local/cuda}
gcc -O2 -w -rdynamic -I"$C/include" g02_arena.c -o g02 -lcuda
gcc -O2 -w -rdynamic -I"$C/include" g03_blas.c -o g03 -L"$C/lib64" -lcublas -lcuda -Wl,-rpath,"$C/lib64"
gcc -O2 -w -I"$K/nvidia-uvm" -I"$K/common/inc" g04_rawuvm.c -o g04
gcc -O2 -w -rdynamic -I"$C/include" g06_ctx.c -o g06 -lcuda
uname -r; cat /sys/module/nvidia/version; cat /sys/module/nvidia_uvm/srcversion
nvidia-smi --query-gpu=name,driver_version,memory.total --format=csv,noheader; lscpu | grep 'Model name'
for t in g02 g04 g06 g03; do echo "== $t"; timeout 60 ./$t; done
