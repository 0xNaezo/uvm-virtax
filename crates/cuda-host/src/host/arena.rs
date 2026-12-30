//! Address bookkeeping for a flat device arena: which bytes of one fixed range
//! belong to a live allocation. It never touches memory, so the CPU and the GPU
//! backend share it, and it is part of the snapshot catalog as it is.
//!
//! ponytail: every operation scans the maps, O(regions). Frameworks keep a few
//! hundred regions; add a free list if a profile ever shows this.

use super::{CuResult, CUDA_ERROR_INVALID_HANDLE, CUDA_ERROR_INVALID_VALUE};
use super::{CUDA_ERROR_NOT_SUPPORTED, CUDA_ERROR_OUT_OF_MEMORY};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Where every executor puts its arena, so that a clone's pointers stay true.
/// Both numbers were tried on an L40 with driver 610.57.04.
pub const ARENA_BASE: u64 = 1 << 44;
pub const ARENA_LEN: u64 = 64 << 30;
/// Allocation step.
pub const GRAIN: u64 = 64 << 10;
/// Copy-on-write block: allocations of at least this size start on one.
pub const BLOCK: u64 = 2 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Region {
    /// Bytes asked for; the region occupies this rounded up to [`GRAIN`].
    size: u64,
    /// A VMM address reservation: only its mapped parts are live memory.
    reserved: bool,
}

/// A VMM physical allocation. In the arena it is only a quota entry: the pages
/// belong to the address, so it can be mapped once and never moved.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Physical {
    size: u64,
    mapped: bool,
    released: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Arena {
    base: u64,
    len: u64,
    /// The machine's own, so a restored arena takes the new machine's.
    #[serde(skip)]
    quota: u64,
    /// start → region.
    regions: BTreeMap<u64, Region>,
    /// VMM handle → physical allocation. Handles are never reused.
    physical: BTreeMap<u64, Physical>,
    next_physical: u64,
    /// start → (bytes, VMM handle) of every mapping, all inside reservations.
    maps: BTreeMap<u64, (u64, u64)>,
}

/// `size` rounded up to a multiple of `to` (a power of two).
fn round_up(size: u64, to: u64) -> Option<u64> {
    Some(size.checked_add(to - 1)? & !(to - 1))
}

impl Arena {
    /// An empty arena. `base` and `len` are the host's constants, not a guest's.
    pub fn new(base: u64, len: u64, quota: u64) -> Self {
        assert!(base.is_multiple_of(BLOCK) && len.is_multiple_of(BLOCK));
        assert!(base.checked_add(len).is_some());
        Arena {
            base,
            len,
            quota,
            regions: BTreeMap::new(),
            physical: BTreeMap::new(),
            next_physical: 1,
            maps: BTreeMap::new(),
        }
    }

    pub fn base(&self) -> u64 {
        self.base
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.regions.is_empty() && self.physical.is_empty()
    }
    pub fn quota(&self) -> u64 {
        self.quota
    }

    /// Bytes charged to the quota. A reservation costs nothing.
    pub fn used(&self) -> u64 {
        let allocated = self.regions.values().filter(|r| !r.reserved);
        allocated
            .map(|r| round_up(r.size, GRAIN).unwrap_or(u64::MAX))
            .chain(self.physical.values().map(|p| p.size))
            .fold(0, u64::saturating_add)
    }

    /// First free range of `span` bytes that starts on `align`.
    fn first_fit(&self, span: u64, align: u64) -> Option<u64> {
        let end = self.base + self.len;
        let mut at = round_up(self.base, align)?;
        for (&start, region) in &self.regions {
            if at.checked_add(span)? <= start {
                break;
            }
            at = at.max(round_up(start + round_up(region.size, GRAIN)?, align)?);
        }
        (at.checked_add(span)? <= end).then_some(at)
    }

    fn place(&mut self, size: u64, align: u64, reserved: bool) -> CuResult<u64> {
        let span = round_up(size, GRAIN).ok_or(CUDA_ERROR_OUT_OF_MEMORY)?;
        let at = self
            .first_fit(span, align)
            .ok_or(CUDA_ERROR_OUT_OF_MEMORY)?;
        self.regions.insert(at, Region { size, reserved });
        Ok(at)
    }

    fn charge(&self, bytes: u64) -> CuResult<()> {
        let left = self.quota.saturating_sub(self.used());
        let bytes = round_up(bytes, GRAIN).ok_or(CUDA_ERROR_OUT_OF_MEMORY)?;
        if bytes > left {
            return Err(CUDA_ERROR_OUT_OF_MEMORY);
        }
        Ok(())
    }

    pub fn alloc(&mut self, size: u64) -> CuResult<u64> {
        if size == 0 {
            return Err(CUDA_ERROR_INVALID_VALUE);
        }
        self.charge(size)?;
        self.place(size, if size >= BLOCK { BLOCK } else { GRAIN }, false)
    }

    /// Whether a live allocation starts at `addr`.
    pub fn is_allocation(&self, addr: u64) -> bool {
        self.regions.get(&addr).is_some_and(|r| !r.reserved)
    }

    pub fn free(&mut self, addr: u64) -> CuResult<()> {
        if !self.is_allocation(addr) {
            return Err(CUDA_ERROR_INVALID_VALUE);
        }
        self.regions.remove(&addr);
        Ok(())
    }

    pub fn reserve(&mut self, size: u64, align: u64) -> CuResult<u64> {
        let align = align.max(BLOCK);
        if size == 0 || !size.is_multiple_of(BLOCK) || !align.is_power_of_two() {
            return Err(CUDA_ERROR_INVALID_VALUE);
        }
        self.place(size, align, true)
    }

    pub fn unreserve(&mut self, addr: u64, size: u64) -> CuResult<()> {
        let whole = Region {
            size,
            reserved: true,
        };
        if self.regions.get(&addr) != Some(&whole)
            || self.maps.range(addr..addr + size).next().is_some()
        {
            return Err(CUDA_ERROR_INVALID_VALUE);
        }
        self.regions.remove(&addr);
        Ok(())
    }

    pub fn create(&mut self, size: u64) -> CuResult<u64> {
        if size == 0 || !size.is_multiple_of(BLOCK) {
            return Err(CUDA_ERROR_INVALID_VALUE);
        }
        self.charge(size)?;
        let handle = self.next_physical;
        self.next_physical += 1;
        self.physical.insert(
            handle,
            Physical {
                size,
                mapped: false,
                released: false,
            },
        );
        Ok(handle)
    }

    /// Map all of `handle` at `addr`. A part of it, or a second mapping (even
    /// after an unmap: the bytes stayed at the first address), is not supported.
    pub fn map(&mut self, addr: u64, size: u64, offset: u64, handle: u64) -> CuResult<()> {
        let physical = self
            .physical
            .get_mut(&handle)
            .filter(|p| !p.released)
            .ok_or(CUDA_ERROR_INVALID_HANDLE)?;
        if physical.mapped || offset != 0 || size != physical.size {
            return Err(CUDA_ERROR_NOT_SUPPORTED);
        }
        if !addr.is_multiple_of(BLOCK) {
            return Err(CUDA_ERROR_INVALID_VALUE);
        }
        let end = addr.checked_add(size).ok_or(CUDA_ERROR_INVALID_VALUE)?;
        let reserved = self.regions.range(..=addr).next_back();
        let before = self.maps.range(..end).next_back();
        if !reserved.is_some_and(|(&start, r)| r.reserved && end <= start + r.size)
            || before.is_some_and(|(&start, &(bytes, _))| start + bytes > addr)
        {
            return Err(CUDA_ERROR_INVALID_VALUE);
        }
        physical.mapped = true;
        self.maps.insert(addr, (size, handle));
        Ok(())
    }

    pub fn unmap(&mut self, addr: u64, size: u64) -> CuResult<()> {
        let &(_, handle) = self
            .maps
            .get(&addr)
            .filter(|&&(bytes, _)| bytes == size)
            .ok_or(CUDA_ERROR_INVALID_VALUE)?;
        self.maps.remove(&addr);
        if self.physical.get(&handle).is_some_and(|p| p.released) {
            self.physical.remove(&handle);
        }
        Ok(())
    }

    /// Give up the handle; as in CUDA the memory stays until it is unmapped.
    pub fn release(&mut self, handle: u64) -> CuResult<()> {
        let physical = self
            .physical
            .get_mut(&handle)
            .filter(|p| !p.released)
            .ok_or(CUDA_ERROR_INVALID_HANDLE)?;
        physical.released = true;
        if !self.maps.values().any(|&(_, h)| h == handle) {
            self.physical.remove(&handle);
        }
        Ok(())
    }

    /// Refuse `[addr, addr + len)` unless all of it is live memory: one
    /// allocation, or mappings that follow each other without a gap.
    pub fn check(&self, addr: u64, len: u64) -> CuResult<()> {
        let end = addr.checked_add(len).ok_or(CUDA_ERROR_INVALID_VALUE)?;
        let region = self.regions.range(..=addr).next_back();
        let live = match region {
            Some((&start, r)) if !r.reserved => addr < start + r.size && end <= start + r.size,
            Some(_) => {
                let mut at = addr;
                loop {
                    match self.maps.range(..=at).next_back() {
                        Some((&start, &(bytes, _))) if at < start + bytes => at = start + bytes,
                        _ => break false,
                    }
                    if at >= end {
                        break true;
                    }
                }
            }
            None => false,
        };
        live.then_some(()).ok_or(CUDA_ERROR_INVALID_VALUE)
    }

    /// Live memory as `(address, bytes)`, by address.
    pub fn live(&self) -> Vec<(u64, u64)> {
        let allocated = self.regions.iter().filter(|(_, r)| !r.reserved);
        let mut live: Vec<_> = allocated
            .map(|(&addr, r)| (addr, r.size))
            .chain(self.maps.iter().map(|(&addr, &(bytes, _))| (addr, bytes)))
            .collect();
        live.sort_unstable();
        live
    }

    /// Live memory in whole [`BLOCK`]s, neighbours merged, as at most `most`
    /// ranges: past that the smallest gaps are swallowed, which only makes a
    /// clone share blocks that hold nothing.
    pub fn blocks(&self, most: usize) -> Vec<(u64, u64)> {
        let whole = self.live().into_iter().map(|(addr, bytes)| {
            let start = addr & !(BLOCK - 1);
            (start, (addr + bytes).next_multiple_of(BLOCK) - start)
        });
        let mut blocks: Vec<(u64, u64)> = whole.collect();
        let mut gap = 0;
        loop {
            let mut merged: Vec<(u64, u64)> = Vec::new();
            for (start, bytes) in blocks {
                match merged.last_mut() {
                    Some((at, size)) if start <= *at + *size + gap => {
                        *size = (*size).max(start + bytes - *at);
                    }
                    _ => merged.push((start, bytes)),
                }
            }
            if merged.len() <= most.max(1) {
                return merged;
            }
            blocks = merged;
            gap = (gap * 2).max(BLOCK);
        }
    }

    /// Live allocations, reservations, mappings `(address, bytes)` and VMM
    /// handles `(handle, bytes)` the guest still holds, to rebuild a session's
    /// own ledgers from.
    #[allow(clippy::type_complexity)]
    pub(super) fn ledgers(&self) -> [Vec<(u64, u64)>; 4] {
        let regions = |reserved| {
            let wanted = self
                .regions
                .iter()
                .filter(move |(_, r)| r.reserved == reserved);
            wanted.map(|(&addr, r)| (addr, r.size)).collect()
        };
        let maps = self.maps.iter().map(|(&a, &(bytes, _))| (a, bytes));
        let held = self.physical.iter().filter(|(_, p)| !p.released);
        [
            regions(false),
            regions(true),
            maps.collect(),
            held.map(|(&h, p)| (h, p.size)).collect(),
        ]
    }

    /// Accept a decoded arena in place of the empty `self`: same range, nothing
    /// outside it, nothing overlapping, and within this machine's quota.
    pub fn adopt(&mut self, saved: Arena) -> Result<(), String> {
        if (saved.base, saved.len) != (self.base, self.len) {
            return Err(format!(
                "the snapshot's arena is {:#x}+{:#x}, this one is {:#x}+{:#x}",
                saved.base, saved.len, self.base, self.len
            ));
        }
        if !self.is_empty() {
            return Err("the arena is already in use".into());
        }
        let mut at = self.base;
        for (&start, r) in &saved.regions {
            let end = round_up(r.size, GRAIN).and_then(|span| start.checked_add(span));
            match end {
                Some(end) if start >= at && r.size > 0 && end <= self.base + self.len => at = end,
                _ => return Err(format!("bad region {start:#x}+{:#x}", r.size)),
            }
        }
        let mut at = self.base;
        for (&start, &(bytes, handle)) in &saved.maps {
            let region = saved.regions.range(..=start).next_back();
            let inside = region.is_some_and(|(&base, r)| {
                r.reserved
                    && start
                        .checked_add(bytes)
                        .is_some_and(|end| end <= base + r.size)
            });
            let backed = saved.physical.get(&handle).map(|p| (p.size, p.mapped));
            if start < at || !inside || backed != Some((bytes, true)) {
                return Err(format!("bad mapping {start:#x}+{bytes:#x}"));
            }
            at = start + bytes;
        }
        let last = saved.physical.keys().next_back();
        if last.is_some_and(|&handle| handle >= saved.next_physical) {
            return Err("bad VMM handle".into());
        }
        if saved.used() > self.quota {
            return Err(format!(
                "the snapshot holds {} bytes, the quota is {}",
                saved.used(),
                self.quota
            ));
        }
        *self = Arena {
            quota: self.quota,
            ..saved
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 1 << 44;
    const MB: u64 = 1 << 20;

    fn arena() -> Arena {
        Arena::new(BASE, 64 * MB, 32 * MB)
    }

    #[test]
    fn first_fit_steps_and_alignment() {
        let mut a = arena();
        assert_eq!(a.alloc(1), Ok(BASE));
        assert_eq!(a.alloc(GRAIN + 1), Ok(BASE + GRAIN));
        assert_eq!(a.alloc(5), Ok(BASE + 3 * GRAIN));
        // Large ones start on a block, and the hole before one is still used.
        assert_eq!(a.alloc(BLOCK), Ok(BASE + BLOCK));
        assert_eq!(a.alloc(GRAIN), Ok(BASE + 4 * GRAIN));
        a.free(BASE + GRAIN).unwrap();
        assert_eq!(a.alloc(3 * GRAIN), Ok(BASE + 5 * GRAIN));
        assert_eq!(a.alloc(2 * GRAIN), Ok(BASE + GRAIN));
        assert_eq!(a.alloc(0), Err(CUDA_ERROR_INVALID_VALUE));
        assert_eq!(a.free(BASE + 1), Err(CUDA_ERROR_INVALID_VALUE));
        assert_eq!(a.free(BASE + 9 * BLOCK), Err(CUDA_ERROR_INVALID_VALUE));
    }

    #[test]
    fn quota_and_range_are_both_limits() {
        let mut a = arena();
        assert_eq!(a.alloc(33 * MB), Err(CUDA_ERROR_OUT_OF_MEMORY));
        assert_eq!(a.alloc(u64::MAX), Err(CUDA_ERROR_OUT_OF_MEMORY));
        let big = a.alloc(32 * MB).unwrap();
        assert_eq!(a.alloc(1), Err(CUDA_ERROR_OUT_OF_MEMORY));
        assert_eq!(a.create(BLOCK), Err(CUDA_ERROR_OUT_OF_MEMORY));
        a.free(big).unwrap();
        assert_eq!(a.used(), 0);
        // A reservation is free of charge, but not of address space.
        a.reserve(64 * MB, 0).unwrap();
        assert_eq!(a.alloc(1), Err(CUDA_ERROR_OUT_OF_MEMORY));
    }

    #[test]
    fn check_admits_only_live_bytes() {
        let mut a = arena();
        let p = a.alloc(100).unwrap();
        let q = a.alloc(100).unwrap();
        assert!(a.check(p, 100).is_ok() && a.check(p + 50, 50).is_ok());
        for (addr, len) in [
            (p, 101),
            (p + 100, 1),
            (p + 100, 0),
            (p - 1, 2),
            (p, q - p + 1),
            (p + 1, u64::MAX),
            (0, 1),
            (BASE + 63 * MB, 1),
        ] {
            assert_eq!(a.check(addr, len), Err(CUDA_ERROR_INVALID_VALUE));
        }
        a.free(p).unwrap();
        assert!(a.check(p, 1).is_err() && a.check(q, 1).is_ok());
    }

    #[test]
    fn vmm_calls_are_pieces_of_the_arena() {
        let mut a = arena();
        let va = a.reserve(8 * MB, 0).unwrap();
        let (h1, h2) = (a.create(BLOCK).unwrap(), a.create(2 * BLOCK).unwrap());
        assert!(a.check(va, 1).is_err(), "a reservation alone is not memory");
        a.map(va, BLOCK, 0, h1).unwrap();
        let taken = a.map(va, 2 * BLOCK, 0, h2);
        assert_eq!(taken, Err(CUDA_ERROR_INVALID_VALUE));
        let outside = a.map(va + 6 * MB, 2 * BLOCK, 0, h2);
        assert_eq!(outside, Err(CUDA_ERROR_INVALID_VALUE));
        let part = a.map(va + BLOCK, BLOCK, 0, h2);
        assert_eq!(part, Err(CUDA_ERROR_NOT_SUPPORTED));
        a.map(va + BLOCK, 2 * BLOCK, 0, h2).unwrap();
        a.check(va + BLOCK - 8, 16).unwrap(); // across two mappings
        assert!(a.check(va + 3 * BLOCK - 1, 2).is_err());
        assert_eq!(a.unreserve(va, 8 * MB), Err(CUDA_ERROR_INVALID_VALUE));
        a.unmap(va, BLOCK).unwrap();
        let again = a.map(va, BLOCK, 0, h1);
        assert_eq!(again, Err(CUDA_ERROR_NOT_SUPPORTED));
        // Released while mapped: charged until it is unmapped.
        a.release(h1).unwrap();
        a.release(h2).unwrap();
        assert_eq!(a.release(h2), Err(CUDA_ERROR_INVALID_HANDLE));
        assert_eq!(a.used(), 2 * BLOCK);
        a.unmap(va + BLOCK, 2 * BLOCK).unwrap();
        a.unreserve(va, 8 * MB).unwrap();
        assert!(a.is_empty());
    }

    #[test]
    fn blocks_cover_live_memory_within_the_limit() {
        let mut a = arena();
        a.alloc(10).unwrap();
        let hole = a.alloc(2 * BLOCK).unwrap();
        a.alloc(BLOCK + 1).unwrap();
        assert_eq!(a.blocks(10), vec![(BASE, 5 * BLOCK)]);
        a.free(hole).unwrap();
        let apart = vec![(BASE, BLOCK), (BASE + 3 * BLOCK, 2 * BLOCK)];
        assert_eq!(a.blocks(10), apart);
        assert_eq!(a.blocks(1), vec![(BASE, 5 * BLOCK)]);
    }

    #[test]
    fn adopt_refuses_a_forged_arena() {
        let mut saved = arena();
        saved.alloc(100).unwrap();
        let va = saved.reserve(BLOCK, 0).unwrap();
        let h = saved.create(BLOCK).unwrap();
        saved.map(va, BLOCK, 0, h).unwrap();
        let json = serde_json::to_string(&saved).unwrap();
        let load = |json: &str| arena().adopt(serde_json::from_str(json).unwrap());
        let mut copy = arena();
        copy.adopt(serde_json::from_str(&json).unwrap()).unwrap();
        assert_eq!(copy, saved);
        assert!(copy.adopt(saved.clone()).is_err(), "not empty any more");
        for (from, to) in [
            (r#""size":100"#, r#""size":0"#),
            (r#""size":100"#, r#""size":99999999999"#),
            (r#""size":100"#, r#""size":18446744073709551615"#),
            (r#""mapped":true"#, r#""mapped":false"#),
            (r#""next_physical":2"#, r#""next_physical":1"#),
            (r#""reserved":true"#, r#""reserved":false"#),
            (r#""base":17592186044416"#, r#""base":0"#),
        ] {
            assert!(json.contains(from));
            assert!(load(&json.replacen(from, to, 1)).is_err(), "{from} → {to}");
        }
        let small = Arena::new(BASE, 64 * MB, MB).adopt(saved);
        assert!(small.unwrap_err().contains("quota"));
    }
}
