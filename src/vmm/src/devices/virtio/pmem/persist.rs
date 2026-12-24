// Copyright 2025 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::device::{ConfigSpace, Pmem, PmemError, PmemReserved};
use crate::devices::virtio::device::VirtioDeviceType;
use crate::devices::virtio::persist::{PersistError as VirtioStateError, VirtioDeviceState};
use crate::devices::virtio::pmem::{PMEM_NUM_QUEUES, PMEM_QUEUE_SIZE};
use crate::rate_limiter::RateLimiter;
use crate::rate_limiter::persist::RateLimiterState;
use crate::seccomp::BpfProgram;
use crate::snapshot::Persist;
use crate::vmm_config::pmem::PmemConfig;
use crate::vstate::memory::GuestMemoryMmap;
use crate::vstate::vm::{KvmVm, VmError};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PmemState {
    pub virtio_state: VirtioDeviceState,
    pub config_space: ConfigSpace,
    pub config: PmemConfig,
    pub rate_limiter_state: RateLimiterState,
}

#[derive(Debug)]
pub struct PmemConstructorArgs<'a> {
    pub mem: &'a GuestMemoryMmap,
    pub vm: Arc<KvmVm>,
    /// The seccomp filter of the thread that maps an ext2 device's files lazily.
    pub mapper_filter: Option<Arc<BpfProgram>>,
}

#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum PmemPersistError {
    /// Error resetting VirtIO state: {0}
    VirtioState(#[from] VirtioStateError),
    /// Error creating Pmem devie: {0}
    Pmem(#[from] PmemError),
    /// Error registering memory region: {0}
    KvmVm(#[from] VmError),
    /// Error restoring rate limiter: {0}
    RateLimiter(std::io::Error),
}

impl<'a> Persist<'a> for Pmem {
    type State = PmemState;
    type ConstructorArgs = PmemConstructorArgs<'a>;
    type Error = PmemPersistError;

    fn save(&self) -> Self::State {
        PmemState {
            virtio_state: VirtioDeviceState::from_device(self, &self.queues),
            config_space: self.guest_region.config_space,
            config: self.config.clone(),
            rate_limiter_state: self.rate_limiter.save(),
        }
    }

    fn restore(
        constructor_args: Self::ConstructorArgs,
        state: &Self::State,
    ) -> Result<Self, Self::Error> {
        Ok(Pmem::reserve_restored(constructor_args, state)?.map_files()?)
    }
}

impl Pmem {
    /// Restores a pmem device as `restore` does, with an ext2 device's files still to map
    /// (`PmemReserved::map_files`), after its region is registered with KVM.
    pub fn reserve_restored(
        constructor_args: PmemConstructorArgs<'_>,
        state: &PmemState,
    ) -> Result<PmemReserved, PmemPersistError> {
        let queues = state.virtio_state.build_queues_checked(
            constructor_args.mem,
            VirtioDeviceType::Pmem,
            PMEM_NUM_QUEUES,
            PMEM_QUEUE_SIZE,
        )?;

        let mut reserved = Pmem::reserve_with_queues(
            constructor_args.vm,
            state.config.clone(),
            queues,
            state.virtio_state.acked_features,
            Some(state.config_space),
            constructor_args.mapper_filter,
        )?;
        reserved.pmem.rate_limiter = RateLimiter::restore((), &state.rate_limiter_state)
            .map_err(PmemPersistError::RateLimiter)?;

        Ok(reserved)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::assert_matches;
    use vmm_sys_util::tempdir::TempDir;
    use vmm_sys_util::tempfile::TempFile;

    use super::*;
    use crate::devices::virtio::device::VirtioDevice;
    use crate::devices::virtio::pmem::ext2_dir::{self, Ext2DirError};
    use crate::devices::virtio::test_utils::default_mem;
    use crate::utils::u64_to_usize;
    use crate::vmm_config::pmem::PmemExt2Config;
    use crate::vstate::vm::tests::setup_vm;

    const FILE_CONTENTS: &[u8] = b"contents of a file";

    #[test]
    fn test_persistence() {
        // We create the backing file here so that it exists for the whole lifetime of the test.
        let dummy_file = TempFile::new().unwrap();
        dummy_file.as_file().set_len(0x20_0000).unwrap();
        let dummy_path = dummy_file.as_path().to_str().unwrap().to_string();
        let config = PmemConfig {
            id: "1".into(),
            path_on_host: dummy_path,
            root_device: true,
            read_only: false,
            ..Default::default()
        };
        let guest_mem = default_mem();
        let vm = Arc::new(setup_vm());
        let pmem = Pmem::new(vm.clone(), config, None).unwrap();

        // Save the block device.
        let pmem_state = pmem.save();
        let serialized_data = bitcode::serialize(&pmem_state).unwrap();
        drop(pmem);

        // Restore the block device.
        let restored_state = bitcode::deserialize(&serialized_data).unwrap();
        let restored_pmem = Pmem::restore(
            PmemConstructorArgs {
                mem: &guest_mem,
                vm: vm.clone(),
                mapper_filter: None,
            },
            &restored_state,
        )
        .unwrap();

        // Test that virtio specific fields are the same.
        assert_eq!(restored_pmem.device_type(), VirtioDeviceType::Pmem);
        assert_eq!(
            restored_pmem.avail_features(),
            pmem_state.virtio_state.avail_features
        );
        assert_eq!(
            restored_pmem.acked_features(),
            pmem_state.virtio_state.acked_features
        );
        assert!(!restored_pmem.is_activated());
        assert_eq!(restored_pmem.config, pmem_state.config);
    }

    /// A directory with a file `file` of `FILE_CONTENTS`, and a layout of it of one block group.
    pub(crate) fn ext2_dir_and_layout() -> (TempDir, TempDir) {
        let src = TempDir::new().unwrap();
        std::fs::write(src.as_path().join("file"), FILE_CONTENTS).unwrap();
        let layout = TempDir::new().unwrap();
        ext2::Builder {
            blocks_per_group: ext2_dir::BLOCKS_PER_GROUP,
            inodes_per_group: ext2_dir::INODES_PER_GROUP,
            size: ext2_dir::BLOCK_GROUP_SIZE,
            root_dir: Some(src.as_path().to_path_buf()),
            ..Default::default()
        }
        .allocate_memory()
        .unwrap()
        .build()
        .unwrap()
        .write_layout(layout.as_path())
        .unwrap();
        (src, layout)
    }

    #[test]
    fn test_persistence_ext2_layout() {
        let (src, layout) = ext2_dir_and_layout();
        let config = PmemConfig {
            id: "store".into(),
            path_on_host: src.as_path().to_str().unwrap().to_string(),
            read_only: true,
            ext2: Some(PmemExt2Config {
                layout: Some(layout.as_path().to_str().unwrap().to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let guest_mem = default_mem();
        let vm = Arc::new(setup_vm());
        let pmem = Pmem::new(vm.clone(), config, None).unwrap();

        let pmem_state = pmem.save();
        let serialized_data = bitcode::serialize(&pmem_state).unwrap();
        drop(pmem);

        let restored_state: PmemState = bitcode::deserialize(&serialized_data).unwrap();
        let restored_pmem = Pmem::restore(
            PmemConstructorArgs {
                mem: &guest_mem,
                vm: vm.clone(),
                mapper_filter: None,
            },
            &restored_state,
        )
        .unwrap();
        assert_eq!(restored_pmem.config, pmem_state.config);
        assert_eq!(
            restored_pmem.guest_region.config_space.size,
            u64::from(ext2_dir::BLOCK_GROUP_SIZE)
        );
    }

    #[test]
    fn test_restore_open_ext2_layout() {
        let (src, layout) = ext2_dir_and_layout();
        let layout = layout.as_path().to_str().unwrap().to_string();
        let config = PmemConfig {
            id: "store".into(),
            path_on_host: src.as_path().to_str().unwrap().to_string(),
            read_only: true,
            ext2: Some(PmemExt2Config {
                layout: Some(layout.clone()),
                region_size_mib: Some(2 * (ext2_dir::BLOCK_GROUP_SIZE >> 20)),
                ..Default::default()
            }),
            ..Default::default()
        };
        let guest_mem = default_mem();
        let vm = Arc::new(setup_vm());
        let mut pmem = Pmem::new(vm.clone(), config.clone(), None).unwrap();
        // Only a restore leaves a layout open.
        assert_matches!(
            pmem.name_ext2_layout(layout.clone()),
            Err(PmemError::NameExt2Layout(Ext2DirError::LayoutNotOpen))
        );
        assert_eq!(pmem.config, config);
        let mut pmem_state = pmem.save();
        drop(pmem);

        // As `PmemOverride::ext2_layout_open` does.
        pmem_state.config.ext2.as_mut().unwrap().layout = None;
        let restore = |mapper_filter| {
            Pmem::restore(
                PmemConstructorArgs {
                    mem: &guest_mem,
                    vm: vm.clone(),
                    mapper_filter,
                },
                &pmem_state,
            )
        };
        assert_matches!(
            restore(None).unwrap_err(),
            PmemPersistError::Pmem(PmemError::Ext2(Ext2DirError::OpenWithoutFilter))
        );
        let mut pmem = restore(Some(Arc::new(vec![]))).unwrap();
        assert_eq!(
            pmem.guest_region.config_space.size,
            2 * u64::from(ext2_dir::BLOCK_GROUP_SIZE)
        );
        assert!(pmem.config.ext2.as_ref().unwrap().layout_is_open());

        pmem.name_ext2_layout(layout.clone()).unwrap();
        assert_eq!(pmem.config, config);
        assert_matches!(
            pmem.name_ext2_layout(layout),
            Err(PmemError::NameExt2Layout(Ext2DirError::LayoutNotOpen))
        );
        // SAFETY: the region is mapped readable for as long as the device lives.
        let region = unsafe {
            std::slice::from_raw_parts(
                pmem.mmap.mmap_ptr as *const u8,
                u64_to_usize(pmem.mmap.mmap_len),
            )
        };
        // The file's block is somewhere in the file system.
        let (blocks, _) = region.as_chunks::<{ ext2::BLOCK_SIZE }>();
        assert!(blocks.iter().any(|block| block.starts_with(FILE_CONTENTS)));
    }

    #[test]
    fn test_restore_rejects_mismatched_config_space_size() {
        let dummy_file = TempFile::new().unwrap();
        dummy_file.as_file().set_len(0x20_0000).unwrap();
        let dummy_path = dummy_file.as_path().to_str().unwrap().to_string();
        let config = PmemConfig {
            id: "1".into(),
            path_on_host: dummy_path,
            root_device: true,
            read_only: false,
            ..Default::default()
        };
        let guest_mem = default_mem();
        let vm = Arc::new(setup_vm());
        let pmem = Pmem::new(vm.clone(), config, None).unwrap();

        let mut pmem_state = pmem.save();
        drop(pmem);

        pmem_state.config_space.size += Pmem::ALIGNMENT;

        let err = Pmem::restore(
            PmemConstructorArgs {
                mem: &guest_mem,
                vm: vm.clone(),
                mapper_filter: None,
            },
            &pmem_state,
        )
        .unwrap_err();
        assert_matches!(
            err,
            PmemPersistError::Pmem(PmemError::RestoredSizeMismatch(_, _))
        );
    }
}
