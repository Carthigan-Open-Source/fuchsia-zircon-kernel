// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

pub mod buffer_chain;
mod bus_transaction_initiator_dispatcher;
mod channel_dispatcher;
mod clock_dispatcher;
mod counter_dispatcher;
pub mod diagnostics;
mod diagnostics_ffi;
mod dispatcher;
mod event_dispatcher;
mod event_pair_dispatcher;
mod exception;
mod exception_dispatcher;
mod exceptionate;
mod executor;
mod fifo_dispatcher;
mod futex_context;
mod futex_context_ffi;
mod guest_dispatcher;
mod handle;
mod handle_table;
mod interrupt_dispatcher;
mod interrupt_event_dispatcher;
mod io_buffer_dispatcher;
mod io_buffer_shared_region_dispatcher;
mod iommu_dispatcher;
mod job_dispatcher;
mod job_policy;
mod log_dispatcher;
mod mbuf;
mod memory_watchdog;
pub mod message_packet;
mod msi_allocation;
mod msi_dispatcher;
mod msi_interrupt_dispatcher;
mod pager_dispatcher;
mod pager_proxy;
mod pinned_memory_token_dispatcher;
mod port_dispatcher;
mod process_dispatcher;
mod process_dispatcher_ffi;
mod profile_dispatcher;
mod resource;
mod resource_dispatcher;
mod root_job_observer;
mod sampler_dispatcher;
mod signal_observer;
mod singleton;
mod socket_dispatcher;
mod stream_dispatcher;
mod suspend_token_dispatcher;
mod thread_dispatcher;
mod thread_state;
mod timer_dispatcher;
mod user_handles;
mod vcpu_dispatcher;
mod virtual_interrupt_dispatcher;
mod vm_address_region_dispatcher;
mod vm_object_dispatcher;
mod wait_signal_observer;

pub use crate::arch_rs::hypervisor::guest::Guest;
pub use crate::arch_rs::hypervisor::vcpu::Vcpu;
pub use crate::iommu::{IOMMU_FLAG_PERM_EXECUTE, IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE};
pub use buffer_chain::BufferChain;
pub use bus_transaction_initiator_dispatcher::BusTransactionInitiatorDispatcher;
pub use channel_dispatcher::ChannelDispatcher;
pub use clock_dispatcher::{ClockDispatcher, ClockUpdateArgs};
pub use counter_dispatcher::CounterDispatcher;
pub use diagnostics::{
    VmarMapsInfoWriter, VmoInfoWriter, dump_handles_for_koid, get_process_vmos, get_vm_aspace_maps,
    get_vm_aspace_vmos, get_vmar_maps, ktrace_report_live_processes,
};
pub use dispatcher::{
    Dispatcher, DispatcherBase, DispatcherImpl, DispatcherKind, DispatcherOps, DispatcherRef,
    DispatcherSubtype,
};
pub use event_dispatcher::EventDispatcher;
pub use event_pair_dispatcher::EventPairDispatcher;
pub use exception::{dispatch_user_exception, dump_common_exception_context};
pub use exception_dispatcher::ExceptionDispatcher;
pub use exceptionate::Exceptionate;
pub use fifo_dispatcher::FifoDispatcher;
pub use futex_context::{FutexContext, FutexId, OwnerAction, ProcessType};
pub use guest_dispatcher::GuestDispatcher;
pub(crate) use handle::HandleTableArena;
pub use handle::{Handle, HandleOwner, HandleRef, HandleValue, KernelHandle};
pub use handle_table::{
    HandleEntry, HandleTable, HandleTableLockClass, HandleTableReadGuard, HandleTableWriteGuard,
};
pub use interrupt_dispatcher::InterruptDispatcher;
pub use interrupt_event_dispatcher::InterruptEventDispatcher;
pub use io_buffer_dispatcher::IoBufferDispatcher;
pub use io_buffer_shared_region_dispatcher::IoBufferSharedRegionDispatcher;
pub use iommu_dispatcher::IommuDispatcher;
pub use job_dispatcher::{JobDispatcher, JobEnumerator, ZX_JOB_NO_CHILDREN};
pub use job_policy::{JobPolicy, JobPolicyCollection, Policy};
pub use log_dispatcher::LogDispatcher;
pub use memory_watchdog::*;
pub use message_packet::{MessagePacket, MessagePacketPtr};
pub use msi_allocation::MsiAllocation;
pub use msi_dispatcher::MsiDispatcher;
pub use msi_interrupt_dispatcher::MsiInterruptDispatcher;
pub use pager_dispatcher::PagerDispatcher;
pub use pinned_memory_token_dispatcher::{
    PinnedMemoryTokenDispatcher, QueryAddressResult, dev_vaddr_t,
};
pub use port_dispatcher::{PortAllocator, PortDispatcher, PortPacket, RawPortPacket};
pub use process_dispatcher::{CurrentProcessDispatcher, ProcessDispatcher, ProcessState};
pub use profile_dispatcher::ProfileDispatcher;
pub use resource::{
    validate_ranged_resource, validate_ranged_resource_dispatcher, validate_resource_ioport,
    validate_resource_irq, validate_resource_kind_base, validate_resource_mmio,
    validate_system_resource,
};
pub use resource_dispatcher::{ResourceDispatcher, is_valid_kind};
pub use root_job_observer::RootJobObserver;
pub use sampler_dispatcher::SamplerDispatcher;
pub use singleton::{
    get_memory_watchdog, get_root_job_dispatcher, get_root_job_handle, start_root_job_observer,
};
pub use socket_dispatcher::{Disposition, ReadType, SocketDispatcher};
pub use stream_dispatcher::{StreamDispatcher, StreamOptions};
pub use suspend_token_dispatcher::SuspendTokenDispatcher;
pub use thread_dispatcher::{AutoBlocked, Blocked, CurrentMessageWaiter, ThreadDispatcher};
pub use timer_dispatcher::TimerDispatcher;
pub use user_handles::{ReadHandles, WriteHandles, remove_user_handles};
pub use vcpu_dispatcher::VcpuDispatcher;
pub use virtual_interrupt_dispatcher::VirtualInterruptDispatcher;
pub use vm_address_region_dispatcher::VmAddressRegionDispatcher;
pub use vm_object_dispatcher::{
    InitialMutability, VmObjectDispatcher, VmoOwnership, vmo_to_info_entry,
};
pub use wait_signal_observer::WaitSignalObserver;

/// The kernel's `fbl::Name`, protected by a spinlock like the C++ `fbl::Name<Size>`.
pub type Name<const SIZE: usize> = fbl::Name<SIZE, crate::ksync_kernel::TrackedSpinlock>;
