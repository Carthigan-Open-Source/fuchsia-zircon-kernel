// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMUv3 registers, in-memory structures, queues, SMMU controller, BTI, and PMT.
//!
//! The driver follows the shape of the SMMUv2 driver in `v2/` and shares the stage 1 translation
//! table code in `common/`. `README.md` in this directory describes the design in full; the
//! decisions which shape the code are summarized here.
//!
//! # Design decisions
//!
//! - **D1: `SmmuV3Bti` and `SmmuV3Pmt` are adapted copies of the SMMUv2 types**, with the
//!   methods they share in the same order, rather than one type generic over the hardware version.
//!   (The type names carry the version, as `SmmuV2`, `SmmuV2Bti` and `SmmuV2Pmt` do, because
//!   `ksync` names lock classes `Type::field` and two types of one name would share lock names.)
//! - **D2: `bti_id = (mask << 32) | stream_id`**, with at most 64 StreamIDs per BTI. See
//!   [`StreamIdSet`].
//! - **D3: Context descriptors come from a fixed pool of 128 slots** owned by the `SmmuV3` and
//!   allocated at initialization. The slot index is the unit of allocation and determines the
//!   ASID, as the context bank index does in SMMUv2. (It does not route faults: an event names a
//!   StreamID, and the BTI which owns it is found in the `SmmuV3`'s list.) Every translating
//!   stream table entry points directly at one context descriptor; SubstreamIDs are not used.
//! - **D4: Stream table leaf pages are never reclaimed.** With D3, no hardware-visible memory is
//!   returned to the PMM while the `SmmuV3` exists.
//! - **D5: A BTI on a passthru SMMU has no context descriptor.** Bypass and fault are expressed
//!   in the stream table entry alone.
//! - **D6: A command queue error is fatal.**
//! - **D7: At most [`MAX_STREAM_ID_BITS`] StreamID bits are supported.**
//! - **D8: A dedicated ZBI kernel driver item describes an SMMUv3 instance**; user mode reaches
//!   it with the same IOMMU descriptor as for SMMUv2.
//!
//! # Rules for hardware-visible memory
//!
//! The hardware may read and cache the stream table and context descriptors at any time, so:
//!
//! 1. A structure the hardware cannot reach may be written freely, then cleaned.
//! 2. A structure the hardware can reach is changed by exactly one 64-bit store, then cleaned,
//!    then invalidated with a completed `CMD_SYNC`. Everything which depends on a BTI's mode is
//!    in doubleword 0 of the stream table entry and of the context descriptor.
//! 3. Stores are always cleaned to the point of coherency.
//! 4. Configuration is invalidated with `CMD_CFGI_STE` for each StreamID of the BTI, which also
//!    drops context descriptors cached through that StreamID.
//! 5. Nothing is returned to an allocator until the `CMD_SYNC` covering the removal of every
//!    pointer to it has completed.
//!
//! Every stream table entry which no BTI owns aborts its transactions without recording an
//! event, so an event for a stream which no BTI owns is not expected. The event worker logs such
//! events at a limited rate and otherwise ignores them.

pub(crate) mod command_queue;
pub(crate) mod console;
pub(crate) mod context_descriptor;
pub(crate) mod context_table;
pub(crate) mod event_queue;
pub(crate) mod registers;
pub(crate) mod smmu;
pub(crate) mod smmu_bti;
pub(crate) mod smmu_pmt;
pub(crate) mod stream_group;
pub(crate) mod stream_table;
pub(crate) mod structures;
#[cfg(not(is_kernel))]
pub(crate) mod test_interleavings;
#[cfg(not(is_kernel))]
pub(crate) mod test_model;
#[cfg(not(is_kernel))]
pub(crate) mod test_sequences;
#[cfg(any(ktest, not(is_kernel)))]
pub(crate) mod unit_tests;
pub(crate) mod utils;

#[allow(unused_imports)]
pub(crate) use command_queue::{CMDQ_MAX_LOG2SIZE, CmdqError, CommandQueue};
#[allow(unused_imports)]
pub(crate) use context_descriptor::ContextDescriptor;
#[allow(unused_imports)]
pub(crate) use context_table::{ContextTable, MAX_CONTEXTS};
#[allow(unused_imports)]
pub(crate) use event_queue::{EVENTQ_MAX_LOG2SIZE, EventQueue};
#[allow(unused_imports)]
pub(crate) use smmu::{SmmuV3, zx_iommu_desc_arm_smmu_t};
#[allow(unused_imports)]
pub(crate) use smmu_bti::SmmuV3Bti;
#[allow(unused_imports)]
pub(crate) use smmu_pmt::SmmuV3Pmt;
#[allow(unused_imports)]
pub(crate) use stream_group::StreamGroup;
#[allow(unused_imports)]
pub(crate) use stream_table::StreamTable;
#[allow(unused_imports)]
pub(crate) use utils::{MAX_STREAM_ID_BITS, MAX_STREAMS_PER_BTI, StreamIdSet, StreamIdSetIter};
