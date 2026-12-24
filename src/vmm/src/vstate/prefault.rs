// Copyright 2026 citriqa
// SPDX-License-Identifier: Apache-2.0

//! Populating ranges of guest RAM while Firecracker sets up a microVM, to boot
//! (`MachineConfig::prefault`) or from a snapshot (`LoadSnapshotParams::mem_prefault`).
//!
//! The guest's first access to a page of its RAM faults into the host, on the vCPU's path. At boot
//! the host allocates and zeroes the page then: with transparent huge pages about 250-430 us per
//! 2 MiB. A booting Linux guest touches the same few ranges at every boot. After a restore from a
//! memory file, the host maps the file's page, or copies it if the guest writes, a page at a time.
//! Every microVM restored from the same snapshot touches much the same pages first.
//!
//! A thread populates the ranges (`MADV_POPULATE_WRITE`, `MADV_POPULATE_READ`) beside the rest of
//! the setup, and is joined before the vCPUs start: it never competes with the guest, and ends
//! while the VMM thread runs without its seccomp filter, as the build and the restore do.
//!
//! Populating does not change a page's contents, so the kernel image Firecracker writes meanwhile
//! is never undone.
//!
//! The guest's first access to a populated page still exits to KVM, which then maps the page for
//! the guest. After a restore, [`map_for_guest`] has KVM do that ahead too.

use std::thread::JoinHandle;
use std::time::Instant;

use kvm_bindings::{KVM_CAP_PRE_FAULT_MEMORY, KVMIO, kvm_pre_fault_memory};
use kvm_ioctls::{Kvm as KvmFd, VcpuFd};
use vm_memory::{Address, GuestMemoryBackend, GuestMemoryRegion, MemoryRegionAddress};
use vmm_sys_util::errno;
use vmm_sys_util::ioctl::ioctl_with_mut_ref;
use vmm_sys_util::ioctl_iowr_nr;

use crate::logger::{debug, info, warn};
use crate::vmm_config::machine_config::PrefaultRange;
use crate::vstate::memory::{GuestMemoryMmap, GuestRegionType};

// kvm-ioctls does not expose KVM_PRE_FAULT_MEMORY.
#[allow(missing_docs)]
mod ioctls {
    use super::*;
    ioctl_iowr_nr!(KVM_PRE_FAULT_MEMORY, KVMIO, 0xd5, kvm_pre_fault_memory);
}

/// Errors of starting to populate guest RAM.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum PrefaultError {
    /// The prefault range {0:?} is not made of whole host pages, or not in guest RAM
    InvalidRange(PrefaultRange),
    /// Cannot spawn the prefault thread: {0}
    Spawn(std::io::Error),
}

/// A range of this process's memory to populate.
#[derive(Debug, Clone, Copy)]
struct HostRange {
    addr: usize,
    len: usize,
    /// How to populate it: `MADV_POPULATE_WRITE` or `MADV_POPULATE_READ`.
    advice: libc::c_int,
}

/// The thread populating guest RAM. It holds a clone of the guest memory, which keeps the regions
/// mapped until it ends.
#[derive(Debug)]
pub struct Prefault {
    /// Returns whether it populated all ranges.
    thread: Option<JoinHandle<bool>>,
}

impl Prefault {
    /// Starts populating ranges of the RAM of `memory`: first `write`, as if the guest wrote to
    /// every page, then `read`, as if it only read them, each in its order. Every range must lie
    /// in guest RAM. With no ranges, starts nothing.
    pub fn start(
        memory: &GuestMemoryMmap,
        write: &[PrefaultRange],
        read: &[PrefaultRange],
    ) -> Result<Self, PrefaultError> {
        if write.is_empty() && read.is_empty() {
            return Ok(Self { thread: None });
        }
        let write = write.iter().map(|r| (r, libc::MADV_POPULATE_WRITE));
        let read = read.iter().map(|r| (r, libc::MADV_POPULATE_READ));
        let host_ranges = write
            .chain(read)
            .map(|(r, advice)| {
                host_range(memory, *r, advice).ok_or(PrefaultError::InvalidRange(*r))
            })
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

    /// Waits for the thread to end. Returns whether all ranges are populated.
    pub fn join(mut self) -> bool {
        self.wait()
    }

    fn wait(&mut self) -> bool {
        match self.thread.take() {
            // A panic of the thread has been reported by the panic hook already.
            Some(thread) => thread.join().unwrap_or(false),
            None => true,
        }
    }
}

impl Drop for Prefault {
    fn drop(&mut self) {
        self.wait();
    }
}

/// Where `range` lies in this process's memory, if it is one of whole host pages and all of it
/// lies within one region of the RAM of `memory`.
fn host_range(
    memory: &GuestMemoryMmap,
    range: PrefaultRange,
    advice: libc::c_int,
) -> Option<HostRange> {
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
            advice,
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

/// Populates `ranges`, and returns whether all are populated. A failure is reported and ends the
/// populating: the guest faults on what is left, as without prefaulting.
fn populate(memory: GuestMemoryMmap, ranges: Vec<HostRange>) -> bool {
    let start = Instant::now();
    for range in &ranges {
        let end = range.addr + range.len;
        let mut addr = range.addr;
        while addr < end {
            let piece_end = end.min((addr / POPULATE_PIECE + 1) * POPULATE_PIECE);
            // SAFETY: the piece lies within the range, and so within guest RAM (`host_range`),
            // which `memory` keeps mapped. Populating allocates or maps the pages that are not
            // present, and changes no contents.
            let ret =
                unsafe { libc::madvise(addr as *mut libc::c_void, piece_end - addr, range.advice) };
            if ret != 0 {
                warn!(
                    "Cannot populate guest RAM, the guest faults on it instead: {}",
                    std::io::Error::last_os_error()
                );
                return false;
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
    true
}

/// How often in a row KVM may ask to repeat a `KVM_PRE_FAULT_MEMORY` without having mapped
/// anything. It does so while a memslot is being removed (`EAGAIN`) or for a signal (`EINTR`):
/// both pass, but nothing bounds them, and the ranges are only a hint.
const MAX_FRUITLESS_ATTEMPTS: usize = 100;

/// Has KVM map `ranges` of guest-physical memory for the guest, through `vcpu`, which must not run
/// yet. Does nothing where KVM cannot (`KVM_CAP_PRE_FAULT_MEMORY`, since Linux 6.11 on x86_64 with
/// two-dimensional paging).
///
/// Only for ranges that are populated: KVM handles each page as if the guest read it, and maps it
/// writable only if this process has a page of its own there. A page of a memory file that is
/// still to be copied it would map read-only, and the guest's first write would fault and undo
/// that. (arm64 maps every page read-only while KVM logs dirty pages.)
pub fn map_for_guest<'a>(
    kvm: &KvmFd,
    vcpu: &VcpuFd,
    ranges: impl IntoIterator<Item = &'a PrefaultRange>,
) -> Result<(), errno::Error> {
    if kvm.check_extension_raw(u64::from(KVM_CAP_PRE_FAULT_MEMORY)) == 0 {
        debug!("KVM cannot map memory ahead of the guest's accesses");
        return Ok(());
    }
    for range in ranges {
        let (start, end) = range
            .bytes()
            .ok_or_else(|| errno::Error::new(libc::EINVAL))?;
        let mut remaining = kvm_pre_fault_memory {
            gpa: start,
            size: end - start,
            ..Default::default()
        };
        let mut fruitless_attempts = 0;
        while remaining.size > 0 {
            let size_before = remaining.size;
            // SAFETY: `vcpu` is a vCPU's file descriptor, and the ioctl reads and writes a
            // `kvm_pre_fault_memory`, which `remaining` is. It changes no guest memory.
            let ret =
                unsafe { ioctl_with_mut_ref(vcpu, ioctls::KVM_PRE_FAULT_MEMORY(), &mut remaining) };
            // KVM advances `gpa` and `size` by what it has mapped, and fails only if that is
            // nothing.
            if remaining.size < size_before {
                fruitless_attempts = 0;
                continue;
            }
            let err = if ret < 0 {
                errno::Error::last()
            } else {
                errno::Error::new(libc::EAGAIN)
            };
            fruitless_attempts += 1;
            if !matches!(err.errno(), libc::EAGAIN | libc::EINTR)
                || fruitless_attempts == MAX_FRUITLESS_ATTEMPTS
            {
                return Err(err);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;

    use vm_memory::GuestAddress;
    use vmm_sys_util::tempfile::TempFile;

    use super::*;
    use crate::test_utils::multi_region_mem;
    use crate::vmm_config::machine_config::HugePageConfig;
    use crate::vstate::memory::{GuestRegionMmapExt, snapshot_file};
    use crate::vstate::vcpu::tests::setup_vcpu;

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

    /// The `/proc/self/pagemap` entries of the pages of the guest range `r`.
    fn pagemap(memory: &GuestMemoryMmap, r: PrefaultRange) -> Vec<u64> {
        let host = host_range(memory, r, 0).unwrap();
        let page = crate::arch::host_page_size();
        let mut bytes = vec![0u8; host.len / page * 8];
        std::fs::File::open("/proc/self/pagemap")
            .unwrap()
            .read_exact_at(&mut bytes, (host.addr / page * 8) as u64)
            .unwrap();
        let (entries, _) = bytes.as_chunks();
        entries.iter().map(|e| u64::from_ne_bytes(*e)).collect()
    }

    /// How many of the pages of the guest range `r` are mapped in this process.
    fn present(memory: &GuestMemoryMmap, r: PrefaultRange) -> usize {
        let entries = pagemap(memory, r);
        entries.iter().filter(|e| **e & (1 << 63) != 0).count()
    }

    /// How many of the pages of the guest range `r` are mapped in this process, and a file's.
    fn of_file(memory: &GuestMemoryMmap, r: PrefaultRange) -> usize {
        let file_page = (1 << 63) | (1 << 61);
        let entries = pagemap(memory, r);
        entries
            .iter()
            .filter(|e| **e & file_page == file_page)
            .count()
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
            assert_eq!(present(&memory, r), 0);
        }
        assert!(Prefault::start(&memory, &ranges, &[]).unwrap().join());
        assert_eq!(present(&memory, range(1, 2)), 2 * MIB / page);
        assert_eq!(present(&memory, pages), 3);
        // Only the ranges.
        assert_eq!(present(&memory, range(0, 1)), 0);
        assert_eq!(present(&memory, range(9, 1)), 3);
        assert_eq!(present(&memory, range(10, 2)), 0);
    }

    /// 4 MiB of guest RAM restored from a memory file without holes, which holds ones.
    fn restored_memory() -> (TempFile, GuestMemoryMmap) {
        let file = TempFile::new().unwrap();
        file.as_file().write_all_at(&vec![1; 4 * MIB], 0).unwrap();
        let regions = snapshot_file(
            file.as_file().try_clone().unwrap(),
            &[(GuestAddress(0), 4 * MIB)],
            false,
            HugePageConfig::None,
        )
        .unwrap();
        let memory = GuestMemoryMmap::from_regions(
            regions
                .into_iter()
                .map(|region| GuestRegionMmapExt::dram_from_mmap_region(region, 0))
                .collect(),
        )
        .unwrap();
        (file, memory)
    }

    #[test]
    fn test_populates_restored_memory() {
        use vm_memory::Bytes;

        let (file, memory) = restored_memory();
        let page = crate::arch::host_page_size();
        assert!(
            Prefault::start(&memory, &[range(0, 1)], &[range(2, 1)])
                .unwrap()
                .join()
        );
        // The written range has copies of its own, the read one the file's pages.
        assert_eq!(present(&memory, range(0, 1)), MIB / page);
        assert_eq!(of_file(&memory, range(0, 1)), 0);
        assert_eq!(of_file(&memory, range(2, 1)), MIB / page);
        // The contents are the file's in both.
        for mib in [0, 2] {
            let mut contents = vec![0u8; MIB];
            memory
                .read_slice(&mut contents, GuestAddress(mib << 20))
                .unwrap();
            assert!(contents.iter().all(|byte| *byte == 1));
        }

        // Memory the file no longer holds cannot be populated.
        file.as_file().set_len(0).unwrap();
        for (write, read) in [(vec![range(3, 1)], vec![]), (vec![], vec![range(3, 1)])] {
            assert!(!Prefault::start(&memory, &write, &read).unwrap().join());
        }
    }

    #[test]
    fn test_rejects_ranges_outside_ram() {
        let memory = memory();
        let part_of_a_page = PrefaultRange {
            start_kib: 0,
            size_kib: 1,
        };
        for r in [
            range(3, 2),
            range(4, 1),
            range(11, 2),
            range(64, 1),
            part_of_a_page,
        ] {
            for (write, read) in [(vec![range(0, 1), r], vec![]), (vec![range(0, 1)], vec![r])] {
                assert!(
                    matches!(
                        Prefault::start(&memory, &write, &read),
                        Err(PrefaultError::InvalidRange(o)) if o == r
                    ),
                    "{r:?}"
                );
            }
        }
    }

    #[test]
    fn test_no_ranges_no_thread() {
        let prefault = Prefault::start(&memory(), &[], &[]).unwrap();
        assert!(prefault.thread.is_none());
        assert!(prefault.join());
    }

    #[test]
    fn test_map_for_guest() {
        let (vm, vcpu) = setup_vcpu(4 * MIB);
        let kvm = &vm.kvm().fd;
        let vcpu = &vcpu.kvm_vcpu.fd;
        map_for_guest(kvm, vcpu, &[]).unwrap();

        // KVM faults the pages in through this process's mapping, so what it has mapped shows
        // there.
        let supported = kvm.check_extension_raw(u64::from(KVM_CAP_PRE_FAULT_MEMORY)) != 0;
        let r = range(1, 2);
        assert_eq!(present(vm.guest_memory(), r), 0);
        map_for_guest(kvm, vcpu, &[r]).unwrap();
        let pages = 2 * MIB / crate::arch::host_page_size();
        assert_eq!(
            present(vm.guest_memory(), r),
            if supported { pages } else { 0 }
        );
        assert_eq!(present(vm.guest_memory(), range(0, 1)), 0);

        // No memslot.
        if supported {
            let err = map_for_guest(kvm, vcpu, &[range(64, 1)]).unwrap_err();
            assert_eq!(err.errno(), libc::ENOENT);
        }
    }
}
