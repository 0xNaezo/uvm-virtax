#!/bin/bash
# G1. Needs root, a GPU, and the patched module loaded with the test parameters
# from deploy/uvm-virtax.conf (debug build, or there are no asserts and no
# negative control).
#
#   ./run.sh         about a minute
#   ./run.sh long    plus N5 with 100,000 repeats
# NV and CUDA are passed to the Makefile.
set -uo pipefail
cd "$(dirname "$0")"
make -s || exit 1

P=/sys/module/nvidia_uvm/parameters
CONTROL=$P/uvm_cow_test_map_rw
[ "$(cat $P/uvm_enable_builtin_tests)" = 1 ] || { echo "load nvidia-uvm with uvm_enable_builtin_tests=1"; exit 1; }
[ "$(cat $P/uvm_disable_hmm)" = Y ] || { echo "load nvidia-uvm with uvm_disable_hmm=1"; exit 1; }

fail=0
mark="g1 $(date +%s.%N)"
echo "$mark" > /dev/kmsg

# The checks of a debug build are so slow that breaking 1024 blocks at once trips
# the context switch timeout of the GPU (Xid 109)
[ ! -e $CONTROL ] || export N4=${N4:-32}
timeout -k 5 600 ./g1 || fail=1
[ "${1:-}" != long ] || N5=100000 timeout -k 5 3600 ./g1 n5_race || fail=1

# Any Xid here means that a write to a shared page killed a channel
if dmesg | sed "1,/$mark/d" | grep -E 'Xid|Assert failed|BUG:|WARNING:|Oops|blocked for more|leak'; then
    echo "FAIL dmesg"; fail=1
else
    echo "PASS dmesg"
fi

# The writer runs out of memory: an Xid is expected
timeout -k 5 200 ./g1 n4_oom || fail=1
if dmesg | sed "1,/$mark/d" | grep -E 'Assert failed|BUG:|WARNING:|Oops|blocked for more|leak'; then
    echo "FAIL dmesg after n4_oom"; fail=1
fi

# Without the hook in uvm_va_block_map() the same test has to fail, and leaves an
# "Assert failed" of block_check_mappings() in dmesg
if [ -e $CONTROL ]; then
    trap 'echo 0 > $CONTROL' EXIT
    echo 1 > $CONTROL
    if timeout -k 5 60 ./g1 control; then
        echo "FAIL negative control: the test passes without the hook"; fail=1
    else
        echo "PASS negative control: failed as expected"
    fi
else
    echo "SKIP negative control: not a debug build"
fi

[ $fail = 0 ] && echo "G1 PASS" || echo "G1 FAIL"
exit $fail
