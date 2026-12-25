// Copyright 2020 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

use std::io::{Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[cfg(target_arch = "x86_64")]
use kvm_bindings::{KVM_MP_STATE_HALTED, KVM_MP_STATE_UNINITIALIZED};
use userfaultfd::{Event, FeatureFlags, UffdBuilder};
use vm_memory::GuestMemoryBackend;
#[cfg(target_arch = "aarch64")]
use vmm::arch::aarch64::regs::{Aarch64RegisterVec, KVM_REG_ARM_TIMER_CNT, TCR_EL1, TTBR1_EL1};
use vmm::arch::host_page_size;
#[cfg(target_arch = "x86_64")]
use vmm::arch::x86_64::generated::msr_index::{MSR_CSTAR, MSR_LSTAR, MSR_STAR};
use vmm::builder::{BuildMicrovmFromSnapshotError, build_and_boot_microvm, build_microvm_for_boot};
use vmm::devices::virtio::block::CacheType;
use vmm::devices::virtio::pmem::ext2_dir::{BLOCK_GROUP_SIZE, BLOCKS_PER_GROUP, INODES_PER_GROUP};
#[cfg(target_arch = "x86_64")]
use vmm::persist::RestoreVcpuCountError;
use vmm::persist::{
    GuestMemoryFromFileError, MicrovmState, MicrovmStateError, RestoreFromSnapshotError,
    RestoreFromSnapshotGuestMemoryError, VirtioDevicesState, VmInfo, snapshot_state_sanity_check,
};
use vmm::resources::VmResources;
use vmm::rpc_interface::{
    LoadSnapshotError, PrebootApiController, RuntimeApiController, VmmAction, VmmActionError,
};
use vmm::seccomp::{BpfThreadMap, get_empty_filters};
use vmm::snapshot::Snapshot;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmResources, NOISY_KERNEL_IMAGE};
use vmm::test_utils::{create_vmm, default_vmm, default_vmm_no_boot};
use vmm::vmm_config::balloon::BalloonDeviceConfig;
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::drive::BlockDeviceConfig;
use vmm::vmm_config::instance_info::{InstanceInfo, VmState};
use vmm::vmm_config::machine_config::{
    HugePageConfig, MachineConfig, MachineConfigUpdate, PrefaultRange,
};
use vmm::vmm_config::net::NetworkInterfaceConfig;
use vmm::vmm_config::pmem::{PmemConfig, PmemDeviceUpdateConfig, PmemExt2Config};
use vmm::vmm_config::snapshot::{
    CreateSnapshotParams, LoadSnapshotParams, MemBackendConfig, MemBackendType, MemPrefaultConfig,
    PmemOverride, SnapshotLoadHugePageConfig, SnapshotType,
};
use vmm::vmm_config::vsock::VsockDeviceConfig;
use vmm::vstate::memory::test_utils::into_region_ext;
use vmm::vstate::memory::{
    Bytes, GuestAddress, GuestMemoryExtension, GuestMemoryRegion, MemfdBacking,
};
use vmm::vstate::prefault::PrefaultError;
#[cfg(target_arch = "x86_64")]
use vmm::vstate::vm::NameVcpuCountError;
use vmm::{DumpCpuConfigError, EventManager, FcExitCode, Vmm};
use vmm_sys_util::tempdir::TempDir;
use vmm_sys_util::tempfile::TempFile;

#[allow(unused_mut, unused_variables)]
fn check_booted_microvm(vmm: Arc<Mutex<Vmm>>, mut evmgr: EventManager) {
    // On x86_64, the vmm should exit once its workload completes and signals the exit event.
    // On aarch64, the test kernel doesn't exit, so the vmm is force-stopped.
    #[cfg(target_arch = "x86_64")]
    evmgr.run_with_timeout(500).unwrap();
    #[cfg(target_arch = "aarch64")]
    vmm.lock().unwrap().stop(FcExitCode::Ok);

    assert_eq!(
        vmm.lock().unwrap().shutdown_exit_code(),
        Some(FcExitCode::Ok)
    );
}

#[test]
fn test_build_and_boot_microvm() {
    // Error case: no boot source configured.
    {
        let resources: VmResources = MockVmResources::new().into();
        let mut event_manager = EventManager::new().unwrap();
        let empty_seccomp_filters = get_empty_filters();

        let vmm_ret = build_and_boot_microvm(
            &InstanceInfo::default(),
            &resources,
            &mut event_manager,
            &empty_seccomp_filters,
        );
        assert_eq!(format!("{:?}", vmm_ret.err()), "Some(MissingKernelConfig)");
    }

    for pci_enabled in [false, true] {
        for memory_hotplug in [false, true] {
            let (vmm, evmgr) = create_vmm(None, false, true, pci_enabled, memory_hotplug);
            check_booted_microvm(vmm, evmgr);
        }
    }
}

#[allow(unused_mut, unused_variables)]
fn check_build_microvm(vmm: Arc<Mutex<Vmm>>, mut evmgr: EventManager) {
    // The built microVM should be in the `VmState::Paused` state here.
    assert_eq!(vmm.lock().unwrap().instance_info().state, VmState::Paused);

    // The microVM should be able to resume and exit successfully.
    // On x86_64, the vmm should exit once its workload completes and signals the exit event.
    // On aarch64, the test kernel doesn't exit, so the vmm is force-stopped.
    vmm.lock().unwrap().resume_vm().unwrap();
    #[cfg(target_arch = "x86_64")]
    evmgr.run_with_timeout(500).unwrap();
    #[cfg(target_arch = "aarch64")]
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert_eq!(
        vmm.lock().unwrap().shutdown_exit_code(),
        Some(FcExitCode::Ok)
    );
}

#[test]
fn test_build_microvm() {
    for pci_enabled in [false, true] {
        for memory_hotplug in [false, true] {
            let (vmm, evmgr) = create_vmm(None, false, false, pci_enabled, memory_hotplug);
            check_build_microvm(vmm, evmgr);
        }
    }
}

fn pause_resume_microvm(vmm: Arc<Mutex<Vmm>>) {
    let mut api_controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();

    // There's a race between this thread and the vcpu thread, but this thread
    // should be able to pause vcpu thread before it finishes running its test-binary.
    api_controller
        .handle_request(VmmAction::Pause, &mut event_manager)
        .unwrap();
    // Pausing again the microVM should not fail (microVM remains in the
    // `Paused` state).
    api_controller
        .handle_request(VmmAction::Pause, &mut event_manager)
        .unwrap();
    api_controller
        .handle_request(VmmAction::Resume, &mut event_manager)
        .unwrap();

    vmm.lock().unwrap().stop(FcExitCode::Ok);
}

#[test]
fn test_pause_resume_microvm() {
    for pci_enabled in [false, true] {
        for memory_hotplug in [false, true] {
            // Tests that pausing and resuming a microVM work as expected.
            let (vmm, _) = create_vmm(None, false, true, pci_enabled, memory_hotplug);

            pause_resume_microvm(vmm);
        }
    }
}

#[test]
#[cfg(target_arch = "x86_64")]
fn test_dirty_bitmap_success() {
    let (vmm, _) = vmm::test_utils::dirty_tracking_vmm(Some(NOISY_KERNEL_IMAGE));
    let take = || {
        vmm.lock()
            .unwrap()
            .vm
            .as_kvm()
            .unwrap()
            .take_dirty_bitmap()
            .unwrap()
    };
    // Clears the pages dirtied while booting, so the next take only holds the running guest's.
    take();
    thread::sleep(Duration::from_millis(100));
    let num_dirty_pages: u32 = take().iter().flatten().map(|word| word.count_ones()).sum();
    assert!(num_dirty_pages > 0);
    vmm.lock().unwrap().stop(FcExitCode::Ok);
}

#[test]
fn test_discard_range_on_memfd_notifies_uffd() {
    let page_size = host_page_size();
    let mem = into_region_ext(
        MemfdBacking::new(2 * page_size as u64, HugePageConfig::None)
            .unwrap()
            .allocate(
                &[(GuestAddress(0), 2 * page_size)],
                false,
                HugePageConfig::None,
            )
            .unwrap(),
    );
    mem.write(&vec![1; 2 * page_size], GuestAddress(0)).unwrap();
    let region = mem.iter().next().unwrap();
    let host_addr = region.as_ptr() as usize;
    let uffd = UffdBuilder::new()
        .close_on_exec(true)
        .non_blocking(true)
        .require_features(FeatureFlags::EVENT_REMOVE | FeatureFlags::MISSING_SHMEM)
        .create()
        .unwrap();
    uffd.register(region.as_ptr().cast(), 2 * page_size)
        .unwrap();

    // Discard waits for the REMOVE event to be read. The handler owns uffd so a panic
    // closes it and unblocks discard.
    thread::scope(|scope| {
        let handler = scope.spawn(move || {
            let mut pollfd = libc::pollfd {
                fd: uffd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pollfd is a valid array of one initialized pollfd.
            assert_eq!(unsafe { libc::poll(&mut pollfd, 1, 5000) }, 1);
            match uffd.read_event().unwrap().unwrap() {
                Event::Remove { start, end } => {
                    assert_eq!(start as usize, host_addr + page_size);
                    assert_eq!(end as usize, host_addr + 2 * page_size);
                }
                event => panic!("unexpected UFFD event: {event:?}"),
            }
        });
        mem.discard_range(GuestAddress(page_size as u64), page_size)
            .unwrap();
        handler.join().unwrap();
    });
    assert_eq!(
        region
            .file_offset()
            .unwrap()
            .file()
            .metadata()
            .unwrap()
            .blocks()
            * 512,
        page_size as u64
    );
}

#[test]
fn test_disallow_snapshots_without_pausing() {
    let (vmm, _) = default_vmm(Some(NOISY_KERNEL_IMAGE));
    let vm_info = VmInfo {
        mem_size_mib: 1u64,
        ..Default::default()
    };

    // Verify snapshotting while running is not allowed.
    assert!(matches!(
        vmm.lock().unwrap().can_snapshot(SnapshotType::Full),
        Err(MicrovmStateError::NotAllowed(_))
    ));

    // Pause microVM.
    vmm.lock().unwrap().pause_vm().unwrap();
    // It is now allowed.
    vmm.lock()
        .unwrap()
        .can_snapshot(SnapshotType::Full)
        .unwrap();
    vmm.lock().unwrap().save_state(&vm_info).unwrap();
    // Stop.
    vmm.lock().unwrap().stop(FcExitCode::Ok);
}

#[test]
fn test_disallow_dump_cpu_config_without_pausing() {
    let (vmm, _) = default_vmm_no_boot(Some(NOISY_KERNEL_IMAGE));

    // This call should succeed since the microVM is in the paused state before boot.
    vmm.lock().unwrap().dump_cpu_config().unwrap();

    // Boot the microVM.
    vmm.lock().unwrap().resume_vm().unwrap();

    // Verify this call is not allowed while running.
    assert!(matches!(
        vmm.lock().unwrap().dump_cpu_config(),
        Err(DumpCpuConfigError::NotAllowed(_))
    ));

    // Stop the microVM.
    vmm.lock().unwrap().stop(FcExitCode::Ok);
}

fn verify_create_snapshot(
    is_diff: bool,
    pci_enabled: bool,
    memory_hotplug: bool,
) -> (TempFile, TempFile) {
    let snapshot_file = TempFile::new().unwrap();
    let memory_file = TempFile::new().unwrap();

    let (vmm, _) = create_vmm(
        Some(NOISY_KERNEL_IMAGE),
        is_diff,
        true,
        pci_enabled,
        memory_hotplug,
    );

    let vm_info = VmInfo::from(&*vmm.lock().unwrap());
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();

    // Be sure that the microVM is running.
    thread::sleep(Duration::from_millis(200));

    // Pause microVM.
    controller
        .handle_request(VmmAction::Pause, &mut event_manager)
        .unwrap();

    // Create snapshot.
    let snapshot_type = match is_diff {
        true => SnapshotType::Diff,
        false => SnapshotType::Full,
    };
    let snapshot_params = CreateSnapshotParams {
        snapshot_type,
        snapshot_path: snapshot_file.as_path().to_path_buf(),
        mem_file_path: memory_file.as_path().to_path_buf(),
        sync_snapshot_files: true,
    };

    controller
        .handle_request(
            VmmAction::CreateSnapshot(snapshot_params),
            &mut event_manager,
        )
        .unwrap();

    vmm.lock().unwrap().stop(FcExitCode::Ok);

    // Check that we can deserialize the microVM state from `snapshot_file`.
    let restored_microvm_state: MicrovmState =
        Snapshot::load(&mut snapshot_file.as_file()).unwrap().data;

    assert_eq!(restored_microvm_state.vm_info, vm_info);

    // Verify deserialized data.
    // The default vmm has no devices and one vCPU.
    match &restored_microvm_state.device_states.virtio_state {
        VirtioDevicesState::Mmio(state) => {
            assert!(!pci_enabled);
            assert_eq!(state.block_devices.len(), 0);
            assert_eq!(state.net_devices.len(), 0);
            assert!(state.vsock_device.is_none());
        }
        VirtioDevicesState::Pci(state) => {
            assert!(pci_enabled);
            assert_eq!(state.virtio_devices.block_devices.len(), 0);
            assert_eq!(state.virtio_devices.net_devices.len(), 0);
            assert!(state.virtio_devices.vsock_device.is_none());
        }
    }
    assert_eq!(restored_microvm_state.vcpu_states.len(), 1);

    (snapshot_file, memory_file)
}

fn verify_load_snapshot(
    snapshot_file: TempFile,
    memory_file: TempFile,
    huge_pages: SnapshotLoadHugePageConfig,
) {
    let expected_huge_pages = huge_pages.resolve(HugePageConfig::None);
    let mut event_manager = EventManager::new().unwrap();
    let empty_seccomp_filters = get_empty_filters();
    let mut vm_resources = VmResources::default();

    let mut preboot_api_controller = PrebootApiController::new(
        &empty_seccomp_filters,
        InstanceInfo::default(),
        &mut vm_resources,
        &mut event_manager,
    );

    preboot_api_controller
        .handle_preboot_request(VmmAction::LoadSnapshot(LoadSnapshotParams {
            snapshot_path: snapshot_file.as_path().to_path_buf(),
            mem_backend: MemBackendConfig {
                backend_path: memory_file.as_path().to_path_buf(),
                backend_type: MemBackendType::File,
            },
            track_dirty_pages: false,
            resume_vm: true,
            network_overrides: vec![],
            vsock_override: None,
            drive_overrides: vec![],
            pmem_overrides: vec![],
            clock_realtime: false,
            mem_prefault: None,
            vcpu_count: None,
            vcpu_count_open: false,
            huge_pages,
        }))
        .unwrap();

    let vmm = preboot_api_controller.built_vmm.take().unwrap();

    {
        let vmm = vmm.lock().unwrap();
        assert_eq!(vmm.instance_info.state, VmState::Running);
        assert_eq!(vmm.machine_config.huge_pages, expected_huge_pages);
        // The machine configuration reports the backend of the restore.
        assert_eq!(
            vmm.machine_config.mem_backend,
            Some(MemBackendConfig {
                backend_path: memory_file.as_path().to_path_buf(),
                backend_type: MemBackendType::File,
            })
        );
    }
    vmm.lock().unwrap().stop(FcExitCode::Ok);
}

#[test]
fn test_create_and_load_snapshot() {
    for diff_snap in [false, true] {
        for pci_enabled in [false, true] {
            for memory_hotplug in [false, true] {
                // Create snapshot.
                let (snapshot_file, memory_file) =
                    verify_create_snapshot(diff_snap, pci_enabled, memory_hotplug);
                // Create a new microVm from snapshot. This only tests code-level logic; it verifies
                // that a microVM can be built with no errors from given snapshot.
                // It does _not_ verify that the guest is actually restored properly. We're using
                // python integration tests for that.
                verify_load_snapshot(
                    snapshot_file,
                    memory_file,
                    SnapshotLoadHugePageConfig::Snapshot,
                );
            }
        }
    }
}

/// Register IDs saved for the first vCPU, in snapshot order.
fn saved_vcpu_register_ids(microvm_state: &MicrovmState) -> Vec<u64> {
    let vcpu_state = &microvm_state.vcpu_states[0];
    #[cfg(target_arch = "x86_64")]
    {
        vcpu_state
            .saved_msrs
            .iter()
            .flat_map(|msrs| msrs.as_slice())
            .map(|entry| u64::from(entry.index))
            .collect()
    }
    #[cfg(target_arch = "aarch64")]
    {
        vcpu_state.regs.iter().map(|reg| reg.id).collect()
    }
}

#[cfg(target_arch = "x86_64")]
const REMOVED_REGISTER_ID: u64 = MSR_STAR as u64;
#[cfg(target_arch = "aarch64")]
const REMOVED_REGISTER_ID: u64 = TTBR1_EL1;

/// Removes a host register and changes the order of the remaining registers on every vCPU.
fn remove_and_reorder_saved_vcpu_registers(microvm_state: &mut MicrovmState) {
    for vcpu_state in &mut microvm_state.vcpu_states {
        #[cfg(target_arch = "x86_64")]
        {
            let mut lstar = None;
            let mut cstar = None;
            for msrs in &mut vcpu_state.saved_msrs {
                msrs.retain(|entry| entry.index != MSR_STAR);
                for entry in msrs.as_mut_slice() {
                    match entry.index {
                        MSR_LSTAR => lstar = Some(entry),
                        MSR_CSTAR => cstar = Some(entry),
                        _ => {}
                    }
                }
            }
            std::mem::swap(lstar.unwrap(), cstar.unwrap());
        }
        #[cfg(target_arch = "aarch64")]
        {
            let mut regs = Aarch64RegisterVec::default();
            let mut tcr = None;
            for reg in vcpu_state.regs.iter() {
                match reg.id {
                    TTBR1_EL1 => {}
                    TCR_EL1 => tcr = Some(reg),
                    _ => regs.push(reg),
                }
            }
            regs.push(tcr.unwrap());
            vcpu_state.regs = regs;
        }
    }
}

/// Takes a full snapshot of a paused microVM. Returns the saved state and the memory file.
fn snapshot_paused_microvm(
    vmm: &Arc<Mutex<Vmm>>,
    event_manager: &mut EventManager,
) -> (MicrovmState, TempFile) {
    let snapshot_file = TempFile::new().unwrap();
    let memory_file = TempFile::new().unwrap();
    RuntimeApiController::new(vmm.clone())
        .handle_request(
            VmmAction::CreateSnapshot(CreateSnapshotParams {
                snapshot_type: SnapshotType::Full,
                snapshot_path: snapshot_file.as_path().to_path_buf(),
                mem_file_path: memory_file.as_path().to_path_buf(),
                sync_snapshot_files: true,
            }),
            event_manager,
        )
        .unwrap();
    let microvm_state = Snapshot::load(&mut snapshot_file.as_file()).unwrap().data;
    (microvm_state, memory_file)
}

/// Loads a snapshot without resuming the microVM.
fn load_paused_microvm(
    snapshot_file: &TempFile,
    memory_file: &TempFile,
    event_manager: &mut EventManager,
) -> Arc<Mutex<Vmm>> {
    let empty_seccomp_filters = get_empty_filters();
    let mut vm_resources = VmResources::default();
    let mut preboot_controller = PrebootApiController::new(
        &empty_seccomp_filters,
        InstanceInfo::default(),
        &mut vm_resources,
        event_manager,
    );
    preboot_controller
        .handle_preboot_request(VmmAction::LoadSnapshot(LoadSnapshotParams {
            snapshot_path: snapshot_file.as_path().to_path_buf(),
            mem_backend: MemBackendConfig {
                backend_path: memory_file.as_path().to_path_buf(),
                backend_type: MemBackendType::File,
            },
            track_dirty_pages: false,
            resume_vm: false,
            network_overrides: vec![],
            vsock_override: None,
            drive_overrides: vec![],
            pmem_overrides: vec![],
            clock_realtime: false,
            mem_prefault: None,
            vcpu_count: None,
            vcpu_count_open: false,
            huge_pages: SnapshotLoadHugePageConfig::Snapshot,
        }))
        .unwrap();
    preboot_controller.built_vmm.take().unwrap()
}

#[test]
fn test_snapshot_keeps_restored_vcpu_register_set() {
    let (vmm, mut event_manager) = default_vmm(Some(NOISY_KERNEL_IMAGE));
    RuntimeApiController::new(vmm.clone())
        .handle_request(VmmAction::Pause, &mut event_manager)
        .unwrap();
    let (mut microvm_state, memory_file) = snapshot_paused_microvm(&vmm, &mut event_manager);
    vmm.lock().unwrap().stop(FcExitCode::Ok);

    let mut host_register_ids = saved_vcpu_register_ids(&microvm_state);
    assert!(host_register_ids.contains(&REMOVED_REGISTER_ID));
    remove_and_reorder_saved_vcpu_registers(&mut microvm_state);
    let edited_register_ids = saved_vcpu_register_ids(&microvm_state);
    assert!(!edited_register_ids.contains(&REMOVED_REGISTER_ID));
    // Keeping the edited set in the host's order must not pass.
    host_register_ids.retain(|&id| id != REMOVED_REGISTER_ID);
    assert_ne!(edited_register_ids, host_register_ids);

    let snapshot_file = TempFile::new().unwrap();
    Snapshot::new(&microvm_state)
        .save(&mut snapshot_file.as_file())
        .unwrap();

    let mut event_manager = EventManager::new().unwrap();
    let vmm = load_paused_microvm(&snapshot_file, &memory_file, &mut event_manager);
    // Taking a snapshot must leave the restored set in place for the next one.
    for _ in 0..2 {
        let (microvm_state, _) = snapshot_paused_microvm(&vmm, &mut event_manager);
        assert_eq!(saved_vcpu_register_ids(&microvm_state), edited_register_ids);
    }
    vmm.lock().unwrap().stop(FcExitCode::Ok);
}

/// Guest counter saved for the first vCPU: the TSC on x86_64, the virtual counter on aarch64.
fn saved_guest_counter(microvm_state: &MicrovmState) -> u64 {
    let vcpu_state = &microvm_state.vcpu_states[0];
    #[cfg(target_arch = "x86_64")]
    {
        vcpu_state.tsc_state().unwrap().tsc
    }
    #[cfg(target_arch = "aarch64")]
    {
        vcpu_state
            .regs
            .iter()
            .find(|reg| reg.id == KVM_REG_ARM_TIMER_CNT)
            .unwrap()
            .value::<u64, 8>()
    }
}

#[test]
fn test_paused_load_hides_pause_from_guest() {
    const PAUSE: Duration = Duration::from_secs(2);

    let (vmm, mut event_manager) = default_vmm(Some(NOISY_KERNEL_IMAGE));
    vmm.lock().unwrap().pause_vm().unwrap();
    let (microvm_state, memory_file) = snapshot_paused_microvm(&vmm, &mut event_manager);
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    let saved = saved_guest_counter(&microvm_state);

    let snapshot_file = TempFile::new().unwrap();
    Snapshot::new(&microvm_state)
        .save(&mut snapshot_file.as_file())
        .unwrap();
    let mut event_manager = EventManager::new().unwrap();
    let vmm = load_paused_microvm(&snapshot_file, &memory_file, &mut event_manager);
    let mut vmm = vmm.lock().unwrap();
    let guest_counter =
        |vmm: &mut Vmm| saved_guest_counter(&vmm.save_state(&microvm_state.vm_info).unwrap());

    // A snapshot taken before the first resume keeps the guest time of the loaded one.
    thread::sleep(PAUSE);
    assert_eq!(guest_counter(&mut vmm), saved);

    // The first resume takes the guest back to that time.
    vmm.resume_vm().unwrap();
    vmm.pause_vm().unwrap();
    let resumed = guest_counter(&mut vmm);

    // The counter runs on while the vCPUs are paused, so a second pause gives the length of the
    // first one in guest ticks.
    thread::sleep(PAUSE);
    let later = guest_counter(&mut vmm);
    vmm.stop(FcExitCode::Ok);

    let (hidden, visible) = (resumed - saved, later - resumed);
    assert!(
        hidden < visible / 2,
        "guest counter ran {hidden} ticks across the paused load, {visible} across a later pause"
    );
}

#[test]
#[cfg(target_arch = "x86_64")]
fn test_short_paused_load_keeps_guest_clocks_in_step() {
    // A pause this short is the hard one for hosts that do not expose the TSC offset: KVM takes a
    // write to the TSC within a second of where it runs as a request to synchronize the vCPUs,
    // while it always takes one to the kvmclock.
    const PAUSE: Duration = Duration::from_millis(500);
    let kvmclock = |vmm: &Vmm| vmm.vm.as_kvm().unwrap().fd().get_clock().unwrap().clock;

    let (vmm, mut event_manager) = default_vmm(Some(NOISY_KERNEL_IMAGE));
    vmm.lock().unwrap().pause_vm().unwrap();
    let saved_kvmclock = kvmclock(&vmm.lock().unwrap());
    let (microvm_state, memory_file) = snapshot_paused_microvm(&vmm, &mut event_manager);
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    let saved_tsc = saved_guest_counter(&microvm_state);

    let snapshot_file = TempFile::new().unwrap();
    Snapshot::new(&microvm_state)
        .save(&mut snapshot_file.as_file())
        .unwrap();
    let mut event_manager = EventManager::new().unwrap();
    let vmm = load_paused_microvm(&snapshot_file, &memory_file, &mut event_manager);
    let mut vmm = vmm.lock().unwrap();

    thread::sleep(PAUSE);
    vmm.resume_vm().unwrap();
    vmm.pause_vm().unwrap();
    let resumed = vmm.save_state(&microvm_state.vm_info).unwrap();
    let kvmclock_ns = kvmclock(&vmm) - saved_kvmclock;
    vmm.stop(FcExitCode::Ok);

    // Both guest clocks went back to the snapshot, so they ran equally far since.
    let tsc_khz = u64::from(resumed.vcpu_states[0].tsc_khz.unwrap());
    let tsc_ns = (saved_guest_counter(&resumed) - saved_tsc) * 1_000_000 / tsc_khz;
    assert!(
        Duration::from_nanos(tsc_ns.abs_diff(kvmclock_ns)) < PAUSE / 2,
        "guest TSC ran {tsc_ns} ns since the snapshot, kvmclock {kvmclock_ns} ns"
    );
}

#[test]
fn test_load_snapshot_huge_pages_override() {
    let (snapshot_file, memory_file) = verify_create_snapshot(false, false, false);

    verify_load_snapshot(
        snapshot_file,
        memory_file,
        SnapshotLoadHugePageConfig::Transparent,
    );
}

#[test]
fn test_load_snapshot_rejects_hugetlbfs_with_file_backend() {
    let (snapshot_file, memory_file) = verify_create_snapshot(false, false, false);
    let mut event_manager = EventManager::new().unwrap();
    let empty_seccomp_filters = get_empty_filters();
    let mut vm_resources = VmResources::default();
    let mut preboot_api_controller = PrebootApiController::new(
        &empty_seccomp_filters,
        InstanceInfo::default(),
        &mut vm_resources,
        &mut event_manager,
    );

    let error = preboot_api_controller
        .handle_preboot_request(VmmAction::LoadSnapshot(LoadSnapshotParams {
            snapshot_path: snapshot_file.as_path().to_path_buf(),
            mem_backend: MemBackendConfig {
                backend_path: memory_file.as_path().to_path_buf(),
                backend_type: MemBackendType::File,
            },
            track_dirty_pages: false,
            resume_vm: false,
            network_overrides: vec![],
            vsock_override: None,
            drive_overrides: vec![],
            pmem_overrides: vec![],
            clock_realtime: false,
            mem_prefault: None,
            vcpu_count: None,
            vcpu_count_open: false,
            huge_pages: SnapshotLoadHugePageConfig::Hugetlbfs2M,
        }))
        .unwrap_err();

    assert!(matches!(
        error,
        VmmActionError::LoadSnapshot(LoadSnapshotError::RestoreFromSnapshot(
            RestoreFromSnapshotError::GuestMemory(RestoreFromSnapshotGuestMemoryError::File(
                GuestMemoryFromFileError::HugetlbfsSnapshot
            ))
        ))
    ));
}

/// Loads a snapshot of two vCPUs, the second of which has the given `mp_state`, with `vcpu_count`
/// and `vcpu_count_open`.
#[cfg(target_arch = "x86_64")]
fn load_two_vcpus(
    second_mp_state: u32,
    vcpu_count: Option<u16>,
    vcpu_count_open: bool,
) -> Result<(Arc<Mutex<Vmm>>, EventManager), RestoreFromSnapshotError> {
    let (vmm, mut event_manager) = default_vmm(Some(NOISY_KERNEL_IMAGE));
    RuntimeApiController::new(vmm.clone())
        .handle_request(VmmAction::Pause, &mut event_manager)
        .unwrap();
    let (mut microvm_state, memory_file) = snapshot_paused_microvm(&vmm, &mut event_manager);
    // The state cannot be cloned; that of a second snapshot is the same.
    let (mut second, _) = snapshot_paused_microvm(&vmm, &mut event_manager);
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    let mut second = second.vcpu_states.remove(0);
    second.mp_state.mp_state = second_mp_state;
    microvm_state.vcpu_states.push(second);
    let snapshot_file = TempFile::new().unwrap();
    Snapshot::new(&microvm_state)
        .save(&mut snapshot_file.as_file())
        .unwrap();

    let empty_seccomp_filters = get_empty_filters();
    let mut vm_resources = VmResources::default();
    let mut preboot_controller = PrebootApiController::new(
        &empty_seccomp_filters,
        InstanceInfo::default(),
        &mut vm_resources,
        &mut event_manager,
    );
    let result =
        preboot_controller.handle_preboot_request(VmmAction::LoadSnapshot(LoadSnapshotParams {
            snapshot_path: snapshot_file.as_path().to_path_buf(),
            mem_backend: MemBackendConfig {
                backend_path: memory_file.as_path().to_path_buf(),
                backend_type: MemBackendType::File,
            },
            track_dirty_pages: false,
            resume_vm: false,
            network_overrides: vec![],
            vsock_override: None,
            drive_overrides: vec![],
            pmem_overrides: vec![],
            clock_realtime: false,
            mem_prefault: None,
            vcpu_count,
            vcpu_count_open,
            huge_pages: SnapshotLoadHugePageConfig::Snapshot,
        }));
    match result {
        Ok(_) => {}
        Err(VmmActionError::LoadSnapshot(LoadSnapshotError::RestoreFromSnapshot(err))) => {
            return Err(err);
        }
        Err(err) => panic!("{err}"),
    }
    let vmm = preboot_controller.built_vmm.take().unwrap();
    Ok((vmm, event_manager))
}

/// Ends the paused microVM. Returns how many vCPUs its configuration and a snapshot of it have.
#[cfg(target_arch = "x86_64")]
fn end_and_count_vcpus(vmm: &Arc<Mutex<Vmm>>, event_manager: &mut EventManager) -> usize {
    let configured = usize::from(vmm.lock().unwrap().machine_config.vcpu_count);
    let (microvm_state, _) = snapshot_paused_microvm(vmm, event_manager);
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert_eq!(microvm_state.vcpu_states.len(), configured);
    configured
}

/// Loads a snapshot as `load_two_vcpus`. Returns how many vCPUs the restored microVM has.
#[cfg(target_arch = "x86_64")]
fn restore_some_vcpus(
    second_mp_state: u32,
    vcpu_count: Option<u16>,
) -> Result<usize, RestoreFromSnapshotError> {
    let (vmm, mut event_manager) = load_two_vcpus(second_mp_state, vcpu_count, false)?;
    Ok(end_and_count_vcpus(&vmm, &mut event_manager))
}

#[cfg(target_arch = "x86_64")]
#[test]
fn test_load_snapshot_with_open_vcpu_count() {
    let name = |vcpu_count| {
        VmmAction::UpdateMachineConfiguration(MachineConfigUpdate {
            vcpu_count: Some(vcpu_count),
            ..Default::default()
        })
    };
    let running_vcpus = |vmm: &Arc<Mutex<Vmm>>| {
        vmm.lock()
            .unwrap()
            .vm
            .as_kvm()
            .unwrap()
            .vcpus_handles()
            .len()
    };

    for (vcpu_count, name_while_running) in [(1, true), (2, true), (1, false), (2, false)] {
        let (vmm, mut event_manager) =
            load_two_vcpus(KVM_MP_STATE_UNINITIALIZED, None, true).unwrap();
        let mut controller = RuntimeApiController::new(vmm.clone());
        let mut request = |action| controller.handle_request(action, &mut event_manager);

        // The second one is held back, also after a pause.
        assert_eq!(running_vcpus(&vmm), 1);
        if name_while_running {
            request(VmmAction::Resume).unwrap();
            request(VmmAction::Pause).unwrap();
            request(VmmAction::Resume).unwrap();
            assert_eq!(running_vcpus(&vmm), 1);
        }

        for refused in [0, 3] {
            assert!(matches!(
                request(name(refused)),
                Err(VmmActionError::NameVcpuCount(
                    NameVcpuCountError::OutOfRange {
                        started: 1,
                        restored: 2,
                        ..
                    }
                ))
            ));
        }
        // Nothing else of the configuration.
        let more = MachineConfigUpdate {
            vcpu_count: Some(1),
            smt: Some(false),
            ..Default::default()
        };
        assert!(matches!(
            request(VmmAction::UpdateMachineConfiguration(more)),
            Err(VmmActionError::OperationNotSupportedPostBoot)
        ));

        request(name(vcpu_count)).unwrap();
        assert_eq!(running_vcpus(&vmm), usize::from(vcpu_count));
        // Named once and for all.
        assert!(matches!(
            request(name(2)),
            Err(VmmActionError::OperationNotSupportedPostBoot)
        ));
        if name_while_running {
            request(VmmAction::Pause).unwrap();
        } else {
            // Restores the clocks of those that are left.
            request(VmmAction::Resume).unwrap();
            request(VmmAction::Pause).unwrap();
        }
        assert_eq!(
            end_and_count_vcpus(&vmm, &mut event_manager),
            usize::from(vcpu_count)
        );
    }

    // No snapshot while it is open, and its end ends the vCPU held back.
    let (vmm, _event_manager) = load_two_vcpus(KVM_MP_STATE_UNINITIALIZED, None, true).unwrap();
    let err = vmm.lock().unwrap().can_snapshot(SnapshotType::Full);
    assert!(
        matches!(&err, Err(MicrovmStateError::NotAllowed(why)) if why.contains("still open")),
        "{err:?}"
    );
    vmm.lock().unwrap().stop(FcExitCode::Ok);

    // One the guest has started is not held back, nor can it be left out.
    let (vmm, mut event_manager) = load_two_vcpus(KVM_MP_STATE_HALTED, None, true).unwrap();
    assert_eq!(running_vcpus(&vmm), 2);
    let mut controller = RuntimeApiController::new(vmm.clone());
    assert!(matches!(
        controller.handle_request(name(1), &mut event_manager),
        Err(VmmActionError::NameVcpuCount(
            NameVcpuCountError::OutOfRange { started: 2, .. }
        ))
    ));
    controller
        .handle_request(name(2), &mut event_manager)
        .unwrap();
    assert_eq!(end_and_count_vcpus(&vmm, &mut event_manager), 2);

    assert!(matches!(
        load_two_vcpus(KVM_MP_STATE_UNINITIALIZED, Some(1), true),
        Err(RestoreFromSnapshotError::VcpuCount(
            RestoreVcpuCountError::GivenAndOpen
        ))
    ));
}

#[cfg(target_arch = "x86_64")]
#[test]
fn test_load_snapshot_with_fewer_vcpus() {
    assert_eq!(
        restore_some_vcpus(KVM_MP_STATE_UNINITIALIZED, Some(1)).unwrap(),
        1
    );
    assert_eq!(
        restore_some_vcpus(KVM_MP_STATE_UNINITIALIZED, Some(2)).unwrap(),
        2
    );
    assert_eq!(
        restore_some_vcpus(KVM_MP_STATE_UNINITIALIZED, None).unwrap(),
        2
    );
    // One the guest has started is only restored, never left out.
    assert_eq!(restore_some_vcpus(KVM_MP_STATE_HALTED, Some(2)).unwrap(), 2);
    let refusals = [
        (KVM_MP_STATE_HALTED, 1, RestoreVcpuCountError::Started(1)),
        (
            KVM_MP_STATE_UNINITIALIZED,
            0,
            RestoreVcpuCountError::OutOfRange {
                requested: 0,
                saved: 2,
            },
        ),
        (
            KVM_MP_STATE_UNINITIALIZED,
            3,
            RestoreVcpuCountError::OutOfRange {
                requested: 3,
                saved: 2,
            },
        ),
    ];
    for (second_mp_state, vcpu_count, expected) in refusals {
        match restore_some_vcpus(second_mp_state, Some(vcpu_count)) {
            Err(RestoreFromSnapshotError::VcpuCount(err)) => assert_eq!(err, expected),
            other => panic!("{other:?}"),
        }
    }
}

/// Loads a snapshot with `mem_prefault`, without resuming the microVM.
fn load_with_prefault(
    snapshot_file: &TempFile,
    mem_backend: MemBackendConfig,
    track_dirty_pages: bool,
    mem_prefault: MemPrefaultConfig,
) -> Result<Arc<Mutex<Vmm>>, RestoreFromSnapshotError> {
    let mut event_manager = EventManager::new().unwrap();
    let empty_seccomp_filters = get_empty_filters();
    let mut vm_resources = VmResources::default();
    let mut preboot_api_controller = PrebootApiController::new(
        &empty_seccomp_filters,
        InstanceInfo::default(),
        &mut vm_resources,
        &mut event_manager,
    );
    let result = preboot_api_controller.handle_preboot_request(VmmAction::LoadSnapshot(
        LoadSnapshotParams {
            snapshot_path: snapshot_file.as_path().to_path_buf(),
            mem_backend,
            track_dirty_pages,
            resume_vm: false,
            network_overrides: vec![],
            vsock_override: None,
            drive_overrides: vec![],
            pmem_overrides: vec![],
            clock_realtime: false,
            mem_prefault: Some(mem_prefault),
            vcpu_count: None,
            vcpu_count_open: false,
            huge_pages: SnapshotLoadHugePageConfig::Snapshot,
        },
    ));
    match result {
        Ok(_) => Ok(preboot_api_controller.built_vmm.take().unwrap()),
        Err(VmmActionError::LoadSnapshot(LoadSnapshotError::RestoreFromSnapshot(err))) => Err(err),
        Err(err) => panic!("{err}"),
    }
}

/// How many of the `len` bytes' pages of guest memory from `start` on are mapped in this process.
fn present_pages(vmm: &Arc<Mutex<Vmm>>, start: u64, len: usize) -> usize {
    let vmm = vmm.lock().unwrap();
    let addr = vmm
        .vm
        .as_kvm()
        .unwrap()
        .guest_memory()
        .get_host_address(GuestAddress(start))
        .unwrap() as usize;
    let page = host_page_size();
    let mut entries = vec![0u8; len / page * 8];
    std::fs::File::open("/proc/self/pagemap")
        .unwrap()
        .read_exact_at(&mut entries, (addr / page * 8) as u64)
        .unwrap();
    let (entries, _) = entries.as_chunks();
    // Bit 63: present.
    entries
        .iter()
        .filter(|entry| u64::from_ne_bytes(**entry) >> 63 != 0)
        .count()
}

#[test]
fn test_load_snapshot_with_prefault() {
    const MIB: usize = 1 << 20;
    let (snapshot_file, memory_file) = verify_create_snapshot(false, false, false);
    snapshot_file.as_file().seek(SeekFrom::Start(0)).unwrap();
    let microvm_state: MicrovmState = Snapshot::load(&mut snapshot_file.as_file()).unwrap().data;
    let ram_start = microvm_state.vm_state.memory.regions[0].base_address;
    // A range of whole MiB, counted from the start of guest RAM.
    let range = |start_mib: u64, size_mib: u64| PrefaultRange {
        start_kib: ram_start / 1024 + start_mib * 1024,
        size_kib: size_mib * 1024,
    };
    let backend = |backend_type| MemBackendConfig {
        backend_path: memory_file.as_path().to_path_buf(),
        backend_type,
    };

    for track_dirty_pages in [false, true] {
        let vmm = load_with_prefault(
            &snapshot_file,
            backend(MemBackendType::File),
            track_dirty_pages,
            MemPrefaultConfig {
                write: vec![range(0, 1), range(4, 2)],
                read: vec![range(1, 1)],
            },
        )
        .unwrap();
        let pages = MIB / host_page_size();
        assert_eq!(present_pages(&vmm, ram_start, 2 * MIB), 2 * pages);
        assert_eq!(
            present_pages(&vmm, ram_start + (4 << 20), 2 * MIB),
            2 * pages
        );

        // KVM has mapped them too: it logs a page as dirty when it maps it writable. (Not on
        // arm64, where it maps pages read-only ahead of a write while it logs.)
        #[cfg(target_arch = "x86_64")]
        if track_dirty_pages {
            let vmm = vmm.lock().unwrap();
            let vm = vmm.vm.as_kvm().unwrap();
            let capability = u64::from(kvm_bindings::KVM_CAP_PRE_FAULT_MEMORY);
            if vm.kvm().fd.check_extension_raw(capability) != 0 {
                let dirty = &vm.take_dirty_bitmap().unwrap()[0];
                let is_dirty = |page: usize| dirty[page / 64] & (1 << (page % 64)) != 0;
                assert!((0..pages).chain(4 * pages..6 * pages).all(is_dirty));
                assert!(!(pages..2 * pages).any(is_dirty));
            }
        }
        vmm.lock().unwrap().stop(FcExitCode::Ok);
    }

    // A range outside guest memory, in either list.
    let outside = range(1 << 20, 1);
    for (write, read) in [(vec![outside], vec![]), (vec![], vec![outside])] {
        let error = load_with_prefault(
            &snapshot_file,
            backend(MemBackendType::File),
            false,
            MemPrefaultConfig { write, read },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            RestoreFromSnapshotError::Build(BuildMicrovmFromSnapshotError::Prefault(
                PrefaultError::InvalidRange(range)
            )) if range == outside
        ));
    }

    // A page fault handler's memory.
    for backend_type in [MemBackendType::Uffd, MemBackendType::SharedMemfd] {
        let error = load_with_prefault(
            &snapshot_file,
            backend(backend_type),
            false,
            MemPrefaultConfig::default(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            RestoreFromSnapshotError::PrefaultWithoutFile
        ));
    }
}

#[test]
fn test_load_snapshot_with_open_ext2_layout() {
    // A directory, and two layouts of it: one for the snapshot, one to name after the restore.
    let store = TempDir::new().unwrap();
    std::fs::write(store.as_path().join("file"), b"contents").unwrap();
    let write_layout = || {
        let layout = TempDir::new().unwrap();
        ext2::Builder {
            blocks_per_group: BLOCKS_PER_GROUP,
            inodes_per_group: INODES_PER_GROUP,
            size: BLOCK_GROUP_SIZE,
            root_dir: Some(store.as_path().to_path_buf()),
            ..Default::default()
        }
        .allocate_memory()
        .unwrap()
        .build()
        .unwrap()
        .write_layout(layout.as_path())
        .unwrap();
        layout
    };
    let path = |dir: &TempDir| dir.as_path().to_str().unwrap().to_string();
    let (snapshot_layout, named_layout) = (write_layout(), write_layout());

    let boot_source = MockBootSourceConfig::new().with_default_boot_args();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot_source.into())
        .into();
    resources
        .build_pmem_device(PmemConfig {
            id: "store".to_string(),
            path_on_host: path(&store),
            read_only: true,
            ext2: Some(PmemExt2Config {
                layout: Some(path(&snapshot_layout)),
                region_size_mib: Some(2 * (BLOCK_GROUP_SIZE >> 20)),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let mut event_manager = EventManager::new().unwrap();
    // Built paused, and never resumed: the test kernel would exit.
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut event_manager,
        &get_empty_filters(),
    )
    .unwrap();

    let snapshot_file = TempFile::new().unwrap();
    let memory_file = TempFile::new().unwrap();
    let create_snapshot = || {
        VmmAction::CreateSnapshot(CreateSnapshotParams {
            snapshot_type: SnapshotType::Full,
            snapshot_path: snapshot_file.as_path().to_path_buf(),
            mem_file_path: memory_file.as_path().to_path_buf(),
            sync_snapshot_files: false,
        })
    };
    RuntimeApiController::new(vmm.clone())
        .handle_request(create_snapshot(), &mut event_manager)
        .unwrap();
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    drop(vmm);
    // The restore does not read the snapshot's layout.
    snapshot_layout.remove().unwrap();

    let load = |filters: &BpfThreadMap| {
        let mut event_manager = EventManager::new().unwrap();
        let mut vm_resources = VmResources::default();
        let mut controller = PrebootApiController::new(
            filters,
            InstanceInfo::default(),
            &mut vm_resources,
            &mut event_manager,
        );
        controller
            .handle_preboot_request(VmmAction::LoadSnapshot(LoadSnapshotParams {
                snapshot_path: snapshot_file.as_path().to_path_buf(),
                mem_backend: MemBackendConfig {
                    backend_path: memory_file.as_path().to_path_buf(),
                    backend_type: MemBackendType::File,
                },
                track_dirty_pages: false,
                resume_vm: false,
                network_overrides: vec![],
                vsock_override: None,
                drive_overrides: vec![],
                pmem_overrides: vec![PmemOverride {
                    id: "store".to_string(),
                    path_on_host: path(&store),
                    ext2_layout: None,
                    ext2_layout_open: true,
                }],
                clock_realtime: false,
                mem_prefault: None,
                vcpu_count: None,
                vcpu_count_open: false,
                huge_pages: SnapshotLoadHugePageConfig::Snapshot,
            }))
            .map(|_| controller.built_vmm.take().unwrap())
    };

    let mut without_mapper = get_empty_filters();
    without_mapper.remove("pmem_mapper").unwrap();
    let error = load(&without_mapper).unwrap_err().to_string();
    assert!(
        error.contains("cannot be left open without a seccomp filter"),
        "{error}"
    );

    let vmm = load(&get_empty_filters()).unwrap();
    let mut controller = RuntimeApiController::new(vmm.clone());
    let error = controller
        .handle_request(create_snapshot(), &mut event_manager)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("ext2 pmem with an open layout(id: store)"),
        "{error}"
    );

    let name_layout = |id: &str| {
        VmmAction::UpdatePmemDevice(PmemDeviceUpdateConfig {
            id: id.to_string(),
            ext2_layout: Some(path(&named_layout)),
            ..Default::default()
        })
    };
    let error = controller
        .handle_request(name_layout("other"), &mut event_manager)
        .unwrap_err()
        .to_string();
    assert!(error.contains("not found"), "{error}");
    controller
        .handle_request(name_layout("store"), &mut event_manager)
        .unwrap();
    let error = controller
        .handle_request(name_layout("store"), &mut event_manager)
        .unwrap_err()
        .to_string();
    assert!(error.contains("no open layout"), "{error}");

    let config = vmm.lock().unwrap().full_config();
    let ext2 = config.pmem_devices[0].ext2.as_ref().unwrap();
    assert_eq!(ext2.layout, Some(path(&named_layout)));
    controller
        .handle_request(create_snapshot(), &mut event_manager)
        .unwrap();
    vmm.lock().unwrap().stop(FcExitCode::Ok);
}

#[test]
fn test_snapshot_load_sanity_checks() {
    let microvm_state = get_microvm_state_from_snapshot(false);
    check_snapshot(microvm_state);
    let microvm_state = get_microvm_state_from_snapshot(true);
    check_snapshot(microvm_state);
}

fn check_snapshot(mut microvm_state: MicrovmState) {
    use vmm::persist::SnapShotStateSanityCheckError;
    snapshot_state_sanity_check(&microvm_state).unwrap();

    // Remove memory regions.
    microvm_state.vm_state.memory.regions.clear();

    // Validate sanity checks fail because there is no mem region in state.
    assert_eq!(
        snapshot_state_sanity_check(&microvm_state),
        Err(SnapShotStateSanityCheckError::NoMemory)
    );
}

fn get_microvm_state_from_snapshot(pci_enabled: bool) -> MicrovmState {
    // Create a diff snapshot
    let (snapshot_file, _) = verify_create_snapshot(true, pci_enabled, false);

    // Deserialize the microVM state.
    snapshot_file.as_file().seek(SeekFrom::Start(0)).unwrap();
    Snapshot::load(&mut snapshot_file.as_file()).unwrap().data
}

fn verify_load_snap_disallowed_after_boot_resources(res: VmmAction, res_name: &str) {
    let (snapshot_file, memory_file) = verify_create_snapshot(false, false, false);

    let mut event_manager = EventManager::new().unwrap();
    let empty_seccomp_filters = get_empty_filters();
    let mut vm_resources = VmResources::default();

    let mut preboot_api_controller = PrebootApiController::new(
        &empty_seccomp_filters,
        InstanceInfo::default(),
        &mut vm_resources,
        &mut event_manager,
    );

    preboot_api_controller.handle_preboot_request(res).unwrap();

    // Load snapshot should no longer be allowed.
    let req = VmmAction::LoadSnapshot(LoadSnapshotParams {
        snapshot_path: snapshot_file.as_path().to_path_buf(),
        mem_backend: MemBackendConfig {
            backend_path: memory_file.as_path().to_path_buf(),
            backend_type: MemBackendType::File,
        },
        track_dirty_pages: false,
        resume_vm: false,
        network_overrides: vec![],
        vsock_override: None,
        drive_overrides: vec![],
        pmem_overrides: vec![],
        clock_realtime: false,
        mem_prefault: None,
        vcpu_count: None,
        vcpu_count_open: false,
        huge_pages: SnapshotLoadHugePageConfig::Snapshot,
    });
    let err = preboot_api_controller.handle_preboot_request(req);
    assert!(
        matches!(
            err.unwrap_err(),
            VmmActionError::LoadSnapshot(LoadSnapshotError::LoadSnapshotNotAllowed)
        ),
        "LoadSnapshot should be disallowed after {}",
        res_name
    );
}

#[test]
fn test_preboot_load_snap_disallowed_after_boot_resources() {
    let tmp_file = TempFile::new().unwrap();
    let tmp_file = tmp_file.as_path().to_str().unwrap().to_string();
    // Verify LoadSnapshot not allowed after configuring various boot-specific resources.
    let req = VmmAction::ConfigureBootSource(BootSourceConfig {
        kernel_image_path: tmp_file.clone(),
        ..Default::default()
    });
    verify_load_snap_disallowed_after_boot_resources(req, "ConfigureBootSource");

    let config = BlockDeviceConfig {
        drive_id: String::new(),
        partuuid: None,
        is_root_device: false,
        cache_type: CacheType::Unsafe,

        is_read_only: Some(false),
        discard: None,
        num_queues: None,
        path_on_host: Some(tmp_file),
        rate_limiter: None,
        file_engine_type: None,
        image_format: None,
        blk_size: None,
        topology: None,

        socket: None,
        dmb_size_mib: None,
    };

    let req = VmmAction::InsertBlockDevice(config);
    verify_load_snap_disallowed_after_boot_resources(req, "InsertBlockDevice");

    let req = VmmAction::InsertNetworkDevice(NetworkInterfaceConfig {
        iface_id: String::new(),
        host_dev_name: String::new(),
        guest_mac: None,
        mtu: None,
        rx_rate_limiter: None,
        tx_rate_limiter: None,
        dmb_size_mib: None,
    });
    verify_load_snap_disallowed_after_boot_resources(req, "InsertNetworkDevice");

    let req = VmmAction::SetBalloonDevice(BalloonDeviceConfig::default());
    verify_load_snap_disallowed_after_boot_resources(req, "SetBalloonDevice");

    let req = VmmAction::SetVsockDevice(VsockDeviceConfig {
        vsock_id: Some(String::new()),
        guest_cid: 0,
        uds_path: String::new(),
        dmb_size_mib: None,
    });
    verify_load_snap_disallowed_after_boot_resources(req, "SetVsockDevice");

    let req =
        VmmAction::UpdateMachineConfiguration(MachineConfigUpdate::from(MachineConfig::default()));
    verify_load_snap_disallowed_after_boot_resources(req, "SetVmConfiguration");
}
