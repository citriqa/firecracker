// Copyright 2026 citriqa
// SPDX-License-Identifier: Apache-2.0

//! Populating ranges of guest RAM while Firecracker sets up a microVM to boot
//! (`MachineConfig::prefault`).
//!
//! The guest's first access to a page of its RAM faults into the host, which allocates and zeroes
//! the page then, on the vCPU's path: with transparent huge pages about 250-430 us per 2 MiB. A
//! booting Linux guest touches the same few ranges at every boot. A thread populates them
//! (`MADV_POPULATE_WRITE`) from when guest RAM exists, beside the kernel's loading and the
//! devices' creation, and is joined before the vCPUs start: it never competes with the guest,
//! and ends while the VMM thread runs without its seccomp filter, as the build does.
//!
//! Populating does not change a page's contents, so the kernel image Firecracker writes meanwhile
//! is never undone.

use std::thread::JoinHandle;
use std::time::Instant;

use vm_memory::{Address, GuestMemoryBackend, GuestMemoryRegion, MemoryRegionAddress};

use crate::logger::{info, warn};
use crate::vmm_config::machine_config::PrefaultRange;
use crate::vstate::memory::{GuestMemoryMmap, GuestRegionType};

/// Errors of starting to populate guest RAM.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum PrefaultError {
    /// The prefault range {0:?} is not in guest RAM
    OutsideMemory(PrefaultRange),
    /// Cannot spawn the prefault thread: {0}
    Spawn(std::io::Error),
}

/// A range of this process's memory to populate.
#[derive(Debug, Clone, Copy)]
struct HostRange {
    addr: usize,
    len: usize,
}

/// The thread populating guest RAM. It holds a clone of the guest memory, which keeps the regions
/// mapped until it ends.
#[derive(Debug)]
pub struct Prefault {
    thread: Option<JoinHandle<()>>,
}

impl Prefault {
    /// Starts populating `ranges` of the RAM of `memory`, in this order. Every range must lie in
    /// guest RAM. With no ranges, starts nothing.
    pub fn start(
        memory: &GuestMemoryMmap,
        ranges: &[PrefaultRange],
    ) -> Result<Self, PrefaultError> {
        if ranges.is_empty() {
            return Ok(Self { thread: None });
        }
        let host_ranges = ranges
            .iter()
            .map(|r| host_range(memory, *r).ok_or(PrefaultError::OutsideMemory(*r)))
            .collect::<Result<Vec<_>, _>>()?;
        let memory = memory.clone();
        let thread = std::thread::Builder::new()
            .name("fc_prefault".into())
            .spawn(move || populate(memory, host_ranges))
            .map_err(PrefaultError::Spawn)?;
        Ok(Self {
            thread: Some(thread),
        })
    }

    /// Waits until the ranges are populated.
    pub fn join(mut self) {
        self.wait();
    }

    fn wait(&mut self) {
        if let Some(thread) = self.thread.take() {
            // A panic of the thread has been reported by the panic hook already.
            let _ = thread.join();
        }
    }
}

impl Drop for Prefault {
    fn drop(&mut self) {
        self.wait();
    }
}

/// Where `range` lies in this process's memory, if all of it lies within one region of the RAM
/// of `memory`.
fn host_range(memory: &GuestMemoryMmap, range: PrefaultRange) -> Option<HostRange> {
    let (start, end) = range.bytes()?;
    let len = end - start;
    memory.iter().find_map(|region| {
        let region_start = region.start_addr().raw_value();
        let region_end = region_start + region.len();
        if !matches!(region.region_type, GuestRegionType::Dram)
            || start < region_start
            || end > region_end
        {
            return None;
        }
        let addr = region
            .get_host_address(MemoryRegionAddress(start - region_start))
            .ok()? as usize;
        Some(HostRange {
            addr,
            len: usize::try_from(len).ok()?,
        })
    })
}

/// How much one `madvise` populates at most. Populating holds the process's `mmap_lock` for the
/// whole call, and every `mmap` and `munmap` of the VMM thread waits for it meanwhile: 24 MiB in
/// one call held up the VMM thread's next allocation for 6 ms, about as long as the call. In
/// pieces the VMM thread waits for one piece at most (about 0.6 ms with 4 KiB pages). The pieces
/// end at multiples of their size in this process's memory, so that none splits a block a
/// transparent huge page could back.
const POPULATE_PIECE: usize = 2 << 20;

/// Populates `ranges` for writing. A failure is reported and ends the populating: the guest
/// faults on what is left, as without prefaulting.
fn populate(memory: GuestMemoryMmap, ranges: Vec<HostRange>) {
    let start = Instant::now();
    for range in &ranges {
        let end = range.addr + range.len;
        let mut addr = range.addr;
        while addr < end {
            let piece_end = end.min((addr / POPULATE_PIECE + 1) * POPULATE_PIECE);
            // SAFETY: the piece lies within the range, and so within guest RAM (`host_range`),
            // which `memory` keeps mapped. Populating allocates the pages that are not present,
            // and changes no contents.
            let ret = unsafe {
                libc::madvise(
                    addr as *mut libc::c_void,
                    piece_end - addr,
                    libc::MADV_POPULATE_WRITE,
                )
            };
            if ret != 0 {
                warn!(
                    "Cannot populate guest RAM, the guest faults on it instead: {}",
                    std::io::Error::last_os_error()
                );
                return;
            }
            addr = piece_end;
        }
    }
    info!(
        "Populated {} ranges of guest RAM in {} us",
        ranges.len(),
        start.elapsed().as_micros()
    );
    drop(memory);
}

#[cfg(test)]
mod tests {
    use vm_memory::GuestAddress;

    use super::*;
    use crate::test_utils::multi_region_mem;

    const MIB: usize = 1 << 20;

    /// RAM of two regions: 0-4 MiB and 8-12 MiB.
    fn memory() -> GuestMemoryMmap {
        multi_region_mem(&[(GuestAddress(0), 4 * MIB), (GuestAddress(8 << 20), 4 * MIB)])
    }

    /// A range of whole MiB.
    fn range(start_mib: u64, size_mib: u64) -> PrefaultRange {
        PrefaultRange {
            start_kib: start_mib * 1024,
            size_kib: size_mib * 1024,
        }
    }

    /// How many of the pages of the guest range `r` are resident.
    fn resident(memory: &GuestMemoryMmap, r: PrefaultRange) -> usize {
        let host = host_range(memory, r).unwrap();
        let page = crate::arch::host_page_size();
        let mut vec = vec![0u8; host.len / page];
        // SAFETY: the range is mapped guest RAM, and `vec` has a byte per page of it.
        let ret =
            unsafe { libc::mincore(host.addr as *mut libc::c_void, host.len, vec.as_mut_ptr()) };
        assert_eq!(ret, 0, "{}", std::io::Error::last_os_error());
        vec.iter().filter(|b| **b & 1 != 0).count()
    }

    #[test]
    fn test_populates_ranges() {
        let memory = memory();
        let page = crate::arch::host_page_size();
        let page_kib = page as u64 / 1024;
        // Three pages at 9 MiB and one page.
        let pages = PrefaultRange {
            start_kib: 9 * 1024 + page_kib,
            size_kib: 3 * page_kib,
        };
        let ranges = [range(1, 2), pages];
        for r in ranges {
            assert_eq!(resident(&memory, r), 0);
        }
        Prefault::start(&memory, &ranges).unwrap().join();
        assert_eq!(resident(&memory, range(1, 2)), 2 * MIB / page);
        assert_eq!(resident(&memory, pages), 3);
        // Only the ranges.
        assert_eq!(resident(&memory, range(0, 1)), 0);
        assert_eq!(resident(&memory, range(9, 1)), 3);
        assert_eq!(resident(&memory, range(10, 2)), 0);
    }

    #[test]
    fn test_rejects_ranges_outside_ram() {
        let memory = memory();
        for r in [range(3, 2), range(4, 1), range(11, 2), range(64, 1)] {
            assert!(
                matches!(
                    Prefault::start(&memory, &[range(0, 1), r]),
                    Err(PrefaultError::OutsideMemory(o)) if o == r
                ),
                "{r:?}"
            );
        }
    }

    #[test]
    fn test_no_ranges_no_thread() {
        let prefault = Prefault::start(&memory(), &[]).unwrap();
        assert!(prefault.thread.is_none());
    }
}
