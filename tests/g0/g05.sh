#!/bin/bash
# G0.5: run g05_torch.py natively, then through the smolvm shim over TCP. Usage: g05.sh <venv> <smolvm target/release> [script]
# Swaps the CUDA libraries inside the venv, so give it a throwaway one.
# With the executor of this repository instead of smolvm's server, which sleeps and wakes twice on the way:
#   R=target/release; SWAP=7902 SERVER="$R/examples/stub $R/uvm-virtax-executor 7901 12000" g05.sh <venv> $R
V=$1; R=$2; T=${3:-$(dirname "$0")/g05_torch.py}; N=$(echo "$V"/lib/python3*/site-packages/nvidia)
export CUBLAS_WORKSPACE_CONFIG=:4096:8
W=$V/shimtest; mkdir -p "$W/real" "$W/shim"
for f in "$N"/{cuda_runtime,cublas,cudnn}/lib/*.so*; do [ -L "$f" ] || mv "$f" "$W/real/"; ln -sf "$W/real/$(basename "$f")" "$f"; done
[ -z "$SKIP_NATIVE" ] && { echo "== native"; SWAP= timeout "${TMO:-60}" "$V/bin/python" "$T"; }
# The server dlopens unversioned names; without these it also picks up /usr/local/cuda and two cuBLASLt copies crash.
for s in libcudart.so.12 libcublas.so.12 libcublasLt.so.12 libcudnn.so.9; do ln -sf "$s" "$W/real/${s%.so*}.so"; done
cp "$R/libcuda.so" "$W/shim/libcuda.so.1"; cp "$R/libcudart.so" "$W/shim/shim.so"; cp "$R/libnvidia_ml.so" "$W/shim/libnvidia-ml.so.1"
for s in libcudart.so.12 libcublas.so.12 libcublasLt.so.12 libcudnn.so.9; do
    ln -sf shim.so "$W/shim/$s"; ln -sf "$W/shim/shim.so" "$(ls -d "$N"/{cuda_runtime,cublas,cudnn}/lib/$s 2>/dev/null | head -1)"
done
SMOLVM_CUDA_RPC_STATS=1 LD_LIBRARY_PATH="$W/real" ${SERVER:-$R/examples/shim_server 127.0.0.1:7901} > "$W/server.log" 2>&1 & S=$!
for i in $(seq 50); do grep -q READY "$W/server.log" && break; sleep 0.1; done
echo "== shim"; head -1 "$W/server.log"
SWAP=$SWAP SMOLVM_CUDA_RPC=tcp:127.0.0.1:7901 LD_LIBRARY_PATH="$W/shim" timeout "${TMO:-60}" "$V/bin/python" "$T"; echo "exit $?"
pkill -P $S; kill $S; echo "== server"; grep -v READY "$W/server.log" | tail -4
