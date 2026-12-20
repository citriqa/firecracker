// Copyright 2025 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use kvm_bindings::{CpuId, KVM_MAX_CPUID_ENTRIES, MsrList};
use kvm_ioctls::Kvm as KvmFd;

use crate::arch::x86_64::xstate::{XstateError, request_dynamic_xstate_features};
use crate::cpu_config::templates::KvmCapability;

/// Architecture specific error for KVM initialization
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum KvmArchError {
    /// Failed to get supported cpuid: {0}
    GetSupportedCpuId(kvm_ioctls::Error),
    /// Failed to request permission for dynamic XSTATE features: {0}
    XstateFeatures(XstateError),
}

/// Struct with kvm fd and kvm associated parameters.
#[derive(Debug)]
pub struct Kvm {
    /// KVM fd.
    pub fd: KvmFd,
    /// Additional capabilities that were specified in cpu template.
    pub kvm_cap_modifiers: Vec<KvmCapability>,
    /// Supported CpuIds.
    pub supported_cpuid: CpuId,
}

impl Kvm {
    pub(crate) const DEFAULT_CAPABILITIES: [u32; 14] = [
        kvm_bindings::KVM_CAP_IRQCHIP,
        kvm_bindings::KVM_CAP_IOEVENTFD,
        kvm_bindings::KVM_CAP_IRQFD,
        kvm_bindings::KVM_CAP_USER_MEMORY,
        kvm_bindings::KVM_CAP_SET_TSS_ADDR,
        kvm_bindings::KVM_CAP_PIT2,
        kvm_bindings::KVM_CAP_PIT_STATE2,
        kvm_bindings::KVM_CAP_ADJUST_CLOCK,
        kvm_bindings::KVM_CAP_DEBUGREGS,
        kvm_bindings::KVM_CAP_MP_STATE,
        kvm_bindings::KVM_CAP_VCPU_EVENTS,
        kvm_bindings::KVM_CAP_XCRS,
        kvm_bindings::KVM_CAP_XSAVE,
        kvm_bindings::KVM_CAP_EXT_CPUID,
    ];

    /// Initialize [`Kvm`] type for x86_64 architecture
    pub fn init_arch(
        fd: KvmFd,
        kvm_cap_modifiers: Vec<KvmCapability>,
    ) -> Result<Self, KvmArchError> {
        request_dynamic_xstate_features().map_err(KvmArchError::XstateFeatures)?;

        let supported_cpuid = fd
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .map_err(KvmArchError::GetSupportedCpuId)?;

        Ok(Kvm {
            fd,
            kvm_cap_modifiers,
            supported_cpuid,
        })
    }

    /// The width of the guest-physical addresses KVM can map, from its supported CPUID leaf
    /// 0x80000008: GuestPhysAddrSize (bits 23:16) where KVM reports it, which it caps at 48 with
    /// 4-level TDP, else PhysAddrSize (bits 7:0). With TDP, KVM refuses memory slots above the
    /// host's raw MAXPHYADDR, which is what it reports there; without TDP it reports the adjusted,
    /// smaller one, which is safe as well.
    pub fn guest_phys_bits(&self) -> Option<u8> {
        let entry = self
            .supported_cpuid
            .as_slice()
            .iter()
            .find(|e| e.function == 0x8000_0008 && e.index == 0)?;
        let [phys_bits, _, guest_phys_bits, _] = entry.eax.to_le_bytes();
        match (guest_phys_bits, phys_bits) {
            (0, 0) => None,
            (0, bits) | (bits, _) => Some(bits),
        }
    }

    /// Msrs needed to be saved on snapshot creation.
    pub fn msrs_to_save(&self) -> Result<MsrList, crate::arch::x86_64::msr::MsrError> {
        crate::arch::x86_64::msr::get_msrs_to_save(&self.fd)
    }
}
