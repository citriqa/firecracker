// Copyright 2025 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use serde::{Deserialize, Serialize};

use crate::devices::virtio::pmem::device::{Pmem, PmemError};
use crate::devices::virtio::pmem::ext2_dir;
use crate::vmm_config::RateLimiterConfig;

/// Errors associated wit the operations allowed on a pmem device
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum PmemConfigError {
    /// Attempt to add pmem as a root device while the root device defined as a block device
    AddingSecondRootDevice,
    /// A root pmem device already exist
    RootPmemDeviceAlreadyExist,
    /// Unable to create the virtio-pmem device: {0}
    CreateDevice(#[from] PmemError),
    /// Error accessing underlying file: {0}
    File(std::io::Error),
    /// Unable to patch the pmem device: {0} Please verify the request arguments.
    DeviceUpdate(crate::VmmError),
    /// An ext2 pmem device must be read-only
    Ext2NotReadOnly,
    /// An ext2 pmem device built at start needs size_mib
    Ext2MissingSize,
    /// The ext2 size of {0} MiB is not a multiple of 16 MiB below 4 GiB
    Ext2Size(u32),
    /// size_mib and root_entries of an ext2 pmem device come from its layout
    Ext2LayoutWithBuildOptions,
    /// region_size_mib of an ext2 pmem device needs a layout
    Ext2RegionSizeWithoutLayout,
    /// The ext2 region size of {0} MiB is not a positive multiple of 2 MiB
    Ext2RegionSize(u32),
    /// An ext2 pmem device cannot be hot-plugged
    Ext2Hotplug,
}

/// Configuration for updating a pmem device at runtime.
/// Only the rate limiter can be updated, and an open ext2 layout be named.
#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PmemDeviceUpdateConfig {
    /// The pmem device ID.
    pub id: String,
    /// New rate limiter config.
    pub rate_limiter: Option<RateLimiterConfig>,
    /// For an ext2 device restored with an open layout (`PmemOverride::ext2_layout_open`): the
    /// layout to present (`PmemExt2Config::layout`), whose file system must fit the device. It
    /// can be named once. It is read after the update has returned: Firecracker panics if it
    /// cannot be used.
    pub ext2_layout: Option<String>,
}

/// Use this structure to setup a Pmem device before boothing the kernel.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PmemConfig {
    /// Unique identifier of the device.
    pub id: String,
    /// Path of the drive.
    pub path_on_host: String,
    /// Use this pmem device for rootfs
    #[serde(default)]
    pub root_device: bool,
    /// Map the file as read only
    #[serde(default)]
    pub read_only: bool,
    /// Rate Limiter for flush operations.
    pub rate_limiter: Option<RateLimiterConfig>,
    /// If set, `path_on_host` is a directory, which the device presents as an ext2 file system
    /// whose files are mapped from the host, instead of a file's contents.
    // Always serialized: the snapshot state's encoding (bitcode) cannot skip fields.
    #[serde(default)]
    pub ext2: Option<PmemExt2Config>,
}

/// An ext2 file system of a host directory (`PmemConfig::path_on_host`), either built when the
/// device is created or read from a layout prebuilt with the `mklayout` tool of the `ext2` crate.
/// Such a device is read-only.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PmemExt2Config {
    /// Size of the file system in MiB, a multiple of 16 MiB (one block group), when it is built
    /// at start; a layout determines the size itself.
    pub size_mib: Option<u32>,
    /// Names of the entries of the directory to include, when the file system is built at start;
    /// all of them if unset. A layout determines its entries itself.
    pub root_entries: Option<Vec<String>>,
    /// Host path of a prebuilt layout of the directory (the directory `mklayout` writes), to use
    /// instead of building the file system at start. It is only valid while the files below
    /// `path_on_host` keep the contents and sizes they had when it was built, and must itself
    /// stay unchanged while the microVM runs: it is mapped, not copied.
    pub layout: Option<String>,
    /// Size of the device in MiB, a multiple of 2 MiB, when it has a layout: at least the size
    /// of the layout's file system, the rest reading as zeros. By default the layout's size. A
    /// size of its own lets a snapshot of the microVM be restored with another layout whose file
    /// system fits it (`PmemOverride::ext2_layout`).
    pub region_size_mib: Option<u32>,
}

impl PmemExt2Config {
    /// Whether the layout is open: still to be named, while the microVM runs. Only a snapshot
    /// load leaves it open (`PmemOverride::ext2_layout_open`), by removing the layout from a
    /// device with a region size of its own. `validate` refuses the same for a new device, and
    /// `Vmm::can_snapshot` a snapshot of it, so no other configuration looks like this.
    pub fn layout_is_open(&self) -> bool {
        self.layout.is_none() && self.region_size_mib.is_some()
    }

    /// Checks the options against each other and against the device's `read_only`.
    pub fn validate(&self, read_only: bool) -> Result<(), PmemConfigError> {
        // Its files are mapped read-only from the host, and its metadata is not written back.
        if !read_only {
            return Err(PmemConfigError::Ext2NotReadOnly);
        }
        if let Some(region_mib) = self.region_size_mib {
            // A file system built at start fills its region: only a layout can be smaller than
            // the device. Whether it fits is checked once it is read.
            if self.layout.is_none() {
                return Err(PmemConfigError::Ext2RegionSizeWithoutLayout);
            }
            if region_mib == 0 || (u64::from(region_mib) << 20) % Pmem::ALIGNMENT != 0 {
                return Err(PmemConfigError::Ext2RegionSize(region_mib));
            }
        }
        if self.layout.is_some() {
            if self.size_mib.is_some() || self.root_entries.is_some() {
                return Err(PmemConfigError::Ext2LayoutWithBuildOptions);
            }
            return Ok(());
        }
        let size_mib = self.size_mib.ok_or(PmemConfigError::Ext2MissingSize)?;
        // The ext2 crate takes the size as a u32 in bytes, and would round it down to whole block
        // groups.
        let group_mib = ext2_dir::BLOCK_GROUP_SIZE >> 20;
        if size_mib == 0
            || size_mib % group_mib != 0
            || u64::from(size_mib) << 20 > u64::from(u32::MAX)
        {
            return Err(PmemConfigError::Ext2Size(size_mib));
        }
        Ok(())
    }
}

/// Wrapper for the collection that holds all the Pmem device configs.
#[derive(Debug, Default)]
pub struct PmemBuilder {
    /// The list of pmem device configs
    pub configs: Vec<PmemConfig>,
}

impl PmemBuilder {
    /// Specifies whether there is a root block device already present in the list.
    pub fn has_root_device(&self) -> bool {
        self.configs.iter().any(|c| c.root_device)
    }

    /// Add or replace a config, validating root device constraints.
    pub fn build(
        &mut self,
        config: PmemConfig,
        has_block_root: bool,
    ) -> Result<(), PmemConfigError> {
        if config.root_device && has_block_root {
            return Err(PmemConfigError::AddingSecondRootDevice);
        }
        if let Some(ext2) = &config.ext2 {
            ext2.validate(config.read_only)?;
        }
        let position = self.configs.iter().position(|c| c.id == config.id);
        if let Some(index) = position {
            if !self.configs[index].root_device && config.root_device && self.has_root_device() {
                return Err(PmemConfigError::RootPmemDeviceAlreadyExist);
            }
            self.configs[index] = config;
        } else {
            if config.root_device && self.has_root_device() {
                return Err(PmemConfigError::RootPmemDeviceAlreadyExist);
            }
            self.configs.push(config);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pmem_builder_build() {
        let mut builder = PmemBuilder::default();

        let mut config = PmemConfig {
            id: "1".into(),
            path_on_host: "/dummy".into(),
            root_device: true,
            read_only: false,
            ..Default::default()
        };
        builder.build(config.clone(), false).unwrap();
        assert_eq!(builder.configs.len(), 1);
        assert!(builder.has_root_device());

        // First device got replaced with new one
        config.root_device = false;
        builder.build(config, false).unwrap();
        assert_eq!(builder.configs.len(), 1);
        assert!(!builder.has_root_device());
    }

    #[test]
    fn test_pmem_builder_build_seconde_root() {
        let mut builder = PmemBuilder::default();

        let mut config = PmemConfig {
            id: "1".into(),
            path_on_host: "/dummy".into(),
            root_device: true,
            read_only: false,
            ..Default::default()
        };
        builder.build(config.clone(), false).unwrap();

        config.id = "2".into();
        assert!(matches!(
            builder.build(config.clone(), false).unwrap_err(),
            PmemConfigError::RootPmemDeviceAlreadyExist,
        ));
    }

    #[test]
    fn test_pmem_builder_build_root_with_block_already_a_root() {
        let mut builder = PmemBuilder::default();

        let config = PmemConfig {
            id: "1".into(),
            path_on_host: "/dummy".into(),
            root_device: true,
            read_only: false,
            ..Default::default()
        };
        assert!(matches!(
            builder.build(config, true).unwrap_err(),
            PmemConfigError::AddingSecondRootDevice,
        ));
    }

    #[test]
    fn test_pmem_builder_build_ext2() {
        let config = |read_only, ext2| PmemConfig {
            id: "store".into(),
            path_on_host: "/dummy".into(),
            read_only,
            ext2: Some(ext2),
            ..Default::default()
        };
        let built = |size_mib| PmemExt2Config {
            size_mib,
            ..Default::default()
        };
        let layout = PmemExt2Config {
            layout: Some("/dummy-layout".into()),
            ..Default::default()
        };
        let mut builder = PmemBuilder::default();

        builder.build(config(true, built(Some(32))), false).unwrap();
        builder.build(config(true, layout.clone()), false).unwrap();
        assert!(matches!(
            builder
                .build(config(false, layout.clone()), false)
                .unwrap_err(),
            PmemConfigError::Ext2NotReadOnly,
        ));
        assert!(matches!(
            builder.build(config(true, built(None)), false).unwrap_err(),
            PmemConfigError::Ext2MissingSize,
        ));
        for size_mib in [0, 24, 4096] {
            assert!(matches!(
                builder.build(config(true, built(Some(size_mib))), false).unwrap_err(),
                PmemConfigError::Ext2Size(s) if s == size_mib,
            ));
        }
        builder
            .build(config(true, built(Some(4080))), false)
            .unwrap();
        assert!(matches!(
            builder
                .build(
                    config(
                        true,
                        PmemExt2Config {
                            root_entries: Some(vec!["a".into()]),
                            ..layout.clone()
                        }
                    ),
                    false
                )
                .unwrap_err(),
            PmemConfigError::Ext2LayoutWithBuildOptions,
        ));

        let sized = |region_size_mib| PmemExt2Config {
            region_size_mib: Some(region_size_mib),
            ..layout.clone()
        };
        builder.build(config(true, sized(2)), false).unwrap();
        // Above 4 GiB: only the file system is limited by the ext2 crate.
        builder.build(config(true, sized(65536)), false).unwrap();
        for region_size_mib in [0, 3] {
            assert!(matches!(
                builder
                    .build(config(true, sized(region_size_mib)), false)
                    .unwrap_err(),
                PmemConfigError::Ext2RegionSize(s) if s == region_size_mib,
            ));
        }
        assert!(matches!(
            builder
                .build(
                    config(
                        true,
                        PmemExt2Config {
                            region_size_mib: Some(64),
                            ..built(Some(32))
                        }
                    ),
                    false
                )
                .unwrap_err(),
            PmemConfigError::Ext2RegionSizeWithoutLayout,
        ));
    }
}
