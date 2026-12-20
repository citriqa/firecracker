// Copyright 2018 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fmt;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use vm_memory::GuestAddress;

use crate::logger::warn;
use crate::utils::Version;

/// Module for aarch64 related functionality.
#[cfg(target_arch = "aarch64")]
pub mod aarch64;

#[cfg(target_arch = "aarch64")]
pub use aarch64::kvm::{Kvm, KvmArchError, OptionalCapabilities};
#[cfg(target_arch = "aarch64")]
pub use aarch64::vcpu::*;
#[cfg(target_arch = "aarch64")]
pub use aarch64::vm::{KvmVm, KvmVmError, VmState};
#[cfg(target_arch = "aarch64")]
pub use aarch64::{
    ConfigurationError, MAX_GUEST_MEM_SIZE, arch_memory_regions, configure_system_for_boot,
    get_kernel_start, initrd_load_addr, layout::*, load_kernel,
};

/// Module for x86_64 related functionality.
#[cfg(target_arch = "x86_64")]
pub mod x86_64;

#[cfg(target_arch = "x86_64")]
pub use x86_64::kvm::{Kvm, KvmArchError};
#[cfg(target_arch = "x86_64")]
pub use x86_64::vcpu::*;
#[cfg(target_arch = "x86_64")]
pub use x86_64::vm::{KvmVm, KvmVmError, VmState};

#[cfg(target_arch = "x86_64")]
pub use crate::arch::x86_64::{
    ConfigurationError, MAX_GUEST_MEM_SIZE, arch_memory_regions, configure_system_for_boot,
    get_kernel_start, initrd_load_addr, layout::*, load_kernel,
};

/// Types of devices that can get attached to this platform.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Copy, Serialize, Deserialize)]
pub enum DeviceType {
    /// Device Type: Virtio.
    Virtio(u32),
    /// Device Type: Serial.
    #[cfg(target_arch = "aarch64")]
    Serial,
    /// Device Type: RTC.
    #[cfg(target_arch = "aarch64")]
    Rtc,
    /// Device Type: BootTimer.
    BootTimer,
}

/// Default page size for the guest OS.
pub const GUEST_PAGE_SIZE: usize = 4096;

/// Get the size of the host page size.
pub fn host_page_size() -> usize {
    /// Default page size for the host OS.
    static PAGE_SIZE: LazyLock<usize> = LazyLock::new(|| {
        // # Safety: Value always valid
        let r = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(r).unwrap_or_else(|_| {
            warn!("Could not get host page size with sysconf, assuming default 4K host pages");
            4096
        })
    });

    *PAGE_SIZE
}

/// Parses the `major.minor.patch` prefix of a kernel release string
/// Missing components are treated as 0.
fn parse_kernel_release(release: &str) -> Version {
    let mut components = release.split(|c: char| !c.is_ascii_digit());

    let major: u8 = components
        .next()
        .and_then(|component| component.parse().ok())
        .unwrap_or(0);
    let minor: u8 = components
        .next()
        .and_then(|component| component.parse().ok())
        .unwrap_or(0);
    let patch: u16 = components
        .next()
        .and_then(|component| component.parse().ok())
        .unwrap_or(0);
    Version::new(major, minor, patch)
}

/// Returns the [`Version`] of the kernel running on the host.
pub fn host_kernel_version() -> Version {
    static KERNEL_VERSION: LazyLock<Version> = LazyLock::new(|| {
        // SAFETY: zeroed `libc::utsname` is valid.
        let mut utsname: libc::utsname = unsafe { std::mem::zeroed() };
        // SAFETY: Argument is correct.
        let ret = unsafe { libc::uname(&mut utsname) };
        if ret < 0 {
            warn!("Could not get host kernel version. Defaulting to 0.0.0");
            return Version::default();
        }

        // SAFETY: `release` is a null terminated ASCII string.
        let release = unsafe { std::ffi::CStr::from_ptr(utsname.release.as_ptr()) };
        let release = release.to_str().unwrap_or_default();

        parse_kernel_release(release)
    });

    *KERNEL_VERSION
}

impl fmt::Display for DeviceType {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

/// Supported boot protocols for
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum BootProtocol {
    /// Linux 64-bit boot protocol
    LinuxBoot,
    #[cfg(target_arch = "x86_64")]
    /// PVH boot protocol (x86/HVM direct boot ABI)
    PvhBoot,
}

impl fmt::Display for BootProtocol {
    fn fmt(&self, f: &mut ::std::fmt::Formatter) -> ::std::fmt::Result {
        match self {
            BootProtocol::LinuxBoot => write!(f, "Linux 64-bit boot protocol"),
            #[cfg(target_arch = "x86_64")]
            BootProtocol::PvhBoot => write!(f, "PVH boot protocol"),
        }
    }
}

/// The guest-physical windows for 64-bit device memory: the 64-bit MMIO window (PCI BARs) and
/// the window past it (virtio-pmem and virtio-mem regions), with guest RAM around them.
///
/// By default they lie at `MMIO64_MEM_START` and `FIRST_ADDR_PAST_64BITS_MMIO`, the window past
/// the 64-bit MMIO window ending at 1 TiB. KVM refuses a memory slot above the guest-physical
/// address width it supports, which is 39 bits (512 GiB) on many client CPUs; there both windows
/// share the space from `MMIO64_MEM_START` up to that limit instead, in the ratio of their default
/// sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceWindows64 {
    /// Start of the 64-bit MMIO window.
    pub mmio64_start: u64,
    /// Size of the 64-bit MMIO window.
    pub mmio64_size: u64,
    /// Start of the window past the 64-bit MMIO window.
    pub past_mmio64_start: u64,
    /// Size of the window past the 64-bit MMIO window.
    pub past_mmio64_size: u64,
    /// The first guest-physical address KVM cannot map, if known.
    pub guest_phys_limit: Option<u64>,
}

/// Errors of [`DeviceWindows64::for_guest_phys_bits`].
#[derive(Debug, thiserror::Error, displaydoc::Display, PartialEq, Eq)]
pub enum DeviceWindowsError {
    /// The host's guest-physical address width of {0} bits leaves no room for the 64-bit device windows above {1:#x}
    AddressWidthTooSmall(u8, u64),
}

impl DeviceWindows64 {
    /// The windows at their default places.
    pub const DEFAULT: Self = Self {
        mmio64_start: MMIO64_MEM_START,
        mmio64_size: MMIO64_MEM_SIZE,
        past_mmio64_start: FIRST_ADDR_PAST_64BITS_MMIO,
        past_mmio64_size: PAST_64BITS_MMIO_SIZE,
        guest_phys_limit: None,
    };

    /// Alignment of the windows when they are shrunk: a multiple of every alignment their users
    /// need (virtio-pmem 2 MiB, virtio-mem slots, PCI BARs).
    const SHRUNK_ALIGNMENT: u64 = 1 << 30;

    /// The windows for a host on which KVM maps guest-physical addresses of `bits` bits (`None`
    /// if unknown: the default windows).
    pub fn for_guest_phys_bits(bits: Option<u8>) -> Result<Self, DeviceWindowsError> {
        let Some(bits) = bits else {
            return Ok(Self::DEFAULT);
        };
        let Some(limit) = 1u64.checked_shl(u32::from(bits)) else {
            return Ok(Self::DEFAULT);
        };
        let default_end = Self::DEFAULT.past_mmio64_start + Self::DEFAULT.past_mmio64_size;
        if default_end <= limit {
            return Ok(Self {
                guest_phys_limit: Some(limit),
                ..Self::DEFAULT
            });
        }
        let space = limit
            .checked_sub(MMIO64_MEM_START)
            .filter(|space| *space >= 2 * Self::SHRUNK_ALIGNMENT)
            .ok_or(DeviceWindowsError::AddressWidthTooSmall(
                bits,
                MMIO64_MEM_START,
            ))?;
        // The 64-bit MMIO window's share of the space, in the ratio of the default sizes (in u128:
        // the product exceeds u64 for large spaces).
        let share = u128::from(space) * u128::from(MMIO64_MEM_SIZE)
            / u128::from(MMIO64_MEM_SIZE + PAST_64BITS_MMIO_SIZE);
        let mmio64_size = (u64::try_from(share).expect("share of a u64 space fits u64")
            & !(Self::SHRUNK_ALIGNMENT - 1))
            .max(Self::SHRUNK_ALIGNMENT);
        Ok(Self {
            mmio64_start: MMIO64_MEM_START,
            mmio64_size,
            past_mmio64_start: MMIO64_MEM_START + mmio64_size,
            past_mmio64_size: space - mmio64_size,
            guest_phys_limit: Some(limit),
        })
    }

    /// The first address past both windows, where guest RAM continues.
    pub fn end(&self) -> u64 {
        self.past_mmio64_start + self.past_mmio64_size
    }
}

/// Fails if guest RAM `regions` extend past the guest-physical address limit of `windows`, where
/// KVM would refuse their memory slots.
fn check_guest_phys_limit(
    regions: &[(GuestAddress, usize)],
    windows: &DeviceWindows64,
) -> Result<(), crate::vstate::memory::MemoryError> {
    let Some(limit) = windows.guest_phys_limit else {
        return Ok(());
    };
    match regions
        .iter()
        .map(|(start, size)| start.0 + *size as u64)
        .max()
    {
        Some(end) if end > limit => {
            Err(crate::vstate::memory::MemoryError::GuestMemoryPastAddressLimit(end, limit))
        }
        _ => Ok(()),
    }
}

#[derive(Debug, Copy, Clone)]
/// Specifies the entry point address where the guest must start
/// executing code, as well as which boot protocol is to be used
/// to configure the guest initial state.
pub struct EntryPoint {
    /// Address in guest memory where the guest must start execution
    pub entry_addr: GuestAddress,
    /// Specifies which boot protocol to use
    pub protocol: BootProtocol,
    /// Setup header from a bzImage kernel, used to seed the zero page.
    /// `None` for ELF (`vmlinux`) kernels.
    #[cfg(target_arch = "x86_64")]
    pub setup_header: Option<linux_loader::loader::bootparam::setup_header>,
}

/// Adds in [`regions`] the valid memory regions suitable for RAM taking into account a gap in the
/// available address space and returns the remaining region (if any) past this gap
fn arch_memory_regions_with_gap(
    regions: &mut Vec<(GuestAddress, usize)>,
    region_start: usize,
    region_size: usize,
    gap_start: usize,
    gap_size: usize,
) -> Option<(usize, usize)> {
    // 0-sized gaps don't really make sense. We should never receive such a gap.
    assert!(gap_size > 0);

    let first_addr_past_gap = gap_start + gap_size;
    match (region_start + region_size).checked_sub(gap_start) {
        // case0: region fits all before gap
        None | Some(0) => {
            regions.push((GuestAddress(region_start as u64), region_size));
            None
        }
        // case1: region starts before the gap and goes past it
        Some(remaining) if region_start < gap_start => {
            regions.push((GuestAddress(region_start as u64), gap_start - region_start));
            Some((first_addr_past_gap, remaining))
        }
        // case2: region starts past the gap
        Some(_) => Some((first_addr_past_gap.max(region_start), region_size)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vstate::memory::MemoryError;
    use crate::vstate::resources::ResourceAllocator;

    const GIB: u64 = 1 << 30;

    #[test]
    fn test_device_windows_default_where_they_fit() {
        assert_eq!(
            DeviceWindows64::for_guest_phys_bits(None).unwrap(),
            DeviceWindows64::DEFAULT
        );
        for bits in [40, 46, 52, 64] {
            let windows = DeviceWindows64::for_guest_phys_bits(Some(bits)).unwrap();
            assert_eq!(
                DeviceWindows64 {
                    guest_phys_limit: None,
                    ..windows
                },
                DeviceWindows64::DEFAULT,
                "{bits} bits"
            );
            assert_eq!(windows.guest_phys_limit, 1u64.checked_shl(bits.into()));
        }
    }

    #[test]
    fn test_device_windows_shrunk_below_the_limit() {
        // 39 bits, as on many client CPUs: 512 GiB.
        let windows = DeviceWindows64::for_guest_phys_bits(Some(39)).unwrap();
        assert_eq!(windows.mmio64_start, MMIO64_MEM_START);
        assert_eq!(windows.mmio64_size, 85 * GIB);
        assert_eq!(windows.past_mmio64_start, MMIO64_MEM_START + 85 * GIB);
        assert_eq!(windows.end(), 512 * GIB);
        assert_eq!(windows.guest_phys_limit, Some(512 * GIB));
        assert_eq!(windows.past_mmio64_start % GIB, 0);

        // Below 39 bits not even the 64-bit MMIO window's start fits.
        assert_eq!(
            DeviceWindows64::for_guest_phys_bits(Some(38)),
            Err(DeviceWindowsError::AddressWidthTooSmall(
                38,
                MMIO64_MEM_START
            ))
        );
    }

    #[test]
    fn test_memory_regions_below_the_limit() {
        let windows = DeviceWindows64::for_guest_phys_bits(Some(39)).unwrap();
        // Memory below the 64-bit MMIO window is laid out as before.
        assert_eq!(
            arch_memory_regions(1 << 30, &windows).unwrap(),
            arch_memory_regions(1 << 30, &DeviceWindows64::DEFAULT).unwrap()
        );
        // Memory that would continue past the windows, beyond the limit, is refused.
        let too_large = usize::try_from(MMIO64_MEM_START).unwrap();
        assert!(matches!(
            arch_memory_regions(too_large, &windows),
            Err(MemoryError::GuestMemoryPastAddressLimit(_, limit)) if limit == 512 * GIB
        ));
    }

    #[test]
    fn test_allocators_follow_the_windows() {
        let windows = DeviceWindows64::for_guest_phys_bits(Some(39)).unwrap();
        let allocator = ResourceAllocator::with_windows(&windows);
        assert_eq!(allocator.mmio64_memory.base(), windows.mmio64_start);
        assert_eq!(
            allocator.mmio64_memory.end(),
            windows.mmio64_start + windows.mmio64_size - 1
        );
        assert_eq!(
            allocator.past_mmio64_memory.base(),
            windows.past_mmio64_start
        );
        assert_eq!(allocator.past_mmio64_memory.end(), 512 * GIB - 1);
    }

    #[test]
    fn test_parse_kernel_release() {
        assert_eq!(parse_kernel_release("1"), Version::new(1, 0, 0));
        assert_eq!(parse_kernel_release("1.2"), Version::new(1, 2, 0));
        assert_eq!(parse_kernel_release("1.2.3"), Version::new(1, 2, 3));
        assert_eq!(parse_kernel_release("1.2.300"), Version::new(1, 2, 300));
        assert_eq!(
            parse_kernel_release("1.2.3-69-something"),
            Version::new(1, 2, 3)
        );
        assert_eq!(parse_kernel_release("invalid"), Version::default());
    }
}
