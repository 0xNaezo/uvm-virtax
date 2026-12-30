//! Puts the arena where every other executor has it. `cuMemAllocManaged` takes
//! no address, but the pointer it returns is where its first `mmap` landed:
//! an anonymous reservation of the arena's length and a little more. This
//! program exports its own `mmap`, which the loader prefers to libc's, and
//! sends that one call to `ARENA_BASE`. Tried on 610.57.04, tests/g0/arena.h.

use smolvm_cuda::host::arena::{ARENA_BASE, ARENA_LEN};
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

static STEER: AtomicBool = AtomicBool::new(false);

/// Run `allocate` with its first reservation of the arena's size steered.
pub fn steered<T>(allocate: impl FnOnce() -> T) -> T {
    STEER.store(true, Ordering::SeqCst);
    let done = allocate();
    STEER.store(false, Ordering::SeqCst);
    done
}

/// # Safety
/// That of mmap(2).
#[no_mangle]
unsafe extern "C" fn mmap(
    mut addr: *mut c_void,
    len: usize,
    prot: c_int,
    mut flags: c_int,
    fd: c_int,
    offset: i64,
) -> *mut c_void {
    if fd < 0 && len as u64 >= ARENA_LEN && STEER.swap(false, Ordering::SeqCst) {
        addr = ARENA_BASE as *mut c_void;
        // Taken already: fail rather than go elsewhere.
        flags = flags & !libc::MAP_FIXED | libc::MAP_FIXED_NOREPLACE;
    }
    // The system call itself: libc's `mmap` is this function now.
    libc::syscall(libc::SYS_mmap, addr, len, prot, flags, fd, offset) as *mut c_void
}

/// # Safety
/// That of mmap(2).
#[no_mangle]
unsafe extern "C" fn mmap64(
    addr: *mut c_void,
    len: usize,
    prot: c_int,
    flags: c_int,
    fd: c_int,
    offset: i64,
) -> *mut c_void {
    mmap(addr, len, prot, flags, fd, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What libcuda does, by the name it would find.
    fn reserve() -> u64 {
        let len = ARENA_LEN as usize + (32 << 20);
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        // SAFETY: a new mapping, never touched.
        let at = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_NONE, flags, -1, 0) };
        at as u64
    }

    #[test]
    fn only_the_first_big_reservation_is_steered() {
        assert_ne!(reserve(), ARENA_BASE, "not asked to");
        let small = 1 << 20;
        let (first, second) = steered(|| {
            // SAFETY: as above.
            let other = unsafe {
                let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
                libc::mmap(std::ptr::null_mut(), small, libc::PROT_NONE, flags, -1, 0)
            };
            assert_ne!(other as u64, ARENA_BASE);
            (reserve(), reserve())
        });
        assert_eq!(first, ARENA_BASE);
        assert_ne!(second, ARENA_BASE);
        assert_eq!(steered(reserve), u64::MAX, "taken: MAP_FAILED");
    }
}
