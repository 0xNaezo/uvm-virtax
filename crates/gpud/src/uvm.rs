//! `gpud`'s own uvm descriptor, and the layers in it: the device memory of a
//! snapshot, shared copy-on-write with the executors by `kernel/uvm_cow.h`.
//! No CUDA here. Only `gpud` calls `UVM_COW_CLONE`: it has the descriptors of
//! all executors, and none of them has another's.
//!
//! The memory of a layer is an ordinary mapping of this process. Reading or
//! writing it with the CPU moves the block to system memory, so a layer in use
//! is read through a second clone, block after block.

use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::sync::Arc;

/// What is shared, and what a write copies.
pub const BLOCK: u64 = 2 << 20;
/// Blocks `Layer::read` has in system memory at once.
const WINDOW: u64 = 16;

const UVM_REGISTER_GPU: u32 = 37;
const UVM_COW_CLONE: u32 = 1000;
const UVM_COW_QUERY: u32 = 1001;
const UVM_INITIALIZE: u32 = 0x3000_0001;
/// CUDA brings the GPU up without HMM here, and UVM refuses to register it
/// with HMM after that.
const UVM_INIT_FLAGS_DISABLE_HMM: u64 = 1;

/// Parameters of an ioctl, which end with an `NV_STATUS`.
///
/// # Safety
/// `NUMBER` must read and write no more than `Self`, and what it points at.
unsafe trait Call {
    const NUMBER: u32;
    fn status(&self) -> u32;
}

macro_rules! call {
    ($name:ident = $number:ident { $($field:ident: $type:ty),* $(,)? }) => {
        #[repr(C)]
        #[derive(Default)]
        struct $name { $($field: $type,)* status: u32 }
        // SAFETY: the layout of `$number` in uvm_ioctl.h, uvm_linux_ioctl.h or
        // uvm_cow.h. See the test for the sizes.
        unsafe impl Call for $name {
            const NUMBER: u32 = $number;
            fn status(&self) -> u32 { self.status }
        }
    };
}

call!(Initialize = UVM_INITIALIZE { flags: u64 });
call!(
    RegisterGpu = UVM_REGISTER_GPU {
        gpu: [u8; 16],
        numa_enabled: u8,
        numa_node: i32,
        rm_control_fd: i32,
        client: u32,
        partition: u32,
    }
);
call!(
    CloneBlocks = UVM_COW_CLONE {
        source_fd: i32,
        source: u64,
        destination: u64,
        length: u64,
        gpu: [u8; 16],
        shared: u64,
    }
);
call!(
    Query = UVM_COW_QUERY {
        base: u64,
        length: u64,
        gpu: [u8; 16],
        bitmap: u64,
        shared: u64,
        private: u64,
        pinned: u64,
        breaks: u64,
    }
);

fn call<T: Call>(fd: RawFd, name: &str, params: &mut T) -> Result<()> {
    // SAFETY: by the contract of `Call`.
    if unsafe { libc::ioctl(fd, T::NUMBER as libc::Ioctl, params as *mut T) } != 0 {
        let why = Error::last_os_error();
        return Err(Error::new(why.kind(), format!("{name}: {why}")));
    }
    match params.status() {
        0 => Ok(()),
        // NV_ERR_NO_MEMORY, NV_ERR_INSUFFICIENT_RESOURCES
        status @ (0x51 | 0x1a) => Err(Error::new(
            ErrorKind::OutOfMemory,
            format!("{name}: NV_STATUS {status:#x}, out of memory"),
        )),
        status => Err(Error::other(format!("{name}: NV_STATUS {status:#x}"))),
    }
}

/// Device memory of an address range, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    /// Unchanged since the last clone. Counted for every one who shares it.
    pub shared: u64,
    /// Written since then: takes as much device memory at the next clone.
    pub private: u64,
    /// Of the whole GPU: all shared blocks, each counted once.
    pub pinned: u64,
    /// Blocks copied because of a write, since the module was loaded.
    pub breaks: u64,
}

pub struct Uvm {
    fd: File,
    gpu: [u8; 16],
    /// RM lets a process register a GPU only while it has the device open.
    _devices: Vec<File>,
}

impl Uvm {
    /// `gpu` is the UUID, as `Ready` has it in hex.
    pub fn open(gpu: [u8; 16]) -> Result<Arc<Self>> {
        let open = |path: &str| OpenOptions::new().read(true).write(true).open(path);
        let devices: Vec<File> = (0..32)
            .filter_map(|n| open(&format!("/dev/nvidia{n}")).ok())
            .collect();
        let fd = open("/dev/nvidia-uvm")?;
        let mut initialize = Initialize {
            flags: UVM_INIT_FLAGS_DISABLE_HMM,
            ..Default::default()
        };
        call(fd.as_raw_fd(), "UVM_INITIALIZE", &mut initialize)?;
        let mut register = RegisterGpu {
            gpu,
            rm_control_fd: -1,
            ..Default::default()
        };
        call(fd.as_raw_fd(), "UVM_REGISTER_GPU", &mut register)?;
        Ok(Arc::new(Uvm {
            fd,
            gpu,
            _devices: devices,
        }))
    }

    /// An empty layer. Takes address space only, so it can have the length of
    /// the whole arena.
    pub fn layer(self: &Arc<Self>, length: u64) -> Result<Layer> {
        if length == 0 || !length.is_multiple_of(BLOCK) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let map = |at: u64, length: u64, flags: i32, fd: RawFd| {
            let protection = if fd < 0 {
                libc::PROT_NONE
            } else {
                libc::PROT_READ | libc::PROT_WRITE
            };
            // SAFETY: a new mapping, or over the reservation made just below.
            let got =
                unsafe { libc::mmap(at as _, length as usize, protection, flags, fd, at as i64) };
            match got {
                libc::MAP_FAILED => Err(Error::last_os_error()),
                got => Ok(got as u64),
            }
        };
        // uvm maps only at the address that equals the offset: find room first.
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let room = map(0, length + BLOCK, flags, -1)?;
        let base = room.next_multiple_of(BLOCK);
        let flags = libc::MAP_SHARED | libc::MAP_FIXED;
        let mapped = map(base, length, flags, self.fd.as_raw_fd());
        // SAFETY: what is left of the reservation around the layer, or all of it.
        unsafe {
            if mapped.is_err() {
                libc::munmap(room as _, (length + BLOCK) as usize);
            } else {
                if base > room {
                    libc::munmap(room as _, (base - room) as usize);
                }
                libc::munmap((base + length) as _, (room + BLOCK - base) as usize);
            }
        }
        Ok(Layer {
            uvm: self.clone(),
            base: mapped?,
            length,
        })
    }

    /// Of any descriptor: a layer's or an executor's.
    pub fn usage(&self, fd: BorrowedFd, base: u64, length: u64) -> Result<Usage> {
        self.query(fd.as_raw_fd(), base, length, 0)
    }

    fn query(&self, fd: RawFd, base: u64, length: u64, bitmap: u64) -> Result<Usage> {
        let mut query = Query {
            base,
            length,
            gpu: self.gpu,
            bitmap,
            ..Default::default()
        };
        call(fd, "UVM_COW_QUERY", &mut query)?;
        Ok(Usage {
            shared: query.shared,
            private: query.private,
            pinned: query.pinned,
            breaks: query.breaks,
        })
    }

    fn clone_blocks(&self, to: (RawFd, u64), from: (RawFd, u64), length: u64) -> Result<u64> {
        let mut clone = CloneBlocks {
            source_fd: from.0,
            source: from.1,
            destination: to.1,
            length,
            gpu: self.gpu,
            ..Default::default()
        };
        call(to.0, "UVM_COW_CLONE", &mut clone)?;
        Ok(clone.shared)
    }
}

/// The device memory of one snapshot. Offsets are from the start of the arena.
/// Dropping it drops its references to the blocks.
pub struct Layer {
    uvm: Arc<Uvm>,
    base: u64,
    length: u64,
}

impl Drop for Layer {
    fn drop(&mut self) {
        // SAFETY: the layer's own mapping; `read` and `write` borrow the layer.
        unsafe { libc::munmap(self.base as _, self.length as usize) };
    }
}

impl Layer {
    fn at(&self, offset: u64, length: u64) -> Result<(RawFd, u64)> {
        match offset.checked_add(length) {
            Some(end) if end <= self.length => Ok((self.uvm.fd.as_raw_fd(), self.base + offset)),
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    /// Share `length` bytes at `address` of a paused executor, and return how
    /// many of them had been touched. All in whole blocks; those of the layer
    /// must be empty. After an error the layer is good for nothing: drop it.
    pub fn take(&self, offset: u64, from: BorrowedFd, address: u64, length: u64) -> Result<u64> {
        let to = self.at(offset, length)?;
        self.uvm
            .clone_blocks(to, (from.as_raw_fd(), address), length)
    }

    /// Share a part of the layer with an executor whose arena is empty there.
    /// After an error, end that executor.
    pub fn give(&self, offset: u64, to: BorrowedFd, address: u64, length: u64) -> Result<u64> {
        let from = self.at(offset, length)?;
        self.uvm
            .clone_blocks((to.as_raw_fd(), address), from, length)
    }

    pub fn usage(&self) -> Result<Usage> {
        self.uvm
            .query(self.uvm.fd.as_raw_fd(), self.base, self.length, 0)
    }

    /// Hand every touched block of a range to `each`, with its offset. The
    /// layer stays in device memory and shared.
    pub fn read(
        &self,
        offset: u64,
        length: u64,
        mut each: impl FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        self.at(offset, length)?;
        for part in (offset..offset + length).step_by((WINDOW * BLOCK) as usize) {
            let length = (WINDOW * BLOCK).min(offset + length - part);
            let copy = self.uvm.layer(WINDOW * BLOCK)?;
            let (fd, base) = copy.at(0, length)?;
            self.uvm
                .clone_blocks((fd, base), self.at(part, length)?, length)?;
            let mut touched = [0u8; WINDOW.div_ceil(8) as usize];
            self.uvm
                .query(fd, base, length, touched.as_mut_ptr() as u64)?;
            for block in 0..length / BLOCK {
                if touched[block as usize / 8] >> (block % 8) & 1 == 1 {
                    let at = (base + block * BLOCK) as *const u8;
                    // SAFETY: a block of `copy`, which nobody else has.
                    let bytes = unsafe { std::slice::from_raw_parts(at, BLOCK as usize) };
                    each(part + block * BLOCK, bytes)?;
                }
            }
        }
        Ok(())
    }

    /// Put bytes from a disk or another worker into a new layer. They get to
    /// the device with the first `give`.
    pub fn write(&mut self, offset: u64, bytes: &[u8]) -> Result<()> {
        let (_, at) = self.at(offset, bytes.len() as u64)?;
        // SAFETY: within the layer, borrowed mutably; `bytes` can't be in it.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    /// The numbers come from the C headers of 610.57.04 and kernel/uvm_cow.h.
    #[test]
    fn the_calls_have_the_layout_of_the_headers() {
        assert_eq!(
            (size_of::<Initialize>(), offset_of!(Initialize, status)),
            (16, 8)
        );
        assert_eq!(
            (size_of::<RegisterGpu>(), offset_of!(RegisterGpu, status)),
            (40, 36)
        );
        assert_eq!(
            (size_of::<CloneBlocks>(), offset_of!(CloneBlocks, status)),
            (64, 56)
        );
        assert_eq!((size_of::<Query>(), offset_of!(Query, status)), (80, 72));
        assert_eq!(offset_of!(CloneBlocks, gpu), 32);
        assert_eq!(offset_of!(Query, bitmap), 32);
    }
}
