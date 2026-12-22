// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::io_buffer_dispatcher::IoBufferDispatcher;
use super::job_dispatcher::JobEnumerator;
use super::process_dispatcher::ProcessDispatcher;
use super::singleton::get_root_job_dispatcher;
use super::vm_object_dispatcher::{VmObjectDispatcher, VmoOwnership, vmo_to_info_entry};
use crate::ktrace::{Koid, kernel_object_always};
use crate::vm::arch_vm_aspace::{
    ARCH_MMU_FLAG_INVALID, ARCH_MMU_FLAG_PERM_EXECUTE, ARCH_MMU_FLAG_PERM_READ,
    ARCH_MMU_FLAG_PERM_WRITE, ArchMmuFlags,
};
use crate::vm::attribution::{AttributionCounts, FractionalBytes};
use crate::vm::vm_address_region::{VmAddressRegion, VmAspaceGuard, VmEnumerator};
use crate::vm::vm_aspace::VmAspace;
use crate::vm::vm_mapping::{FlagsRange, VmMapping};
use crate::vm::vm_object::{VmObject, VmObjectInterface};
use core::ffi::CStr;
use core::pin::Pin;
use fbl::{RefPtr, SinglyLinkedList, SinglyLinkedListContainable, SinglyLinkedListNode, UniquePtr};
use kprint::{kformat, kprintln};
use zx_status::Status;
use zx_types::{
    ZX_INFO_MAPS_TYPE_ASPACE, ZX_INFO_MAPS_TYPE_MAPPING, ZX_INFO_MAPS_TYPE_VMAR, ZX_KOID_FIRST,
    ZX_MAX_NAME_LEN, ZX_OBJ_TYPE_BTI, ZX_OBJ_TYPE_CHANNEL, ZX_OBJ_TYPE_CLOCK, ZX_OBJ_TYPE_COUNTER,
    ZX_OBJ_TYPE_DEBUGLOG, ZX_OBJ_TYPE_EVENT, ZX_OBJ_TYPE_EVENTPAIR, ZX_OBJ_TYPE_EXCEPTION,
    ZX_OBJ_TYPE_FIFO, ZX_OBJ_TYPE_GUEST, ZX_OBJ_TYPE_INTERRUPT, ZX_OBJ_TYPE_IOB,
    ZX_OBJ_TYPE_IOB_SHARED_REGION, ZX_OBJ_TYPE_IOMMU, ZX_OBJ_TYPE_JOB, ZX_OBJ_TYPE_MSI,
    ZX_OBJ_TYPE_PAGER, ZX_OBJ_TYPE_PMT, ZX_OBJ_TYPE_PORT, ZX_OBJ_TYPE_PROCESS, ZX_OBJ_TYPE_PROFILE,
    ZX_OBJ_TYPE_RESOURCE, ZX_OBJ_TYPE_SAMPLER, ZX_OBJ_TYPE_SOCKET, ZX_OBJ_TYPE_STREAM,
    ZX_OBJ_TYPE_SUSPEND_TOKEN, ZX_OBJ_TYPE_THREAD, ZX_OBJ_TYPE_TIMER, ZX_OBJ_TYPE_VCPU,
    ZX_OBJ_TYPE_VMAR, ZX_OBJ_TYPE_VMO, ZX_RIGHT_APPLY_PROFILE, ZX_RIGHT_DESTROY,
    ZX_RIGHT_DUPLICATE, ZX_RIGHT_ENUMERATE, ZX_RIGHT_EXECUTE, ZX_RIGHT_GET_POLICY,
    ZX_RIGHT_GET_PROPERTY, ZX_RIGHT_INSPECT, ZX_RIGHT_MANAGE_JOB, ZX_RIGHT_MANAGE_PROCESS,
    ZX_RIGHT_MANAGE_SOCKET, ZX_RIGHT_MANAGE_THREAD, ZX_RIGHT_MAP, ZX_RIGHT_READ,
    ZX_RIGHT_SET_POLICY, ZX_RIGHT_SET_PROPERTY, ZX_RIGHT_SIGNAL, ZX_RIGHT_SIGNAL_PEER,
    ZX_RIGHT_TRANSFER, ZX_RIGHT_WAIT, ZX_RIGHT_WRITE, ZX_VM_PERM_EXECUTE, ZX_VM_PERM_READ,
    ZX_VM_PERM_WRITE, zx_info_maps_mapping_t, zx_info_maps_t, zx_info_vmo_t, zx_koid_t,
    zx_obj_type_t, zx_rights_t,
};

#[cfg(console_enabled)]
use super::channel_dispatcher::ChannelDispatcher;
#[cfg(console_enabled)]
use super::dispatcher::Dispatcher;
#[cfg(console_enabled)]
use super::handle::HandleTableArena;
#[cfg(console_enabled)]
use super::job_dispatcher::JobDispatcher;
#[cfg(console_enabled)]
use super::socket_dispatcher::SocketDispatcher;
#[cfg(console_enabled)]
use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};
#[cfg(console_enabled)]
use crate::kernel::deadline::SlackMode;
#[cfg(console_enabled)]
use crate::kernel::deferred_deleter::{DeferredDeleteGuard, DeferredDeleteScope};
#[cfg(console_enabled)]
use crate::kernel::thread;
#[cfg(console_enabled)]
use crate::platform_rs::timer::DurationMono;
#[cfg(console_enabled)]
use crate::vm::vm_object::ChildType;
#[cfg(console_enabled)]
use crate::vm::vm_object_paged::VmObjectPaged;
#[cfg(console_enabled)]
use core::ffi::{c_int, c_void};
#[cfg(console_enabled)]
use core::mem::MaybeUninit;
#[cfg(console_enabled)]
use core::ptr;
#[cfg(console_enabled)]
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(console_enabled)]
use fbl::NameArray;
#[cfg(console_enabled)]
use pretty::FormattedBytes;
#[cfg(console_enabled)]
use zx_types::{
    ZX_HANDLE_INVALID, ZX_KOID_INVALID, ZX_OBJ_TYPE_UPPER_BOUND, ZX_POL_ACTION_ALLOW,
    ZX_POL_ACTION_ALLOW_EXCEPTION, ZX_POL_ACTION_DENY, ZX_POL_ACTION_DENY_EXCEPTION,
    ZX_POL_ACTION_KILL, ZX_POL_ACTION_MAX, ZX_POL_AMBIENT_MARK_VMO_EXEC, ZX_POL_BAD_HANDLE,
    ZX_POL_MAX, ZX_POL_NEW_ANY, ZX_POL_NEW_CHANNEL, ZX_POL_NEW_EVENT, ZX_POL_NEW_EVENTPAIR,
    ZX_POL_NEW_FIFO, ZX_POL_NEW_IOB, ZX_POL_NEW_PAGER, ZX_POL_NEW_PORT, ZX_POL_NEW_PROCESS,
    ZX_POL_NEW_PROFILE, ZX_POL_NEW_SAMPLER, ZX_POL_NEW_SOCKET, ZX_POL_NEW_TIMER, ZX_POL_NEW_VMO,
    ZX_POL_OVERRIDE_ALLOW, ZX_POL_OVERRIDE_DENY, ZX_POL_VMAR_WX, ZX_POL_WRONG_OBJECT,
    ZX_SOCKET_DATAGRAM, ZX_TASK_RETCODE_SYSCALL_KILL, zx_handle_t,
};

/// Abstraction around writing `zx_info_vmo_t`s to user space. As there are multiple versions of the
/// `zx_info_vmo_t` struct and we generally just want to produce the most recent one,
/// implementations of this trait deal with converting from the most recent representation to the
/// version requested by the user.
/// Since conversion may need to occur element by element this provides no multi-element array
/// writes like the regular user_copy interface.
pub trait VmoInfoWriter {
    /// Writes a single `zx_info_vmo_t` at the given element offset. Return values are same as
    /// `user_ptr::copy_to_user`.
    fn write(&mut self, vmo: &zx_info_vmo_t, offset: usize) -> Result<(), Status>;
    /// Increases the base offset such that writes to offset 0 write to this offset.
    fn add_offset(&mut self, offset: usize);
}

/// Similar to [`VmoInfoWriter`], but for `zx_info_maps_t`.
pub trait VmarMapsInfoWriter {
    /// Writes a single `zx_info_maps_t` at the given element offset. Return values are same as
    /// `user_ptr::copy_to_user`.
    fn write(&mut self, maps: &zx_info_maps_t, offset: usize) -> Result<(), Status>;
    /// Increases the base offset such that writes to offset 0 write to this offset.
    fn add_offset(&mut self, offset: usize);
}

/// Returns the NUL-terminated prefix of a `ZX_MAX_NAME_LEN` name buffer for printing.
fn c_name(name: &[u8]) -> &CStr {
    CStr::from_bytes_until_nul(name).unwrap_or(c"")
}

fn arch_mmu_flags_to_vm_flags(arch_mmu_flags: ArchMmuFlags) -> u32 {
    if (arch_mmu_flags & ARCH_MMU_FLAG_INVALID) != 0 {
        return 0;
    }
    let mut ret = 0;
    if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_READ) != 0 {
        ret |= ZX_VM_PERM_READ;
    }
    if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_WRITE) != 0 {
        ret |= ZX_VM_PERM_WRITE;
    }
    if (arch_mmu_flags & ARCH_MMU_FLAG_PERM_EXECUTE) != 0 {
        ret |= ZX_VM_PERM_EXECUTE;
    }
    ret
}

/// Number of entries that are counted, but not written because the user buffer is already full,
/// between checks for contention on the aspace lock.
///
/// Writing an entry always releases and re-acquires the aspace lock (the entry is built and copied
/// out via `call_unlocked`), which lets other threads of the target process make progress.
/// Counting an entry does not, so once the user buffer is full the remainder of the walk would
/// otherwise hold the aspace lock continuously, stalling page faults and VMAR operations of the
/// target process for the whole duration of the walk (several milliseconds for address spaces with
/// many thousands of mappings). To bound this, the lock is yielded if it is found to be contested
/// every this many counted entries.
const COUNT_ONLY_ENTRIES_BETWEEN_CONTENTION_CHECKS: usize = 32;

/// Called by the enumerators below for every entry that is counted but not written, with `count`
/// being the number of entries enumerated so far. Every
/// `COUNT_ONLY_ENTRIES_BETWEEN_CONTENTION_CHECKS` entries, if the aspace lock held by `guard` is
/// contested, briefly releases it so that the waiting threads can acquire it.
///
/// Dropping the lock is permitted at any point of a `VmEnumerator` callback, since
/// `enumerate_children` pauses its enumerator across each callback, with the usual caveat that
/// objects observed before the lock was dropped may have been unmapped meanwhile.
#[inline]
fn yield_aspace_lock_if_contested(
    count: usize,
    vmar: &VmAddressRegion,
    guard: Pin<&mut VmAspaceGuard<'_>>,
) {
    if count.is_multiple_of(COUNT_ONLY_ENTRIES_BETWEEN_CONTENTION_CHECKS)
        && vmar.lock().raw_mutex().is_contested()
    {
        guard.call_unlocked(|| {});
    }
}

/// Builds a list of all VMARs and mappings in a `VmAspace` or `VmAddressRegion`.
struct AspaceEnumerator<'a, W: VmarMapsInfoWriter> {
    writer: &'a mut W,
    depth_offset: usize,
    max: usize,
    available: usize,
}

impl<'a, W: VmarMapsInfoWriter> AspaceEnumerator<'a, W> {
    fn new(writer: &'a mut W, depth_offset: usize, max: usize, avail_start: usize) -> Self {
        Self { writer, depth_offset, max, available: avail_start }
    }

    fn available(&self) -> usize {
        self.available
    }
}

impl<W: VmarMapsInfoWriter> VmEnumerator for AspaceEnumerator<'_, W> {
    #[inline(never)]
    fn on_vm_mapping(
        &mut self,
        map: &VmMapping,
        vmar: &VmAddressRegion,
        depth: u32,
        mut guard: Pin<&mut VmAspaceGuard<'_>>,
    ) -> Status {
        let map_base = map.base().0;
        let map_size = map.size();
        let map_object_offset = map.object_offset();
        let vmo: RefPtr<VmObject> = map.live_object_locked(guard.token()).clone();
        let mut region_offset = 0;
        let mut entry = zx_info_maps_t::default();

        while region_offset < map_size && map.is_alive_locked(guard.token()) {
            let region_base = map_base + region_offset;
            let protect_range: FlagsRange =
                map.arch_mmu_flags_range_locked(guard.token(), region_base);
            let region_len = (protect_range.region_top as usize) - region_base;
            if self.available < self.max {
                let mmu_flags: ArchMmuFlags = protect_range.mmu_flags;
                let available = self.available;
                let depth_offset = self.depth_offset;
                let writer = &mut *self.writer;
                let mut status = Ok(());
                guard.as_mut().call_unlocked(|| {
                    vmo.get_name_into_bytes(&mut entry.name);
                    entry.base = region_base;
                    entry.size = region_len;
                    entry.depth = (depth as usize) + depth_offset;
                    entry.r#type = ZX_INFO_MAPS_TYPE_MAPPING;
                    let object_offset = map_object_offset + (region_base - map_base) as u64;
                    let counts: AttributionCounts =
                        vmo.get_attributed_memory_in_range(object_offset, region_len as u64);
                    let total_scaled_bytes: FractionalBytes = counts.total_scaled_bytes();
                    entry.u.mapping = zx_info_maps_mapping_t {
                        mmu_flags: arch_mmu_flags_to_vm_flags(mmu_flags),
                        padding1: Default::default(),
                        vmo_koid: vmo.user_id(),
                        vmo_offset: object_offset,
                        committed_bytes: counts.uncompressed_bytes,
                        populated_bytes: counts.total_bytes(),
                        committed_private_bytes: counts.private_uncompressed_bytes,
                        populated_private_bytes: counts.total_private_bytes(),
                        committed_scaled_bytes: counts.scaled_uncompressed_bytes.integral,
                        populated_scaled_bytes: total_scaled_bytes.integral,
                        committed_fractional_scaled_bytes: counts
                            .scaled_uncompressed_bytes
                            .fractional,
                        populated_fractional_scaled_bytes: total_scaled_bytes.fractional,
                    };
                    status = writer.write(&entry, available);
                });
                if status.is_err() {
                    return Status::INVALID_ARGS;
                }
            } else {
                yield_aspace_lock_if_contested(self.available, vmar, guard.as_mut());
            }
            self.available += 1;
            region_offset += region_len;
        }
        Status::NEXT
    }

    #[inline(never)]
    fn on_vm_address_region(
        &mut self,
        vmar: &VmAddressRegion,
        depth: u32,
        mut guard: Pin<&mut VmAspaceGuard<'_>>,
    ) -> Status {
        if self.available < self.max {
            let entry = zx_info_maps_t {
                name: *vmar.name().as_array(),
                base: vmar.base().0,
                size: vmar.size(),
                depth: (depth as usize) + self.depth_offset,
                r#type: ZX_INFO_MAPS_TYPE_VMAR,
                ..Default::default()
            };
            let available = self.available;
            let writer = &mut *self.writer;
            let mut status = Ok(());
            guard.as_mut().call_unlocked(|| {
                status = writer.write(&entry, available);
            });
            if status.is_err() {
                return Status::INVALID_ARGS;
            }
        } else {
            yield_aspace_lock_if_contested(self.available, vmar, guard.as_mut());
        }
        self.available += 1;

        Status::NEXT
    }
}

/// Walks `target_aspace` and writes entries that describe it into `maps`, up to `max` entries.
/// Returns `(actual, available)`, the number of entries written and the number of entries that
/// could have been written.
// Kept out of line so LTO does not duplicate or hoist the stack-allocated `zx_info_maps_t`
// across sequential address-space walks in `ProcessDispatcher::get_aspace_maps`.
#[inline(never)]
pub fn get_vm_aspace_maps(
    target_aspace: &VmAspace,
    maps: &mut impl VmarMapsInfoWriter,
    max: usize,
) -> Result<(usize, usize), Status> {
    if target_aspace.is_destroyed() {
        return Err(Status::BAD_STATE);
    }

    if max > 0 {
        let entry = zx_info_maps_t {
            name: *target_aspace.name().as_array(),
            base: target_aspace.base(),
            size: target_aspace.size(),
            depth: 0,
            r#type: ZX_INFO_MAPS_TYPE_ASPACE,
            ..Default::default()
        };
        if maps.write(&entry, 0).is_err() {
            return Err(Status::INVALID_ARGS);
        }
    }

    let root_vmar = target_aspace.root_vmar().ok_or(Status::BAD_STATE)?;
    let mut ae = AspaceEnumerator::new(maps, 1, max, 1);
    root_vmar.enumerate_children(&mut ae)?;
    let available = ae.available();
    let actual = max.min(available);
    Ok((actual, available))
}

/// Walks `target_vmar` and writes entries that describe it into `maps`, up to `max` entries.
/// Returns `(actual, available)`, the number of entries written and the number of entries that
/// could have been written.
// Kept out of line so LTO does not inline this walk into `sys_object_get_info`'s prologue.
#[inline(never)]
pub fn get_vmar_maps(
    target_vmar: &VmAddressRegion,
    maps: &mut impl VmarMapsInfoWriter,
    max: usize,
) -> Result<(usize, usize), Status> {
    let mut ae = AspaceEnumerator::new(maps, 0, max, 0);
    target_vmar.enumerate_children(&mut ae)?;

    let available = ae.available();
    let actual = max.min(available);
    Ok((actual, available))
}

/// Builds a list of all VMOs mapped into a `VmAspace`.
struct AspaceVmoEnumerator<'a, W: VmoInfoWriter> {
    vmos: &'a mut W,
    max: usize,
    available: usize,
}

impl<'a, W: VmoInfoWriter> AspaceVmoEnumerator<'a, W> {
    fn new(vmos: &'a mut W, max: usize) -> Self {
        Self { vmos, max, available: 0 }
    }

    fn available(&self) -> usize {
        self.available
    }
}

impl<W: VmoInfoWriter> VmEnumerator for AspaceVmoEnumerator<'_, W> {
    #[inline(never)]
    fn on_vm_mapping(
        &mut self,
        map: &VmMapping,
        vmar: &VmAddressRegion,
        _depth: u32,
        mut guard: Pin<&mut VmAspaceGuard<'_>>,
    ) -> Status {
        if self.available < self.max {
            let vmo: RefPtr<VmObject> = map.live_object_locked(guard.token()).clone();
            let available = self.available;
            let vmos = &mut *self.vmos;
            let mut status = Ok(());
            guard.as_mut().call_unlocked(|| {
                let entry: zx_info_vmo_t =
                    vmo_to_info_entry(&vmo, VmoOwnership::Mapping, /*handle_rights=*/ 0);
                status = vmos.write(&entry, available);
            });
            if let Err(err) = status {
                return err;
            }
        } else {
            yield_aspace_lock_if_contested(self.available, vmar, guard.as_mut());
        }
        self.available += 1;
        Status::NEXT
    }
}

/// Walks `target_aspace` and writes entries that describe its mapped VMOs into `vmos`, up to `max`
/// entries. Returns `(actual, available)`, the number of entries written and the number of entries
/// that could have been written.
// Kept out of line so LTO does not hoist its frame alongside `get_process_vmos` or duplicate
// sequential walks in `ProcessDispatcher::get_vmos`.
#[inline(never)]
pub fn get_vm_aspace_vmos(
    target_aspace: &VmAspace,
    vmos: &mut impl VmoInfoWriter,
    max: usize,
) -> Result<(usize, usize), Status> {
    if target_aspace.is_destroyed() {
        return Err(Status::BAD_STATE);
    }

    let root_vmar = target_aspace.root_vmar().ok_or(Status::BAD_STATE)?;

    let mut ave = AspaceVmoEnumerator::new(vmos, max);
    root_vmar.enumerate_children(&mut ave)?;

    let available = ave.available();
    let actual = available.min(max);
    Ok((actual, available))
}

/// For every VMO in `process`'s handle table, writes an entry into `vmos`, up to `max` entries.
/// Returns `(actual, available)`, the number of entries written and the number of entries that
/// could have been written.
// Kept out of line so LTO does not hoist handle-table enumeration state into
// `ProcessDispatcher::get_vmos`'s prologue across the subsequent `get_vm_aspace_vmos` walk.
#[inline(never)]
pub fn get_process_vmos(
    process: &ProcessDispatcher,
    vmos: &mut impl VmoInfoWriter,
    max: usize,
) -> Result<(usize, usize), Status> {
    let mut actual = 0;
    let mut available = 0;
    // We may see multiple handles to the same VMO, but leave it to userspace to
    // do deduping.
    process.handle_table().for_each_handle_batched(|_handle, rights, disp| {
        if let Some(vmod) = disp.downcast::<VmObjectDispatcher>() {
            available += 1;
            if actual < max {
                let entry = vmo_to_info_entry(vmod.vmo(), VmoOwnership::Handle, rights);
                if vmos.write(&entry, actual).is_err() {
                    return Err(Status::INVALID_ARGS);
                }
                actual += 1;
            }
            return Ok(());
        }
        if let Some(iobd) = disp.downcast::<IoBufferDispatcher>() {
            available += iobd.region_count();
            for i in 0..iobd.region_count() {
                if actual >= max {
                    break;
                }
                let vmo = iobd.get_vmo(i).expect("region index in range");
                let region_map_rights = iobd.get_map_rights(rights, i);
                let entry = vmo_to_info_entry(&vmo, VmoOwnership::IoBuffer, region_map_rights);
                if vmos.write(&entry, actual).is_err() {
                    return Err(Status::INVALID_ARGS);
                }
                actual += 1;
            }
        }
        // We can skip this if it isn't a VMO or IOB
        Ok(())
    })?;
    Ok((actual, available))
}

/// Machinery to walk over a job tree and run a callback on each process.
struct ProcessWalker<F: FnMut(&ProcessDispatcher)> {
    cb: F,
}

impl<F: FnMut(&ProcessDispatcher)> JobEnumerator for ProcessWalker<F> {
    fn on_process(&mut self, process: &ProcessDispatcher) -> bool {
        (self.cb)(process);
        true
    }
}

fn make_process_walker<F: FnMut(&ProcessDispatcher)>(cb: F) -> ProcessWalker<F> {
    ProcessWalker { cb }
}

/// Machinery to walk over a job tree and run a callback on each job.
#[cfg(console_enabled)]
struct JobWalker<F: FnMut(&JobDispatcher)> {
    cb: F,
}

#[cfg(console_enabled)]
impl<F: FnMut(&JobDispatcher)> JobEnumerator for JobWalker<F> {
    fn on_job(&mut self, job: &JobDispatcher) -> bool {
        (self.cb)(job);
        true
    }
}

#[cfg(console_enabled)]
fn make_job_walker<F: FnMut(&JobDispatcher)>(cb: F) -> JobWalker<F> {
    JobWalker { cb }
}

fn object_type_to_string(obj_type: zx_obj_type_t) -> &'static str {
    match obj_type {
        ZX_OBJ_TYPE_PROCESS => "process",
        ZX_OBJ_TYPE_THREAD => "thread",
        ZX_OBJ_TYPE_VMO => "vmo",
        ZX_OBJ_TYPE_CHANNEL => "channel",
        ZX_OBJ_TYPE_EVENT => "event",
        ZX_OBJ_TYPE_PORT => "port",
        ZX_OBJ_TYPE_INTERRUPT => "interrupt",
        ZX_OBJ_TYPE_DEBUGLOG => "log",
        ZX_OBJ_TYPE_SOCKET => "socket",
        ZX_OBJ_TYPE_RESOURCE => "resource",
        ZX_OBJ_TYPE_EVENTPAIR => "event-pair",
        ZX_OBJ_TYPE_JOB => "job",
        ZX_OBJ_TYPE_VMAR => "vmar",
        ZX_OBJ_TYPE_FIFO => "fifo",
        ZX_OBJ_TYPE_GUEST => "guest",
        ZX_OBJ_TYPE_VCPU => "vcpu",
        ZX_OBJ_TYPE_TIMER => "timer",
        ZX_OBJ_TYPE_IOMMU => "iommu",
        ZX_OBJ_TYPE_BTI => "bti",
        ZX_OBJ_TYPE_PROFILE => "profile",
        ZX_OBJ_TYPE_PMT => "pmt",
        ZX_OBJ_TYPE_SUSPEND_TOKEN => "suspend-token",
        ZX_OBJ_TYPE_PAGER => "pager",
        ZX_OBJ_TYPE_EXCEPTION => "exception",
        ZX_OBJ_TYPE_CLOCK => "clock",
        ZX_OBJ_TYPE_STREAM => "stream",
        ZX_OBJ_TYPE_MSI => "msi",
        ZX_OBJ_TYPE_IOB => "iob",
        ZX_OBJ_TYPE_COUNTER => "counter",
        ZX_OBJ_TYPE_IOB_SHARED_REGION => "iob-shared-region",
        ZX_OBJ_TYPE_SAMPLER => "sampler",
        _ => "???",
    }
}

/// Per-`zx_obj_type_t` handle counts, indexed by object type.
#[cfg(console_enabled)]
type HandleTypeCounts<'a> = &'a mut [u32; ZX_OBJ_TYPE_UPPER_BOUND];

/// Returns the count of a process's handles. For each handle, the corresponding
/// `zx_obj_type_t`-indexed element of `handle_types` is incremented.
#[cfg(console_enabled)]
fn build_handle_stats(pd: &ProcessDispatcher, handle_types: HandleTypeCounts<'_>) -> u32 {
    let mut total = 0;
    let _ = pd.handle_table().for_each_handle(|_handle, _rights, disp| {
        let obj_type = disp.get_type() as usize;
        handle_types[obj_type] += 1;
        total += 1;
        Ok(())
    });
    total
}

/// Counts the process's handles by type and formats them into the provided
/// buffer as strings.
#[cfg(console_enabled)]
fn format_handle_type_count<'a>(pd: &ProcessDispatcher, buf: &'a mut [u8]) -> &'a [u8] {
    let mut types = [0u32; ZX_OBJ_TYPE_UPPER_BOUND];
    let handle_count = build_handle_stats(pd, &mut types);

    kformat!(
        buf,
        "{:4u}: {:4u} {:3u} {:3u} {:3u} {:3u} {:3u} {:3u} {:3u} {:3u} {:3u} {:3u} {:3u}",
        handle_count,
        types[ZX_OBJ_TYPE_JOB as usize],
        types[ZX_OBJ_TYPE_PROCESS as usize],
        types[ZX_OBJ_TYPE_THREAD as usize],
        types[ZX_OBJ_TYPE_VMO as usize],
        types[ZX_OBJ_TYPE_VMAR as usize],
        types[ZX_OBJ_TYPE_CHANNEL as usize],
        types[ZX_OBJ_TYPE_EVENT as usize] + types[ZX_OBJ_TYPE_EVENTPAIR as usize],
        types[ZX_OBJ_TYPE_PORT as usize],
        types[ZX_OBJ_TYPE_SOCKET as usize],
        types[ZX_OBJ_TYPE_TIMER as usize],
        types[ZX_OBJ_TYPE_FIFO as usize],
        types[ZX_OBJ_TYPE_INTERRUPT as usize]
            + types[ZX_OBJ_TYPE_DEBUGLOG as usize]
            + types[ZX_OBJ_TYPE_RESOURCE as usize]
            + types[ZX_OBJ_TYPE_GUEST as usize]
            + types[ZX_OBJ_TYPE_VCPU as usize]
            + types[ZX_OBJ_TYPE_IOMMU as usize]
            + types[ZX_OBJ_TYPE_BTI as usize]
            + types[ZX_OBJ_TYPE_PROFILE as usize]
            + types[ZX_OBJ_TYPE_PMT as usize]
            + types[ZX_OBJ_TYPE_SUSPEND_TOKEN as usize]
            + types[ZX_OBJ_TYPE_PAGER as usize]
            + types[ZX_OBJ_TYPE_EXCEPTION as usize]
    )
}

#[cfg(console_enabled)]
fn dump_process_list() {
    kprintln!("{:>7s}   #h:  #jb #pr #th #vo #vm #ch #ev #po #so #tm #fi #?? [name]", "id");

    let mut walker = make_process_walker(|process: &ProcessDispatcher| {
        let mut handle_counts = [0u8; (ZX_OBJ_TYPE_UPPER_BOUND * 4) + 1 + /*slop*/ 16];
        let handle_counts_str = format_handle_type_count(process, &mut handle_counts);

        let mut pname = [0u8; ZX_MAX_NAME_LEN];
        let status = process.get_name(&mut pname);
        debug_assert!(status.is_ok());
        kprintln!("{:7u} {:s} [{:s}]", process.get_koid(), handle_counts_str, c_name(&pname));
    });
    get_root_job_dispatcher().enumerate_children_recursive(&mut walker);
}

#[cfg(console_enabled)]
fn dump_job_list() {
    kprintln!("All jobs:");
    kprintln!("{:>7s} {:s}", "koid", "name");
    let mut walker = make_job_walker(|job: &JobDispatcher| {
        let mut name = [0u8; ZX_MAX_NAME_LEN];
        let status = job.get_name(&mut name);
        debug_assert!(status.is_ok());
        kprintln!("{:7u} '{:s}'", job.get_koid(), c_name(&name));
    });
    get_root_job_dispatcher().enumerate_children_recursive(&mut walker);
}

/// Returns the socket type label (`"datagram"` or `"stream"`) for `SocketDispatcher` options.
#[cfg(console_enabled)]
fn socket_type_str(options: u32) -> &'static str {
    if (options & ZX_SOCKET_DATAGRAM) != 0 { "datagram" } else { "stream" }
}

/// Dumps koid, peer koid, and type-specific details for a peer dispatcher.
#[cfg(console_enabled)]
fn dump_peer_info(obj_type: zx_obj_type_t, disp: &Dispatcher) {
    let koid = disp.get_koid();
    let peer_koid = disp.get_related_koid();

    match obj_type {
        ZX_OBJ_TYPE_CHANNEL => {
            let chan = disp.downcast::<ChannelDispatcher>().expect("dispatcher type is channel");
            let (current, max) = chan.get_message_counts();

            kprintln!("    chan {:7u} {:7u} count {:u} max {:u}", koid, peer_koid, current, max);
        }
        ZX_OBJ_TYPE_SOCKET => {
            let sock = disp.downcast::<SocketDispatcher>().expect("dispatcher type is socket");
            let sock_info = sock.get_info();

            kprintln!(
                "    sock {:s} {:7u} {:7u} buf_avail {:u}",
                socket_type_str(sock_info.options),
                koid,
                peer_koid,
                sock_info.rx_buf_available
            );
        }
        ZX_OBJ_TYPE_FIFO => {
            kprintln!("    fifo {:7u} {:7u}", koid, peer_koid);
        }
        ZX_OBJ_TYPE_EVENTPAIR => {
            kprintln!("    eventpair {:7u} {:7u}", koid, peer_koid);
        }
        ZX_OBJ_TYPE_IOB => {
            let iobuf = disp.downcast::<IoBufferDispatcher>().expect("dispatcher type is iob");

            let region_count = iobuf.region_count();
            kprintln!("    iob {:7u} {:7u} region count {:u}", koid, peer_koid, region_count);
        }

        _ => {
            kprintln!("Unexpected error, peer type not supported.");
        }
    }
}

/// Dumps peer dispatchers of `obj_type` in `process`, optionally filtered by `koid_filter`.
#[cfg(console_enabled)]
fn dump_process_peer_dispatchers(
    obj_type: zx_obj_type_t,
    process: &ProcessDispatcher,
    koid_filter: zx_koid_t,
) {
    let mut pname = [0u8; ZX_MAX_NAME_LEN];
    let mut printed_header = false;

    let _ = process.handle_table().for_each_handle(|_handle, _rights, disp| {
        if disp.get_type() == obj_type {
            let koid = disp.get_koid();
            let peer_koid = disp.get_related_koid();

            if koid_filter != ZX_KOID_INVALID && koid_filter != koid && koid_filter != peer_koid {
                return Ok(());
            }

            if !printed_header {
                let status = process.get_name(&mut pname);
                debug_assert!(status.is_ok());
                kprintln!("{:7u} [{:s}]", process.get_koid(), c_name(&pname));
                printed_header = true;
            }

            dump_peer_info(obj_type, disp);
        }

        Ok(())
    });
}

/// Dumps peer dispatchers of `obj_type` matching process or object koid `id`.
#[cfg(console_enabled)]
fn dump_peer_dispatchers_by_koid(obj_type: zx_obj_type_t, id: zx_koid_t) {
    let pd = ProcessDispatcher::lookup_process_by_id(id);

    if let Some(pd) = pd {
        dump_process_peer_dispatchers(obj_type, &pd, ZX_KOID_INVALID);
    } else {
        let mut walker = make_process_walker(|process: &ProcessDispatcher| {
            dump_process_peer_dispatchers(obj_type, process, id);
        });
        get_root_job_dispatcher().enumerate_children_recursive(&mut walker);
    }
}

/// Dumps all peer dispatchers of `obj_type` across all processes.
#[cfg(console_enabled)]
fn dump_all_peer_dispatchers(obj_type: zx_obj_type_t) {
    let mut walker = make_process_walker(|process: &ProcessDispatcher| {
        dump_process_peer_dispatchers(obj_type, process, ZX_KOID_INVALID);
    });
    get_root_job_dispatcher().enumerate_children_recursive(&mut walker);
}

const RIGHTS_HEADER: &str =
    "dup tr r w x map gpr spr enm des spo gpo sig sigp wt ins mj mp mt ap ms";

fn has_rights(rights: zx_rights_t, desired: zx_rights_t) -> bool {
    (rights & desired) == desired
}

fn format_handle_rights_mask(rights: zx_rights_t, buf: &mut [u8]) -> &[u8] {
    kformat!(
        buf,
        concat!(
            "{:3d} {:2d} {:1d} {:1d} {:1d} {:3d} {:3d} {:3d} {:3d} {:3d} {:3d} {:3d} {:3d} {:4d} ",
            "{:2d} {:3d} {:2d} {:2d} {:2d} {:2d} {:2d}"
        ),
        has_rights(rights, ZX_RIGHT_DUPLICATE),
        has_rights(rights, ZX_RIGHT_TRANSFER),
        has_rights(rights, ZX_RIGHT_READ),
        has_rights(rights, ZX_RIGHT_WRITE),
        has_rights(rights, ZX_RIGHT_EXECUTE),
        has_rights(rights, ZX_RIGHT_MAP),
        has_rights(rights, ZX_RIGHT_GET_PROPERTY),
        has_rights(rights, ZX_RIGHT_SET_PROPERTY),
        has_rights(rights, ZX_RIGHT_ENUMERATE),
        has_rights(rights, ZX_RIGHT_DESTROY),
        has_rights(rights, ZX_RIGHT_SET_POLICY),
        has_rights(rights, ZX_RIGHT_GET_POLICY),
        has_rights(rights, ZX_RIGHT_SIGNAL),
        has_rights(rights, ZX_RIGHT_SIGNAL_PEER),
        has_rights(rights, ZX_RIGHT_WAIT),
        has_rights(rights, ZX_RIGHT_INSPECT),
        has_rights(rights, ZX_RIGHT_MANAGE_JOB),
        has_rights(rights, ZX_RIGHT_MANAGE_PROCESS),
        has_rights(rights, ZX_RIGHT_MANAGE_THREAD),
        has_rights(rights, ZX_RIGHT_APPLY_PROFILE),
        has_rights(rights, ZX_RIGHT_MANAGE_SOCKET)
    )
}

#[cfg(console_enabled)]
struct JobPolicyNameValue {
    name: &'static str,
    value: u32,
}

#[cfg(console_enabled)]
macro_rules! entry {
    ($x:ident) => {
        JobPolicyNameValue { name: stringify!($x), value: $x }
    };
}

#[cfg(console_enabled)]
const JOB_POLICIES: [JobPolicyNameValue; ZX_POL_MAX as usize] = [
    entry!(ZX_POL_BAD_HANDLE),
    entry!(ZX_POL_WRONG_OBJECT),
    entry!(ZX_POL_VMAR_WX),
    entry!(ZX_POL_NEW_ANY),
    entry!(ZX_POL_NEW_VMO),
    entry!(ZX_POL_NEW_CHANNEL),
    entry!(ZX_POL_NEW_EVENT),
    entry!(ZX_POL_NEW_EVENTPAIR),
    entry!(ZX_POL_NEW_PORT),
    entry!(ZX_POL_NEW_SOCKET),
    entry!(ZX_POL_NEW_FIFO),
    entry!(ZX_POL_NEW_TIMER),
    entry!(ZX_POL_NEW_PROCESS),
    entry!(ZX_POL_NEW_PROFILE),
    entry!(ZX_POL_NEW_PAGER),
    entry!(ZX_POL_AMBIENT_MARK_VMO_EXEC),
    entry!(ZX_POL_NEW_IOB),
    entry!(ZX_POL_NEW_SAMPLER),
];

// Missing Policy Id.
#[cfg(console_enabled)]
zr::static_assert!(JOB_POLICIES.len() == ZX_POL_MAX as usize);

#[cfg(console_enabled)]
fn policy_action_to_string(action: u32) -> &'static str {
    if action >= ZX_POL_ACTION_MAX {
        return "INVALID ACTION";
    }

    match action {
        ZX_POL_ACTION_ALLOW => "Allow",
        ZX_POL_ACTION_DENY => "Deny",
        ZX_POL_ACTION_ALLOW_EXCEPTION => "Allow+Exception",
        ZX_POL_ACTION_DENY_EXCEPTION => "Deny+Exception",
        ZX_POL_ACTION_KILL => "Kill",
        _ => "Unknown",
    }
}

#[cfg(console_enabled)]
fn policy_override_to_string(override_val: u32) -> &'static str {
    match override_val {
        ZX_POL_OVERRIDE_ALLOW => "Allow override",
        ZX_POL_OVERRIDE_DENY => "Deny override",
        _ => "Unknown",
    }
}

#[cfg(console_enabled)]
fn slack_mode_to_string(mode: SlackMode) -> &'static str {
    match mode {
        SlackMode::Center => "TIMER_SLACK_CENTER",
        SlackMode::Early => "TIMER_SLACK_EARLY",
        SlackMode::Late => "TIMER_SLACK_LATE",
    }
}

#[cfg(console_enabled)]
fn dump_job_policies(job: &JobDispatcher) {
    let mut jname = [0u8; ZX_MAX_NAME_LEN];
    let status = job.get_name(&mut jname);
    debug_assert!(status.is_ok());
    kprintln!("job {:u} ('{:s}') Basic Policies:", job.get_koid(), c_name(&jname));
    kprintln!("{:<30s}\t{:<15s}\t{:<15s}", "Policy", "Action", "Override");

    let policy = job.get_policy();

    for job_policy in &JOB_POLICIES {
        let action = policy.query_basic_policy(job_policy.value);
        let policy_override = policy.query_basic_policy_override(job_policy.value);

        kprintln!(
            "{:<30s}\t{:<15s}\t{:<15s}",
            job_policy.name,
            policy_action_to_string(action),
            policy_override_to_string(policy_override)
        );
    }

    kprintln!("Slack Policy:");
    let slack = policy.get_timer_slack();
    kprintln!("mode: {:s}", slack_mode_to_string(slack.mode()));
    kprintln!("duration: {}ns", slack.amount().0);
}

#[cfg(console_enabled)]
fn dump_job_policies_by_koid(id: zx_koid_t) {
    let mut walker = make_job_walker(|job: &JobDispatcher| {
        if job.get_koid() != id {
            return;
        }

        dump_job_policies(job);
    });
    get_root_job_dispatcher().enumerate_children_recursive(&mut walker);
}

#[cfg(console_enabled)]
fn dump_process_handles(id: zx_koid_t) {
    let pd = ProcessDispatcher::lookup_process_by_id(id);
    let Some(pd) = pd else {
        kprintln!("process {:u} not found!", id);
        return;
    };

    let mut pname = [0u8; ZX_MAX_NAME_LEN];
    let status = pd.get_name(&mut pname);
    debug_assert!(status.is_ok());
    kprintln!("process {:u} ('{:s}') handles:", id, c_name(&pname));
    kprintln!("{:>7s} {:>10s} {:>10s}: {{{:s}}} [type]", "koid", "handle", "rights", RIGHTS_HEADER);

    let mut total: u32 = 0;
    let _ = pd.handle_table().for_each_handle(|handle, rights, disp| {
        let mut rights_mask = [0u8; RIGHTS_HEADER.len() + 1];
        let rights_mask = format_handle_rights_mask(rights, &mut rights_mask);
        kprintln!(
            "{:7u} {:#10x} {:#10x}: {{{:s}}} [{:s}]",
            disp.get_koid(),
            handle,
            rights,
            rights_mask,
            object_type_to_string(disp.get_type())
        );
        total += 1;
        Ok(())
    });
    kprintln!("total: {:u} handles", total);
}

/// Prints all handles and owning processes for the specified koid.
pub fn dump_handles_for_koid(id: zx_koid_t) {
    if id < ZX_KOID_FIRST {
        kprintln!("invalid koid, non-reserved koids start at {:u}", ZX_KOID_FIRST);
        return;
    }

    /// Wrapper type to let us build a linked list of all child processes.
    #[derive(fbl::Recyclable, SinglyLinkedListContainable)]
    struct ProcessNode {
        #[sll_node]
        node: SinglyLinkedListNode<ProcessNode>,
        proc: RefPtr<ProcessDispatcher>,
    }
    let mut procs: SinglyLinkedList<UniquePtr<ProcessNode>> = SinglyLinkedList::new();

    let mut alloc_failed = false;
    // Enumerate all the children and build the linked list of all processes. This lets us separate
    // the enumeration of the children, which requires holding the job dispatcher lock, with the
    // iteration of the handles, which requires holding the handle table lock. Specifically it
    // ensures we do not take the locks in the order JobDispatcher->HandleTable, as this is invalid.
    let mut find_processes = make_process_walker(|process: &ProcessDispatcher| {
        let p = UniquePtr::try_new(ProcessNode {
            node: SinglyLinkedListNode::new(),
            proc: RefPtr::from_ref(process),
        });
        if let Ok(p) = p {
            procs.push_front(p);
        } else {
            alloc_failed = true;
        }
    });
    get_root_job_dispatcher().enumerate_children_recursive(&mut find_processes);

    if alloc_failed {
        kprintln!("WARNING: Allocation failure, search has been truncated");
    }

    let mut total_proc: u32 = 0;
    let mut total_handles: u32 = 0;

    // Inspect all the handle tables of the processes we previously found.
    for proc in procs.iter() {
        let mut found_handle = false;
        let _ = proc.proc.handle_table().for_each_handle(|_handle, rights, disp| {
            if disp.get_koid() != id {
                return Ok(());
            }

            if total_handles == 0 {
                kprintln!(
                    "handles for koid {:u} ({:s}):",
                    id,
                    object_type_to_string(disp.get_type())
                );
                kprintln!("{:>7s} {:>10s}: {{{:s}}} [name]", "pid", "rights", RIGHTS_HEADER);
            }

            let mut pname = [0u8; ZX_MAX_NAME_LEN];
            let status = proc.proc.get_name(&mut pname);
            debug_assert!(status.is_ok());
            let mut rights_mask = [0u8; RIGHTS_HEADER.len() + 1];
            let rights_mask = format_handle_rights_mask(rights, &mut rights_mask);
            kprintln!(
                "{:7u} {:#10x}: {{{:s}}} [{:s}]",
                proc.proc.get_koid(),
                rights,
                rights_mask,
                c_name(&pname)
            );

            total_handles += 1;
            found_handle = true;
            Ok(())
        });
        total_proc += found_handle as u32;
    }
    if total_handles > 0 {
        kprintln!("total: {:u} handles in {:u} processes", total_handles, total_proc);
    } else {
        kprintln!("no handles found for koid {:u}", id);
    }
}

/// Emits a kernel object record for the kernel and every live process to the trace buffer.
pub fn ktrace_report_live_processes() {
    // PID 0 refers to the kernel.
    kernel_object_always!(
        /* koid */ 0u64,
        ZX_OBJ_TYPE_PROCESS,
        "kernel",
        "job" => Koid(0)
    );

    let mut walker = make_process_walker(|process: &ProcessDispatcher| {
        let mut name = [0u8; ZX_MAX_NAME_LEN];
        let status = process.get_name(&mut name);
        debug_assert!(status.is_ok());
        kernel_object_always!(
            process.get_koid(),
            ZX_OBJ_TYPE_PROCESS,
            c_name(&name),
            "job" => Koid(process.job().get_koid())
        );
    });
    get_root_job_dispatcher().enumerate_children_recursive(&mut walker);
}

/// Length of the buffer filled by [`vmo_rights_to_string`].
#[cfg(console_enabled)]
const RIGHTS_STR_LEN: usize = 6;

/// Returns a string representation of VMO-related rights.
#[cfg(console_enabled)]
fn vmo_rights_to_string(rights: u32, s: &mut [u8; RIGHTS_STR_LEN]) -> &[u8] {
    s[0] = if (rights & ZX_RIGHT_READ) != 0 { b'r' } else { b'-' };
    s[1] = if (rights & ZX_RIGHT_WRITE) != 0 { b'w' } else { b'-' };
    s[2] = if (rights & ZX_RIGHT_EXECUTE) != 0 { b'x' } else { b'-' };
    s[3] = if (rights & ZX_RIGHT_MAP) != 0 { b'm' } else { b'-' };
    s[4] = if (rights & ZX_RIGHT_DUPLICATE) != 0 { b'd' } else { b'-' };
    s[5] = if (rights & ZX_RIGHT_TRANSFER) != 0 { b't' } else { b'-' };
    s
}

/// Prints a header for the columns printed by [`dump_vm_object`].
/// If `handles` is true, the dumped objects are expected to have handle info.
#[cfg(console_enabled)]
fn print_vmo_dump_header(handles: bool) {
    kprintln!(
        "{:s} koid obj                parent #depth #chld #map #shr    size   uncomp   comp name",
        if handles { "      handle rights " } else { "           -      - " }
    );
}

/// Dumps a single-line summary of `vmo` to the console.
#[cfg(console_enabled)]
fn dump_vm_object(
    vmo: &VmObject,
    format_unit: u8,
    handle: zx_handle_t,
    rights: u32,
    koid: zx_koid_t,
) {
    let mut handle_buf = [0u8; 11];
    let handle_str: &[u8] =
        if handle != ZX_HANDLE_INVALID { kformat!(&mut handle_buf, "{:u}", handle) } else { b"-" };

    let mut rights_buf = [0u8; RIGHTS_STR_LEN];
    let rights_str = if rights != 0 { vmo_rights_to_string(rights, &mut rights_buf) } else { b"-" };

    let size_str = FormattedBytes::with_raw_unit(vmo.size() as usize, format_unit);

    let mut uncomp_size = FormattedBytes::empty();
    let mut comp_size = FormattedBytes::empty();
    let mut uncomp_str = "phys";
    let mut comp_str = "phys";
    if vmo.is_paged() {
        let counts: AttributionCounts = vmo.get_attributed_memory();
        uncomp_size.set_size_with_raw_unit(counts.uncompressed_bytes, format_unit);
        comp_size.set_size_with_raw_unit(counts.compressed_bytes, format_unit);
        uncomp_str = uncomp_size.as_str();
        comp_str = comp_size.as_str();
    }

    let mut child_buf = [0u8; 21];
    let child_str: &[u8] = if vmo.child_type() != ChildType::NotChild {
        kformat!(&mut child_buf, "{:u}", vmo.parent_user_id())
    } else {
        b"-"
    };

    let mut name = vmo.get_name();
    if name.as_array()[0] == 0 {
        name = const { NameArray::from_bytes(b"-") };
    }

    kprintln!(
        concat!(
            "  {:>10s} ", // handle
            "{:>6s} ",    // rights
            "{:5u} ",     // koid
            "{:p} ",      // vm_object
            "{:>6s} ",    // child parent koid
            "{:6u} ",     // lookup depth
            "{:5u} ",     // number of children
            "{:4u} ",     // map count
            "{:4u} ",     // share count
            "{:>7s} ",    // size in bytes
            "{:>7s} ",    // uncompressed bytes
            "{:>7s} ",    // compressed bytes
            "{:s}",       // name
        ),
        handle_str,
        rights_str,
        koid,
        core::ptr::from_ref(vmo),
        child_str,
        vmo.debug_lookup_depth(),
        vmo.num_children(),
        vmo.num_mappings(),
        vmo.share_count(),
        size_str,
        uncomp_str,
        comp_str,
        &name
    );
}

/// If `hidden_only` is set, will only dump VMOs that are not mapped
/// into any process:
/// - VMOs that userspace has handles to but does not map
/// - VMOs that are mapped only into kernel space
/// - Kernel-only, unmapped VMOs that have no handles
#[cfg(console_enabled)]
fn dump_all_vm_objects(hidden_only: bool, format_unit: u8) {
    if hidden_only {
        kprintln!("\"Hidden\" VMOs, oldest to newest:");
    } else {
        kprintln!("All VMOs, oldest to newest:");
    }
    print_vmo_dump_header(/* handles */ false);
    // SAFETY: Called from the interactive console in a blockable thread context after
    // `LK_INIT_LEVEL_EARLIEST` with no spinlocks, `ChainLockTransaction`, or `ALL_VMOS.lock` held;
    // the closure does not re-enter `ALL_VMOS.lock` or acquire/drop `RefPtr<VmObject>`.
    let _ = unsafe {
        VmObject::for_each(|vmo| {
            if hidden_only && vmo.is_mapped_by_user() {
                return Ok(());
            }
            dump_vm_object(
                vmo,
                format_unit,
                ZX_HANDLE_INVALID,
                /* rights */ 0,
                /* koid */ vmo.user_id(),
            );
            // TODO(dbort): Dump the VmAspaces (processes) that map the VMO.
            // TODO(dbort): Dump the processes that hold handles to the VMO.
            //     This will be a lot harder to gather.
            Ok(())
        })
    };
    print_vmo_dump_header(/* handles */ false);
}

/// Dump memory held by slices whose parent VMOs have gone away.
#[cfg(console_enabled)]
#[allow(clippy::collapsible_if)]
fn dump_orphaned_slices(format_unit: u8) {
    let mut orphaned: usize = 0;
    let mut total: usize = 0;
    let (mut contig, mut pager, mut anon): (usize, usize, usize) = (0, 0, 0);
    let mut orphaned_bytes: usize = 0;
    // SAFETY: Called from the interactive console in a blockable thread context after
    // `LK_INIT_LEVEL_EARLIEST` with no spinlocks, `ChainLockTransaction`, or `ALL_VMOS.lock` held;
    // the closure does not re-enter `ALL_VMOS.lock` or acquire/drop `RefPtr<VmObject>`.
    let _ = unsafe {
        VmObject::for_each(|vmo| {
            if let Some(paged) = vmo.as_paged() {
                if paged.is_slice() {
                    total += 1;
                    if paged.is_contiguous() {
                        contig += 1;
                    } else if paged.is_user_pager_backed() {
                        pager += 1;
                    } else {
                        anon += 1;
                    }
                    // Orphaned slices will not have a parent ID.
                    if paged.parent_user_id() == 0 {
                        orphaned += 1;
                        // Note that it's possible to accumulate some pages multiple times if some
                        // slices point to the same parent. At the time of writing this, there were
                        // no orphaned slices found. If that changes, it would make sense to
                        // deduplicate.
                        // TODO(https://fxbug.dev/587422973): Pass `VmObject::MAX_SIZE` instead of
                        // non-page-aligned `u64::MAX`.
                        let owner_total = paged
                            .get_attributed_memory_range_in_reference_owner(0, u64::MAX)
                            .total_bytes();
                        // TODO(https://fxbug.dev/587422973): Query both ranges under a single VMO
                        // lock (or use `saturating_sub`) to avoid TOCTOU underflow.
                        let owner_visible =
                            paged.get_attributed_memory_in_reference_owner().total_bytes();
                        debug_assert!(owner_total >= owner_visible);
                        orphaned_bytes = orphaned_bytes.wrapping_add(owner_total - owner_visible);
                    }
                }
            }
            Ok(())
        })
    };
    let orphaned_bytes_str = FormattedBytes::with_raw_unit(orphaned_bytes, format_unit);
    kprintln!(
        concat!(
            "{:u} orphaned slice vmos using {:s}. total slices: {:u} ",
            "(contig {:u}, pager {:u}, anon {:u})\n"
        ),
        orphaned,
        orphaned_bytes_str,
        total,
        contig,
        pager,
        anon
    );
}

/// Prints a single-line summary of an orphaned mapped VMO.
///
/// Outlined so its `NameArray`, `FormattedBytes` buffers, and `kprintln!` argument spills do not
/// inflate the stack frame of [`dump_orphaned_mapped_vmos`]'s `VmObject::for_each` closure.
#[cfg(console_enabled)]
#[inline(never)]
fn dump_orphaned_mapped_vmo(
    type_str: &str,
    vmo: &VmObject,
    range: (u64, u64),
    lower_private_bytes: usize,
    upper_private_bytes: usize,
    total_bytes: usize,
    format_unit: u8,
) {
    let name = vmo.get_name();
    let private_bytes = lower_private_bytes.wrapping_add(upper_private_bytes);
    let private_str = FormattedBytes::with_raw_unit(private_bytes, format_unit);
    let total_str = FormattedBytes::with_raw_unit(total_bytes, format_unit);
    let lower_str = FormattedBytes::with_raw_unit(lower_private_bytes, format_unit);
    let upper_str = FormattedBytes::with_raw_unit(upper_private_bytes, format_unit);
    kprintln!(
        concat!(
            "orphaned {:s}: {:s} in {:u} mapping(s) [range: {:u}, {:u}],",
            " unmapped private {:s} (total {:s}) l:{:s} u:{:s}"
        ),
        type_str,
        &name,
        vmo.num_mappings(),
        range.0,
        range.1,
        &private_str,
        &total_str,
        &lower_str,
        &upper_str
    );
}

/// Unmapped private and total byte counts below and above a VMO's maximal mapped range.
#[cfg(console_enabled)]
struct OrphanedMappedVmoBytes {
    lower_private: usize,
    lower_total: usize,
    upper_private: usize,
    upper_total: usize,
}

/// Returns private and total bytes attributed outside `mapped_range` (`[0, mapped_range.0)` and
/// `[mapped_range.1, paged.size())`) in `paged`'s own VMO offset space.
///
/// For references and slices, queries the backing `VmCowPages` through `paged`'s window so that
/// slice offsets are translated and trimmed to `paged`'s current size under the VMO lock.
#[cfg(console_enabled)]
fn orphaned_mapped_vmo_bytes(
    paged: &VmObjectPaged,
    mapped_range: (u64, u64),
) -> OrphanedMappedVmoBytes {
    let is_reference = paged.is_reference();
    // How much memory is orphaned below the lower bound of the maximal mapped range.
    let (lower_private, lower_total) = {
        let lower = if is_reference {
            paged.get_attributed_memory_in_range_through_reference(0, mapped_range.0)
        } else {
            paged.get_attributed_memory_in_range(0, mapped_range.0)
        };
        (lower.total_private_bytes(), lower.total_bytes())
    };
    // How much memory is orphaned above the upper bound of the maximal mapped range. Pass the
    // maximum non-overflowing length from `mapped_range.1`; the query reads the VMO's size and
    // trims under its lock.
    let upper_len = u64::MAX - mapped_range.1;
    let (upper_private, upper_total) = {
        let upper = if is_reference {
            paged.get_attributed_memory_in_range_through_reference(mapped_range.1, upper_len)
        } else {
            paged.get_attributed_memory_in_range(mapped_range.1, upper_len)
        };
        (upper.total_private_bytes(), upper.total_bytes())
    };
    OrphanedMappedVmoBytes { lower_private, lower_total, upper_private, upper_total }
}

/// Dump memory held on by VMOs that are only referenced by mappings but no VMO handles. Try to find
/// pages that lie outside of any mappings, and ideally should have been reclaimed.
#[cfg(console_enabled)]
fn dump_orphaned_mapped_vmos(format_unit: u8) {
    const ROOT: usize = 0;
    const COW_CLONE: usize = 1;
    const SLICE: usize = 2;
    const REFERENCE: usize = 3;
    const NUM_TYPES: usize = 4;
    const TYPE_STR: [&str; NUM_TYPES] = ["root", "cow", "slice", "ref"];

    // Track orphaned memory vs total memory held by the VMO.
    let mut orphaned = [0usize; NUM_TYPES];
    let mut orphaned_total: usize = 0;
    let mut orphaned_private_bytes = [0usize; NUM_TYPES];
    let mut orphaned_total_bytes = [0usize; NUM_TYPES];

    // Track some additional info about the distribution of VMO types, mapping ranges, etc., that
    // can help inform any heuristics we might use to reclaim the unmapped memory.
    let mut childless = [0usize; NUM_TYPES];
    let mut pager = [0usize; NUM_TYPES];
    let mut non_zero_lower_bound: usize = 0;

    // SAFETY: Called from the interactive console in a blockable thread context after
    // `LK_INIT_LEVEL_EARLIEST` with no spinlocks, `ChainLockTransaction`, or `ALL_VMOS.lock` held.
    // The closure does not re-enter `ALL_VMOS.lock` and neither acquires nor drops any
    // `RefPtr<VmObject>`. The only locks it takes are the VMO's own lock (`is_mapped_by_user`,
    // `children_cannot_access_pages`, `get_maximal_mapped_range`, the attribution queries,
    // `get_name`, and `num_mappings`), the ancestor `VmCowPages` locks taken by the attribution
    // queries' hierarchy walk, `VmObject::ChildObserverLock` (`is_child_observer_valid`), and
    // `VmObject::ChildListLock` (`parent_user_id`, `child_type`, and `num_children`), all of which
    // are ordered after `ALL_VMOS.lock`.
    let _ = unsafe {
        VmObject::for_each(|vmo| {
            let Some(paged) = vmo.as_paged() else {
                return Ok(());
            };
            // If the VMO has handles, it will have a dispatcher, which is also the child observer.
            // So check for a null child observer.
            if !vmo.is_mapped_by_user() || vmo.is_child_observer_valid() {
                return Ok(());
            }
            // - If this is a reference or slice, then check if the parent is alive, because only
            // then could the reference be the only one keeping the parent's VmCowPages alive.
            // (Note that we do not account for sibling references of the same parent, so there is
            // some duplication here. At the time of writing this, there was no orphaned memory
            // found in references so this was not relevant.)
            // - If not a reference, then we need to make sure no child can see into us. See
            // children_cannot_access_pages() for details on how this is determined.
            let is_reference = paged.is_reference();
            let maybe_has_orphaned_memory = if is_reference {
                paged.parent_user_id() == 0
            } else {
                paged.children_cannot_access_pages()
            };
            if !maybe_has_orphaned_memory {
                return Ok(());
            }

            orphaned_total = orphaned_total.wrapping_add(1);
            // Find the maximal range in the VMO that is mapped. There can be races and the
            // mapping(s) could go away by the time we query this range. This is fine since we're
            // not aiming to take a snapshot of the system, just an estimate.
            let Some(range) = vmo.get_maximal_mapped_range() else {
                return Ok(());
            };
            if range.0 > 0 {
                non_zero_lower_bound = non_zero_lower_bound.wrapping_add(1);
            }

            let ty = match paged.child_type() {
                ChildType::NotChild => ROOT,
                ChildType::CowClone => COW_CLONE,
                ChildType::Slice => SLICE,
                ChildType::Reference => REFERENCE,
            };

            orphaned[ty] = orphaned[ty].wrapping_add(1);
            if vmo.num_children() == 0 {
                childless[ty] = childless[ty].wrapping_add(1);
            }
            if paged.is_user_pager_backed() {
                pager[ty] = pager[ty].wrapping_add(1);
            }

            let orphaned_bytes = orphaned_mapped_vmo_bytes(paged, range);

            // Note: `ty == ROOT` can still have `total_bytes > private_bytes` for rehomed CoW
            // clones (whose `parent` was cleared on parent destruction while still sharing a hidden
            // `VmCowPages` parent with siblings) or due to concurrent cloning across separate lock
            // acquisitions.
            let private_bytes =
                orphaned_bytes.lower_private.wrapping_add(orphaned_bytes.upper_private);
            let total_bytes = orphaned_bytes.lower_total.wrapping_add(orphaned_bytes.upper_total);
            orphaned_private_bytes[ty] = orphaned_private_bytes[ty].wrapping_add(private_bytes);
            orphaned_total_bytes[ty] = orphaned_total_bytes[ty].wrapping_add(total_bytes);
            if private_bytes == 0 {
                return Ok(());
            }

            // Dump some info about the VMO since we found orphaned memory.
            dump_orphaned_mapped_vmo(
                TYPE_STR[ty],
                vmo,
                range,
                orphaned_bytes.lower_private,
                orphaned_bytes.upper_private,
                total_bytes,
                format_unit,
            );
            Ok(())
        })
    };

    let mut private_bytes: usize = 0;
    for bytes in orphaned_private_bytes {
        private_bytes = private_bytes.wrapping_add(bytes);
    }
    let private_str = FormattedBytes::with_raw_unit(private_bytes, format_unit);
    let mut total_bytes: usize = 0;
    for bytes in orphaned_total_bytes {
        total_bytes = total_bytes.wrapping_add(bytes);
    }
    let total_str = FormattedBytes::with_raw_unit(total_bytes, format_unit);
    kprintln!(
        concat!(
            "{:u} vmos with mappings only. unmapped private {:s} (total {:s}). ",
            "non-zero lower bound: {:u}"
        ),
        orphaned_total,
        &private_str,
        &total_str,
        non_zero_lower_bound
    );
    kprintln!("DISTRIBUTION");
    for ty in 0..NUM_TYPES {
        let private_str = FormattedBytes::with_raw_unit(orphaned_private_bytes[ty], format_unit);
        let total_str = FormattedBytes::with_raw_unit(orphaned_total_bytes[ty], format_unit);
        kprintln!(
            "{:s} vmos: {:u} (pager {:u}, childless {:u}). private {:s}, total {:s}",
            TYPE_STR[ty],
            orphaned[ty],
            pager[ty],
            childless[ty],
            &private_str,
            &total_str
        );
    }
}

#[cfg(console_enabled)]
fn dump_vm_object_cow_tree(id: zx_koid_t) {
    let mut cow_pages = None;
    // SAFETY: Called from the interactive console in a blockable thread context after
    // `LK_INIT_LEVEL_EARLIEST` with no spinlocks, `ChainLockTransaction`, or `ALL_VMOS.lock` held;
    // the closure does not re-enter `ALL_VMOS.lock` or acquire/drop `RefPtr<VmObject>`. It only
    // takes a `RefPtr<VmCowPages>` via `debug_get_cow_pages`, which takes no locks and does not
    // touch the VMO's refcount: `VmObjectPaged::destroy` removes the VMO from the global list
    // before its fields are dropped, so a VMO found in the list still owns its `cow_pages`, even
    // with a zero refcount. That reference is only dropped after `for_each` returns.
    let status = unsafe {
        VmObject::for_each(|vmo| {
            if vmo.user_id() == id {
                let Some(paged_vmo) = vmo.as_paged() else {
                    kprintln!("vmo {:u} is not paged", id);
                    return Err(Status::STOP);
                };
                cow_pages = paged_vmo.debug_get_cow_pages();
                return Err(Status::STOP);
            }
            Ok(())
        })
    };
    if status.is_ok() {
        kprintln!("vmo {:u} not found", id);
        return;
    }
    let Some(mut cow) = cow_pages else {
        return;
    };
    // Walks up to the root of the tree from the `VmCowPages` returned by `debug_get_cow_pages` and
    // dumps it; the reference is released when `cow` is dropped.
    while let Some(parent) = cow.debug_get_parent() {
        cow = parent;
    }
    cow.debug_dump_tree();
}

/// Dumps VMOs under a `VmAspace`.
#[cfg(console_enabled)]
struct AspaceVmoDumper {
    format_unit: u8,
}

#[cfg(console_enabled)]
impl AspaceVmoDumper {
    fn new(format_unit: u8) -> Self {
        Self { format_unit }
    }
}

#[cfg(console_enabled)]
impl VmEnumerator for AspaceVmoDumper {
    fn on_vm_mapping(
        &mut self,
        map: &VmMapping,
        _vmar: &VmAddressRegion,
        _depth: u32,
        guard: Pin<&mut VmAspaceGuard<'_>>,
    ) -> Status {
        let vmo: RefPtr<VmObject> = map.live_object_locked(guard.token()).clone();
        dump_vm_object(
            &vmo,
            self.format_unit,
            ZX_HANDLE_INVALID,
            /* rights */ 0,
            /* koid */ vmo.user_id(),
        );
        Status::NEXT
    }
}

/// Dumps all VMOs associated with a process.
#[cfg(console_enabled)]
fn dump_process_vm_objects(id: zx_koid_t, format_unit: u8) {
    let pd = ProcessDispatcher::lookup_process_by_id(id);
    let Some(pd) = pd else {
        kprintln!("process not found!");
        return;
    };

    kprintln!("process [{:u}]:", id);
    kprintln!("Handles to VMOs:");
    print_vmo_dump_header(/* handles */ true);
    let mut count: i32 = 0;
    let mut total_size: u64 = 0;
    let mut total_alloc: u64 = 0;
    let mut total_compressed: u64 = 0;
    let _ = pd.handle_table().for_each_handle(|handle, rights, disp| {
        let vmod = disp.downcast::<VmObjectDispatcher>();
        let Some(vmod) = vmod else {
            return Ok(());
        };
        let vmo = vmod.vmo();
        dump_vm_object(vmo, format_unit, handle, rights, vmod.get_koid());

        // TODO: Doesn't handle the case where a process has multiple
        // handles to the same VMO; will double-count all of these totals.
        count += 1;
        total_size = total_size.wrapping_add(vmo.size());
        // TODO: Doing this twice (here and in dump_vm_object) is a waste of
        // work, and can get out of sync.
        let counts: AttributionCounts = vmo.get_attributed_memory();
        total_alloc = total_alloc.wrapping_add(counts.uncompressed_bytes as u64);
        total_compressed = total_compressed.wrapping_add(counts.compressed_bytes as u64);
        Ok(())
    });
    kprintln!(
        "  total: {} VMOs, size {:s}, alloc {:s} compressed {:s}",
        count,
        FormattedBytes::with_raw_unit(total_size as usize, format_unit),
        FormattedBytes::with_raw_unit(total_alloc as usize, format_unit),
        FormattedBytes::with_raw_unit(total_compressed as usize, format_unit)
    );

    // Call dump_vm_object() on all VMOs under the process's VmAspace.
    kprintln!("Mapped VMOs:");
    print_vmo_dump_header(/* handles */ false);
    let mut avd = AspaceVmoDumper::new(format_unit);
    pd.enumerate_aspace_children(&mut avd);
    print_vmo_dump_header(/* handles */ false);
}

#[cfg(console_enabled)]
fn kill_process(id: zx_koid_t) {
    // search the process list and send a kill if found
    let pd = ProcessDispatcher::lookup_process_by_id(id);
    let Some(pd) = pd else {
        kprintln!("process not found!");
        return;
    };
    // if found, outside of the lock hit it with kill
    kprintln!("killing process {:u}", id);
    pd.kill(ZX_TASK_RETCODE_SYSCALL_KILL);
}

#[cfg(console_enabled)]
fn dump_process_address_space(id: zx_koid_t) {
    let pd = ProcessDispatcher::lookup_process_by_id(id);
    let Some(pd) = pd else {
        kprintln!("process {:u} not found!", id);
        return;
    };

    pd.dump_aspace();
}

/// Prints (with the supplied prefix) the number of mapped, committed bytes for
/// each process in the system whose committed memory > `min_bytes`. Does not
/// take sharing into account, and does not count unmapped VMOs.
#[cfg(console_enabled)]
fn dump_process_memory_usage(prefix: &str, min_bytes: usize) {
    let mut walker = make_process_walker(|process: &ProcessDispatcher| {
        let counts: AttributionCounts = process.get_attributed_memory();
        if counts.uncompressed_bytes >= min_bytes {
            let mut pname = [0u8; ZX_MAX_NAME_LEN];
            let status = process.get_name(&mut pname);
            debug_assert!(status.is_ok());
            kprintln!(
                "{:s}proc {:5u} {:4u}M '{:s}'",
                prefix,
                process.get_koid(),
                counts.uncompressed_bytes / MB,
                c_name(&pname)
            );
        }
    });
    get_root_job_dispatcher().enumerate_children_recursive(&mut walker);
}

#[cfg(console_enabled)]
const MB: usize = 1024 * 1024;

#[cfg(console_enabled)]
static MWD_LIMIT_BYTES: AtomicUsize = AtomicUsize::new(32 * MB);
#[cfg(console_enabled)]
static MWD_RUNNING: AtomicBool = AtomicBool::new(false);

#[cfg(console_enabled)]
static HWD_LIMIT: AtomicUsize = AtomicUsize::new(1024);
#[cfg(console_enabled)]
static HWD_RUNNING: AtomicBool = AtomicBool::new(false);

#[cfg(console_enabled)]
fn dump_process_list_key_map() {
    kprintln!("id  : process id number");
    kprintln!("#h  : total number of handles");
    kprintln!("#jb : number of job handles");
    kprintln!("#pr : number of process handles");
    kprintln!("#th : number of thread handles");
    kprintln!("#vo : number of vmo handles");
    kprintln!("#vm : number of virtual memory address region handles");
    kprintln!("#ch : number of channel handles");
    kprintln!("#ev : number of event and event pair handles");
    kprintln!("#po : number of port handles");
    kprintln!("#so: number of sockets");
    kprintln!("#tm : number of timers");
    kprintln!("#fi : number of fifos");
    kprintln!("#?? : number of all other handle types");
}

#[cfg(console_enabled)]
fn dump_handle_rights_key_map() {
    kprintln!("dup : ZX_RIGHT_DUPLICATE");
    kprintln!("tr  : ZX_RIGHT_TRANSFER");
    kprintln!("r   : ZX_RIGHT_READ");
    kprintln!("w   : ZX_RIGHT_WRITE");
    kprintln!("x   : ZX_RIGHT_EXECUTE");
    kprintln!("map : ZX_RIGHT_MAP");
    kprintln!("gpr : ZX_RIGHT_GET_PROPERTY");
    kprintln!("spr : ZX_RIGHT_SET_PROPERTY");
    kprintln!("enm : ZX_RIGHT_ENUMERATE");
    kprintln!("des : ZX_RIGHT_DESTROY");
    kprintln!("spo : ZX_RIGHT_SET_POLICY");
    kprintln!("gpo : ZX_RIGHT_GET_POLICY");
    kprintln!("sig : ZX_RIGHT_SIGNAL");
    kprintln!("sigp: ZX_RIGHT_SIGNAL_PEER");
    kprintln!("wt  : ZX_RIGHT_WAIT");
    kprintln!("ins : ZX_RIGHT_INSPECT");
    kprintln!("mj  : ZX_RIGHT_MANAGE_JOB");
    kprintln!("mp  : ZX_RIGHT_MANAGE_PROCESS");
    kprintln!("mt  : ZX_RIGHT_MANAGE_THREAD");
    kprintln!("ap  : ZX_RIGHT_APPLY_PROFILE");
    kprintln!("ms  : ZX_RIGHT_MANAGE_SOCKET");
}

/// Dumps an address space based on the arg.
#[cfg(console_enabled)]
fn dump_address_space(arg: &CmdArgs) {
    if "kernel".starts_with(arg.as_str()) {
        // The arg is a prefix of "kernel".
        VmAspace::kernel_aspace().dump();
    } else {
        dump_process_address_space(arg.arg_uint);
    }
}

#[cfg(console_enabled)]
fn dump_handle_table() {
    kprintln!("outstanding handles: {}", HandleTableArena::diagnostic_count());
    HandleTableArena::dump();
}

#[cfg(console_enabled)]
extern "C" fn hwd_thread(_arg: *mut c_void) -> i32 {
    static PREVIOUS_HANDLE_COUNT: AtomicUsize = AtomicUsize::new(0);

    loop {
        let handle_count = HandleTableArena::diagnostic_count();
        let prev = PREVIOUS_HANDLE_COUNT.load(Ordering::Relaxed);
        if handle_count != prev {
            let limit = HWD_LIMIT.load(Ordering::Relaxed);
            if handle_count > limit {
                kprintln!(
                    "HandleWatchdog! {} handles outstanding (greater than limit {})",
                    handle_count,
                    limit
                );
            } else if prev > limit {
                kprintln!(
                    "HandleWatchdog! {} handles outstanding (dropping below limit {})",
                    handle_count,
                    limit
                );
            }
        }

        PREVIOUS_HANDLE_COUNT.store(handle_count, Ordering::Relaxed);

        let _ = thread::sleep_relative(DurationMono::from_seconds(1));
    }
}

#[cfg(console_enabled)]
extern "C" fn mwd_thread(_arg: *mut c_void) -> i32 {
    loop {
        let _ = thread::sleep_relative(DurationMono::from_seconds(1));
        let mut delete_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
        // SAFETY: `delete_scope` is fresh stack storage not active on any thread, and
        // `_deferred_delete` drops at loop-body exit before the next sleep. `mwd_thread` runs on
        // an initialized kernel `Thread` in blockable thread context (`!blocking_disallowed()`)
        // with interrupts enabled and no locks held.
        let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };
        dump_process_memory_usage("MemoryHog! ", MWD_LIMIT_BYTES.load(Ordering::Relaxed));
    }
}

/// # Safety
///
/// `argv` must point to a valid array of `CmdArgs` of length `argc`, with `argc >= 1`.
#[cfg(console_enabled)]
unsafe extern "C" fn cmd_diagnostics(argc: c_int, argv: *const CmdArgs, _flags: u32) -> c_int {
    let rc: c_int = 0;
    // SAFETY: The console framework guarantees `argv` points to `argc` valid `CmdArgs` elements.
    let argv = unsafe { core::slice::from_raw_parts(argv, argc as usize) };

    'usage: {
        if argc < 2 {
            kprintln!("not enough arguments:");
            break 'usage;
        }

        if argv[1].as_str() == "mwd" {
            if argc == 3 {
                MWD_LIMIT_BYTES
                    .store((argv[2].arg_uint as usize).wrapping_mul(MB), Ordering::Relaxed);
            }
            if !MWD_RUNNING.load(Ordering::Relaxed) {
                // SAFETY: `c"mwd".as_ptr()` is a valid NUL-terminated C string, and `mwd_thread`
                // does not dereference its null `arg`.
                if let Ok(t) =
                    unsafe { thread::create(c"mwd".as_ptr(), mwd_thread, ptr::null_mut()) }
                {
                    MWD_RUNNING.store(true, Ordering::Relaxed);
                    // SAFETY: `t` was just created and has not been resumed or joined.
                    unsafe { t.resume() };
                }
            }
        } else if argv[1].as_str() == "ps" {
            if argc == 3 && argv[2].as_str() == "help" {
                dump_process_list_key_map();
            } else {
                dump_process_list();
            }
        } else if argv[1].as_str() == "jobs" {
            dump_job_list();
        } else if argv[1].as_str() == "jobpol" {
            if argc < 3 {
                break 'usage;
            }
            dump_job_policies_by_koid(argv[2].arg_uint);
        } else if argv[1].as_str() == "hwd" {
            if argc == 3 {
                HWD_LIMIT.store(argv[2].arg_uint as usize, Ordering::Relaxed);
            }
            if !HWD_RUNNING.load(Ordering::Relaxed) {
                // SAFETY: `c"hwd".as_ptr()` is a valid NUL-terminated C string, and `hwd_thread`
                // does not dereference its null `arg`.
                if let Ok(t) =
                    unsafe { thread::create(c"hwd".as_ptr(), hwd_thread, ptr::null_mut()) }
                {
                    HWD_RUNNING.store(true, Ordering::Relaxed);
                    // SAFETY: `t` was just created and has not been resumed or joined.
                    unsafe { t.resume() };
                }
            }
        } else if argv[1].as_str() == "ht" {
            if argc < 3 {
                break 'usage;
            }
            dump_process_handles(argv[2].arg_uint);
        } else if argv[1].as_str() == "ch" {
            if argc == 3 {
                dump_peer_dispatchers_by_koid(ZX_OBJ_TYPE_CHANNEL, argv[2].arg_uint);
            } else {
                dump_all_peer_dispatchers(ZX_OBJ_TYPE_CHANNEL);
            }
        } else if argv[1].as_str() == "sock" {
            if argc == 3 {
                dump_peer_dispatchers_by_koid(ZX_OBJ_TYPE_SOCKET, argv[2].arg_uint);
            } else {
                dump_all_peer_dispatchers(ZX_OBJ_TYPE_SOCKET);
            }
        } else if argv[1].as_str() == "fifo" {
            if argc == 3 {
                dump_peer_dispatchers_by_koid(ZX_OBJ_TYPE_FIFO, argv[2].arg_uint);
            } else {
                dump_all_peer_dispatchers(ZX_OBJ_TYPE_FIFO);
            }
        } else if argv[1].as_str() == "eventpair" {
            if argc == 3 {
                dump_peer_dispatchers_by_koid(ZX_OBJ_TYPE_EVENTPAIR, argv[2].arg_uint);
            } else {
                dump_all_peer_dispatchers(ZX_OBJ_TYPE_EVENTPAIR);
            }
        } else if argv[1].as_str() == "iob" {
            if argc == 3 {
                dump_peer_dispatchers_by_koid(ZX_OBJ_TYPE_IOB, argv[2].arg_uint);
            } else {
                dump_all_peer_dispatchers(ZX_OBJ_TYPE_IOB);
            }
        } else if argv[1].as_str() == "vmos" {
            if argc < 3 {
                break 'usage;
            }
            let mut format_unit: u8 = 0;
            if argc >= 4 {
                if let Some(rest) = argv[3].as_str().strip_prefix("-u") {
                    format_unit = if rest.is_empty() { 0 } else { rest.as_bytes()[0] };
                } else {
                    kprintln!("dunno '{:cs}'", argv[3].arg_str);
                    break 'usage;
                }
            }
            if argv[2].as_str() == "all" {
                dump_all_vm_objects(false, format_unit);
            } else if argv[2].as_str() == "hidden" {
                dump_all_vm_objects(true, format_unit);
            } else if argv[2].as_str() == "orphaned" {
                dump_orphaned_slices(format_unit);
                dump_orphaned_mapped_vmos(format_unit);
            } else {
                dump_process_vm_objects(argv[2].arg_uint, format_unit);
            }
        } else if argv[1].as_str() == "cow-tree" {
            if argc < 3 {
                break 'usage;
            }
            dump_vm_object_cow_tree(argv[2].arg_uint);
        } else if argv[1].as_str() == "kill" {
            if argc < 3 {
                break 'usage;
            }
            kill_process(argv[2].arg_uint);
        } else if argv[1].as_str() == "asd" {
            if argc < 3 {
                break 'usage;
            }
            dump_address_space(&argv[2]);
        } else if argv[1].as_str() == "htinfo" {
            if argc != 2 {
                break 'usage;
            }
            dump_handle_table();
        } else if argv[1].as_str() == "koid" {
            if argc < 3 {
                break 'usage;
            }

            if argv[2].as_str() == "help" {
                dump_handle_rights_key_map();
            } else {
                dump_handles_for_koid(argv[2].arg_uint);
            }
        } else {
            kprintln!("unrecognized subcommand '{:cs}'", argv[1].arg_str);
            break 'usage;
        }
        return rc;
    }

    kprintln!("{:cs} ps                : list processes", argv[0].arg_str);
    kprintln!(
        "{:cs} ps help           : print header label descriptions for 'ps'",
        argv[0].arg_str
    );
    kprintln!("{:cs} jobs              : list jobs", argv[0].arg_str);
    kprintln!("{:cs} jobpol <koid>     : print policies for given job", argv[0].arg_str);
    kprintln!("{:cs} mwd  <mb>         : memory watchdog", argv[0].arg_str);
    kprintln!("{:cs} ht   <pid>        : dump process handles", argv[0].arg_str);
    kprintln!("{:cs} hwd  <count>      : handle watchdog", argv[0].arg_str);
    kprintln!("{:cs} vmos <pid>|all|hidden|orphaned [-u?]", argv[0].arg_str);
    kprintln!("                     : dump process/all/hidden/orphaned VMOs");
    kprintln!("                 -u? : fix all sizes to the named unit");
    kprintln!("                       where ? is one of [BkMGTPE]");
    kprintln!(
        "{:cs} cow-tree <vmo>    : dump the copy-on-write tree for a vmo koid",
        argv[0].arg_str
    );
    kprintln!("{:cs} kill <pid>        : kill process", argv[0].arg_str);
    kprintln!("{:cs} asd  <pid>|kernel : dump process/kernel address space", argv[0].arg_str);
    kprintln!("{:cs} htinfo            : handle table info", argv[0].arg_str);
    kprintln!("{:cs} koid <koid>       : list all handles for a koid", argv[0].arg_str);
    kprintln!(
        "{:cs} koid help         : print header label descriptions for 'koid'",
        argv[0].arg_str
    );
    kprintln!(
        "{:cs} ch   <koid>       : dump channels for pid or for all processes,",
        argv[0].arg_str
    );
    kprintln!("                       or processes for channel koid");
    kprintln!(
        "{:cs} sock <koid>       : dump sockets for pid or for all processes,",
        argv[0].arg_str
    );
    kprintln!("                       or processes for socket koid");
    kprintln!(
        "{:cs} fifo <koid>       : dump fifos for pid or for all processes,",
        argv[0].arg_str
    );
    kprintln!("                       or processes for fifo koid");
    kprintln!(
        "{:cs} eventpair <koid>  : dump event pairs for pid or for all processes,",
        argv[0].arg_str
    );
    kprintln!("                       or processes for eventpair koid");
    kprintln!(
        "{:cs} iob <koid>        : dump io buffers for pid or for all processes,",
        argv[0].arg_str
    );
    kprintln!("                       or processes for io buffer koid");
    -1
}

#[cfg(console_enabled)]
static_command!(
    CMD_ZX,
    c"zx".as_ptr(),
    c"kernel object diagnostics".as_ptr(),
    cmd_diagnostics,
    CMD_AVAIL_NORMAL
);

/// Kernel unit tests for object diagnostics.
#[cfg(all(ktest, console_enabled))]
#[unittest::suite(name = "diagnostics")]
mod tests {
    use super::{dump_orphaned_mapped_vmos, orphaned_mapped_vmo_bytes, socket_type_str};
    use crate::object::socket_dispatcher::SocketDispatcher;
    use crate::vm::arch_vm_aspace::{ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_USER};
    use crate::vm::pmm::ALLOC_FLAG_ANY;
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm_aspace::{Type, VmAspace};
    use crate::vm::vm_object::{ChildType, Resizability, SnapshotType, VmObjectInterface};
    use crate::vm::vm_object_paged::VmObjectPaged;
    use core::cell::Cell;
    use core::mem::DropGuard;
    use fbl::NameArray;
    use unittest::{
        assert_ok, expect_eq, expect_false, expect_gt, expect_lt, expect_true, unwrap_ok,
        unwrap_some,
    };
    use zx_types::{ZX_SOCKET_DATAGRAM, ZX_SOCKET_STREAM};

    /// Verifies stream vs. datagram socket type formatting.
    #[test]
    fn test_socket_type_str() {
        let (stream_ep0, _stream_ep1, _) = unwrap_ok!(SocketDispatcher::create(ZX_SOCKET_STREAM));
        let (datagram_ep0, _datagram_ep1, _) =
            unwrap_ok!(SocketDispatcher::create(ZX_SOCKET_DATAGRAM));

        expect_true!(socket_type_str(stream_ep0.dispatcher().get_info().options) == "stream");
        expect_true!(socket_type_str(datagram_ep0.dispatcher().get_info().options) == "datagram");
    }

    /// Verifies `dump_orphaned_mapped_vmos` handles rehomed CoW clones with shared pages.
    #[test]
    fn test_dump_orphaned_mapped_vmos_rehomed_cow_clone() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let page_size = page::SIZE as u64;

        let parent = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, 3 * page_size));
        assert_ok!(parent.commit_range(0, 3 * page_size));

        let clone1_vmo = unwrap_ok!(parent.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            3 * page_size,
            false,
        ));
        let _clone2_vmo = unwrap_ok!(parent.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            3 * page_size,
            false,
        ));
        // Dropping `parent` rehomes `clone1` and `clone2` so `child_type()` becomes `NotChild`
        // (`ROOT`) while page 0 remains shared through their hidden `VmCowPages` parent.
        drop(parent);

        let clone1 = unwrap_some!(clone1_vmo.as_paged());
        // Fork page 2 in `clone1` so it also has private unmapped bytes above the mapped page,
        // exercising the per-VMO print helper in `dump_orphaned_mapped_vmos`.
        assert_ok!(clone1.write(2 * page_size, &[1u8]));

        let aspace = unwrap_some!(VmAspace::create(
            Type::User,
            &const { NameArray::from_bytes(b"diag-test-aspace") }
        ));
        let destroy_ok = Cell::new(false);
        {
            let aspace = DropGuard::new(aspace, |aspace| {
                destroy_ok.set(aspace.destroy().is_ok());
            });
            let root_vmar = unwrap_some!(aspace.root_vmar());
            // Map only the middle page so page 0 is unmapped below and page 2 is unmapped above.
            let _mapping = unwrap_ok!(root_vmar.create_vm_mapping_no_overwrite(
                0,
                page::SIZE,
                0,
                0,
                clone1_vmo.clone(),
                page_size,
                ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
            ));

            expect_true!(clone1_vmo.is_mapped_by_user());
            expect_false!(clone1_vmo.is_child_observer_valid());
            expect_true!(clone1.children_cannot_access_pages());
            expect_eq!(clone1.child_type(), ChildType::NotChild);
            let range = unwrap_some!(clone1_vmo.get_maximal_mapped_range());
            expect_eq!(range.0, page_size);
            expect_eq!(range.1, 2 * page_size);

            let lower = clone1.get_attributed_memory_in_range(0, page_size);
            expect_lt!(lower.total_private_bytes(), lower.total_bytes());
            let upper = clone1.get_attributed_memory_in_range(2 * page_size, 3 * page_size);
            expect_gt!(upper.total_private_bytes(), 0);

            dump_orphaned_mapped_vmos(0);
        }
        expect_true!(destroy_ok.get());
    }

    /// Verifies orphaned lower/upper byte attribution for roots, references, and slices.
    #[test]
    fn test_orphaned_mapped_vmo_bytes() {
        const PAGE_SIZE: u64 = ::page::SIZE as u64;
        const PAGE_SIZE_USIZE: usize = ::page::SIZE;

        let _scanner_disable = AutoVmScannerDisable::new();

        // Non-resizable 4-page root with pages 0, 2, and 3 committed (page 1 uncommitted).
        let root = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, 4 * PAGE_SIZE));
        root.vmo().set_user_id(0x100);
        assert_ok!(root.commit_range(0, PAGE_SIZE));
        assert_ok!(root.commit_range(2 * PAGE_SIZE, 2 * PAGE_SIZE));

        let bytes = orphaned_mapped_vmo_bytes(&root, (0, PAGE_SIZE));
        expect_eq!(bytes.lower_total, 0);
        expect_eq!(bytes.upper_total, 2 * PAGE_SIZE_USIZE);

        let bytes = orphaned_mapped_vmo_bytes(&root, (PAGE_SIZE, 2 * PAGE_SIZE));
        expect_eq!(bytes.lower_total, PAGE_SIZE_USIZE);
        expect_eq!(bytes.upper_total, 2 * PAGE_SIZE_USIZE);

        // Mapping extending past VMO end saturates upper length to zero.
        let bytes = orphaned_mapped_vmo_bytes(&root, (2 * PAGE_SIZE, 5 * PAGE_SIZE));
        expect_eq!(bytes.lower_total, PAGE_SIZE_USIZE);
        expect_eq!(bytes.upper_total, 0);

        // Mapping starting past VMO end counts all VMO pages in lower and zero in upper.
        let bytes = orphaned_mapped_vmo_bytes(&root, (5 * PAGE_SIZE, 6 * PAGE_SIZE));
        expect_eq!(bytes.lower_total, 3 * PAGE_SIZE_USIZE);
        expect_eq!(bytes.upper_total, 0);

        // Slice at offset `PAGE_SIZE` covering `[PAGE_SIZE, 3 * PAGE_SIZE)` of `root`:
        // slice page 0 (owner page 1) is uncommitted, slice page 1 (owner page 2) is committed,
        // and owner pages 0 and 3 lie outside the slice window.
        let slice = unwrap_ok!(root.create_child_slice(PAGE_SIZE, 2 * PAGE_SIZE, true));
        let slice_paged = unwrap_some!(slice.as_paged());

        // Mapped at `[0, PAGE_SIZE)`: upper unmapped range is slice `[PAGE_SIZE, 2 * PAGE_SIZE)`
        // (owner `[2 * PAGE_SIZE, 3 * PAGE_SIZE)`), which holds 1 committed page.
        let bytes = orphaned_mapped_vmo_bytes(slice_paged, (0, PAGE_SIZE));
        expect_eq!(bytes.lower_total, 0);
        expect_eq!(bytes.upper_total, PAGE_SIZE_USIZE);

        // Mapped at `[PAGE_SIZE, 2 * PAGE_SIZE)`: lower unmapped range is slice `[0, PAGE_SIZE)`
        // (owner `[PAGE_SIZE, 2 * PAGE_SIZE)`), which is uncommitted (must not count owner page 0).
        let bytes = orphaned_mapped_vmo_bytes(slice_paged, (PAGE_SIZE, 2 * PAGE_SIZE));
        expect_eq!(bytes.lower_total, 0);
        expect_eq!(bytes.upper_total, 0);

        // Commit owner page 1 (slice page 0) and drop `root` so `slice` is orphaned.
        assert_ok!(root.commit_range(PAGE_SIZE, PAGE_SIZE));
        drop(root);
        expect_eq!(slice.parent_user_id(), 0);

        let bytes = orphaned_mapped_vmo_bytes(slice_paged, (0, PAGE_SIZE));
        expect_eq!(bytes.lower_total, 0);
        expect_eq!(bytes.upper_total, PAGE_SIZE_USIZE);

        let bytes = orphaned_mapped_vmo_bytes(slice_paged, (PAGE_SIZE, 2 * PAGE_SIZE));
        expect_eq!(bytes.lower_total, PAGE_SIZE_USIZE);
        expect_eq!(bytes.upper_total, 0);

        // Mapping past the slice end must trim to the slice window (2 pages, not 3 or 4).
        let bytes = orphaned_mapped_vmo_bytes(slice_paged, (3 * PAGE_SIZE, 4 * PAGE_SIZE));
        expect_eq!(bytes.lower_total, 2 * PAGE_SIZE_USIZE);
        expect_eq!(bytes.upper_total, 0);

        // Resizable plain reference tracks resizes under the VMO lock.
        let resizable = unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            VmObjectPaged::RESIZABLE,
            4 * PAGE_SIZE,
        ));
        assert_ok!(resizable.commit_range(0, 4 * PAGE_SIZE));
        let (reference, _) =
            unwrap_ok!(resizable.create_child_reference(Resizability::Resizable, 0, 0, true));
        let reference_paged = unwrap_some!(reference.as_paged());

        let bytes = orphaned_mapped_vmo_bytes(reference_paged, (0, PAGE_SIZE));
        expect_eq!(bytes.lower_total, 0);
        expect_eq!(bytes.upper_total, 3 * PAGE_SIZE_USIZE);

        assert_ok!(resizable.resize(2 * PAGE_SIZE));
        let bytes = orphaned_mapped_vmo_bytes(reference_paged, (0, PAGE_SIZE));
        expect_eq!(bytes.lower_total, 0);
        expect_eq!(bytes.upper_total, PAGE_SIZE_USIZE);

        let bytes = orphaned_mapped_vmo_bytes(reference_paged, (3 * PAGE_SIZE, 4 * PAGE_SIZE));
        expect_eq!(bytes.lower_total, 2 * PAGE_SIZE_USIZE);
        expect_eq!(bytes.upper_total, 0);
    }
}
