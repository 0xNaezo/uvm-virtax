//! The GPU backend's memory as one flat managed allocation at a fixed address:
//! what the patched `nvidia-uvm` can clone. It takes the place of the driver's
//! own allocator as soon as [`GpuBackend::open_arena`] has succeeded.
//!
//! ponytail: freed ranges keep their VRAM until something is put there again.
//! `cuMemDiscardBatchAsync` would give it back, if a guest ever needs that.

use super::super::arena::{Arena, BLOCK};
use super::*;
use std::collections::BTreeMap;
use std::os::fd::BorrowedFd;

/// CUDA_ERROR_OUT_OF_MEMORY and CUDA_ERROR_NOT_READY.
const OUT_OF_MEMORY: c_int = 2;
const NOT_READY: c_int = 600;

pub(super) struct GpuArena {
    book: Arena,
    /// The primary context the arena was made in, held for good: nothing the
    /// guest does to its contexts frees the arena.
    ctx: u64,
    /// `(event, address)` of ranges freed in stream order: still taken until
    /// the event has happened.
    freeing: Vec<(u64, u64)>,
    /// Module variables: address → (bytes, module). They lie outside.
    globals: BTreeMap<u64, (u64, u64)>,
    uvm_fd: Option<c_int>,
}

impl GpuArena {
    fn check(&self, addr: u64, len: u64) -> CuResult<()> {
        let end = addr.checked_add(len).ok_or(CUDA_ERROR_INVALID_VALUE)?;
        let global = self.globals.range(..=addr).next_back();
        if len == 0 || global.is_some_and(|(&at, &(bytes, _))| end <= at + bytes) {
            return Ok(());
        }
        self.book.check(addr, len)
    }
}

impl GpuBackend {
    /// Allocate `len` bytes at `base` and serve every later allocation from
    /// them, up to `quota`. libcuda does not take an address: the caller has to
    /// send the `mmap` it makes meanwhile to `base`.
    pub fn open_arena(&mut self, base: u64, len: u64, quota: u64) -> Result<(), String> {
        let failed = |what| move |code| format!("{what}: CUDA error {code}");
        self.init().map_err(failed("cuInit"))?;
        let ctx = self.primary_ctx_retain(0);
        let ctx = ctx.map_err(failed("cuDevicePrimaryCtxRetain"))?;
        // SAFETY: the signatures are those of cuda.h.
        let (alloc, advise) = unsafe {
            let alloc: unsafe extern "C" fn(*mut u64, usize, c_uint) -> CuResultCode =
                sym(&self._lib, b"cuMemAllocManaged\0")?;
            let advise: unsafe extern "C" fn(u64, usize, c_int, c_int) -> CuResultCode =
                sym(&self._lib, b"cuMemAdvise\0")?;
            (alloc, advise)
        };
        let mut at = 0;
        // 1 = CU_MEM_ATTACH_GLOBAL
        chk(unsafe { alloc(&mut at, len as usize, 1) }).map_err(failed("cuMemAllocManaged"))?;
        if at != base {
            return Err(format!("the arena is at {at:#x}, not at {base:#x}"));
        }
        // 3 = CU_MEM_ADVISE_SET_PREFERRED_LOCATION, device 0
        chk(unsafe { advise(at, len as usize, 3, 0) }).map_err(failed("cuMemAdvise"))?;
        let uuid = self.device_get_uuid(0).map_err(failed("cuDeviceGetUuid"))?;
        // The guest makes its own context current.
        let none = self.ctx_set_current(0);
        none.map_err(failed("cuCtxSetCurrent"))?;
        self.arena = Some(GpuArena {
            book: Arena::new(base, len, quota),
            ctx,
            freeing: Vec::new(),
            globals: BTreeMap::new(),
            uvm_fd: find_uvm_fd(base, uuid),
        });
        Ok(())
    }

    /// What must hold before the driver sees `[addr, addr + len)`.
    pub(super) fn arena_check(&self, addr: u64, len: u64) -> CuResult<()> {
        match &self.arena {
            Some(arena) => arena.check(addr, len),
            None => Ok(()),
        }
    }

    /// The allocation map, with what the GPU is done with given back.
    pub(super) fn arena_book(&mut self) -> Option<&mut Arena> {
        self.arena_reap(false);
        self.arena.as_mut().map(|arena| &mut arena.book)
    }

    pub(super) fn arena_fd_ref(&self) -> Option<BorrowedFd<'_>> {
        let fd = self.arena.as_ref()?.uvm_fd?;
        // SAFETY: libcuda keeps it open for as long as it is loaded.
        Some(unsafe { BorrowedFd::borrow_raw(fd) })
    }

    fn arena_reap(&mut self, wait: bool) {
        let Some(arena) = &mut self.arena else {
            return;
        };
        for (event, addr) in std::mem::take(&mut arena.freeing) {
            // SAFETY: an event `arena_free_async` made and only this destroys.
            // Any other error means it went with its context, and so did the
            // work before it.
            unsafe {
                let raw = event as *mut c_void;
                if wait {
                    (self.event_synchronize)(raw);
                } else if (self.event_query)(raw) == NOT_READY {
                    arena.freeing.push((event, addr));
                    continue;
                }
                (self.event_destroy)(raw);
            }
            let _ = arena.book.free(addr);
        }
    }

    /// `None` without an arena: the driver allocates then.
    pub(super) fn arena_alloc(&mut self, bytes: u64) -> Option<CuResult<u64>> {
        let done = self.arena_book()?.alloc(bytes);
        if done == Err(OUT_OF_MEMORY) {
            self.arena_reap(true);
            return Some(self.arena_book()?.alloc(bytes));
        }
        Some(done)
    }

    fn arena_may_free(&self, addr: u64) -> CuResult<()> {
        let arena = self.arena.as_ref().ok_or(CUDA_ERROR_NOT_SUPPORTED)?;
        let twice = arena.freeing.iter().any(|&(_, freed)| freed == addr);
        (arena.book.is_allocation(addr) && !twice)
            .then_some(())
            .ok_or(CUDA_ERROR_INVALID_VALUE)
    }

    /// Like `cuMemFree`, wait for the work that may still use the memory: the
    /// next allocation gets the same address.
    pub(super) fn arena_free(&mut self, addr: u64) -> Option<CuResult<()>> {
        self.arena.as_ref()?;
        Some((|| {
            self.arena_may_free(addr)?;
            self.ctx_synchronize()?;
            let book = self.arena_book().ok_or(CUDA_ERROR_NOT_SUPPORTED)?;
            book.free(addr)
        })())
    }

    pub(super) fn arena_free_async(&mut self, addr: u64, stream: u64) -> Option<CuResult<()>> {
        self.arena.as_ref()?;
        Some((|| {
            self.arena_may_free(addr)?;
            let event = self.event_create(2)?; // CU_EVENT_DISABLE_TIMING
            if let Err(code) = self.event_record(event, stream) {
                let _ = self.event_destroy(event);
                return Err(code);
            }
            if let Some(arena) = &mut self.arena {
                arena.freeing.push((event, addr));
            }
            Ok(())
        })())
    }

    pub(super) fn arena_note_global(&mut self, module: u64, addr: u64, bytes: u64) {
        if let Some(arena) = &mut self.arena {
            arena.globals.insert(addr, (bytes, module));
        }
    }

    pub(super) fn arena_forget_globals(&mut self, module: u64) {
        if let Some(arena) = &mut self.arena {
            arena.globals.retain(|_, &mut (_, owner)| owner != module);
        }
    }

    /// Copy between host memory and any arena bytes, in the arena's context.
    pub(super) fn arena_copy(
        &mut self,
        offset: u64,
        len: usize,
        copy: impl FnOnce(&Self, u64) -> CuResultCode,
    ) -> CuResult<()> {
        let arena = self.arena.as_ref().ok_or(CUDA_ERROR_NOT_SUPPORTED)?;
        let (base, room, ctx) = (arena.book.base(), arena.book.len(), arena.ctx);
        let end = offset.checked_add(len as u64);
        if end.is_none_or(|end| end > room) {
            return Err(CUDA_ERROR_INVALID_VALUE);
        }
        let before = self.ctx_get_current();
        self.ctx_set_current(ctx)?;
        let copied = chk(copy(self, base + offset));
        self.ctx_set_current(before)?;
        copied
    }
}

/// `UVM_COW_QUERY` of `kernel/uvm_cow.h`.
#[repr(C)]
#[derive(Default)]
struct CowQuery {
    base: u64,
    length: u64,
    gpu: [u8; 16],
    bitmap: u64,
    shared: u64,
    private: u64,
    pinned: u64,
    breaks: u64,
    status: u32,
}
const UVM_COW_QUERY: libc::Ioctl = 1001;

/// libcuda opens /dev/nvidia-uvm more than once: find the descriptor that has
/// the arena. None without the patched module, where memory is only copied.
fn find_uvm_fd(base: u64, gpu: [u8; 16]) -> Option<c_int> {
    let open = std::fs::read_dir("/proc/self/fd").ok()?;
    let fds = open.flatten().filter(|entry| {
        std::fs::read_link(entry.path()).is_ok_and(|to| to.as_os_str() == "/dev/nvidia-uvm")
    });
    let mut fds = fds.filter_map(|entry| entry.file_name().to_str()?.parse::<c_int>().ok());
    fds.find(|&fd| {
        let mut bits = 0u64;
        let mut query = CowQuery {
            base,
            length: BLOCK,
            gpu,
            bitmap: (&raw mut bits) as u64,
            ..CowQuery::default()
        };
        // SAFETY: the kernel writes to `query` and one bit through `bitmap`.
        let done = unsafe { libc::ioctl(fd, UVM_COW_QUERY, &raw mut query) };
        done == 0 && query.status == 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_query_has_the_layout_of_uvm_cow_h() {
        assert_eq!(std::mem::size_of::<CowQuery>(), 80);
        assert_eq!(std::mem::offset_of!(CowQuery, bitmap), 32);
        assert_eq!(std::mem::offset_of!(CowQuery, status), 72);
    }

    #[test]
    fn a_module_variable_is_the_only_memory_outside() {
        let mut arena = GpuArena {
            book: Arena::new(1 << 44, 64 << 20, 1 << 20),
            ctx: 0,
            freeing: Vec::new(),
            globals: BTreeMap::from([(0x7000, (8, 1))]),
            uvm_fd: None,
        };
        let own = arena.book.alloc(100).unwrap();
        for (addr, len) in [(own, 100), (own + 99, 1), (0x7000, 8), (0x7004, 4), (1, 0)] {
            assert_eq!(arena.check(addr, len), Ok(()), "{addr:#x}+{len}");
        }
        for (addr, len) in [
            (own, 101),
            (0x7000, 9),
            (0x7008, 1),
            (0x6fff, 2),
            (u64::MAX, 2),
        ] {
            let refused = Err(CUDA_ERROR_INVALID_VALUE);
            assert_eq!(arena.check(addr, len), refused, "{addr:#x}+{len}");
        }
    }
}
