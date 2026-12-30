# NV: open-gpu-kernel-modules 610.57.04, kernel/build.sh clones it there
NV ?= ../../kernel/out/src
CUDA ?= /usr/local/cuda

g1: g1.c ../g0/arena.h ../../kernel/uvm_cow.h
	$(CC) -O2 -Wall -Wno-unused-function -rdynamic -I../../kernel -I$(CUDA)/include \
	    -I$(NV)/kernel-open/nvidia-uvm -I$(NV)/kernel-open/common/inc $< -o $@ -lcuda

clean:
	rm -f g1

.PHONY: clean
