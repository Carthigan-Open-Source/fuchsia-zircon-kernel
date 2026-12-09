// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::{OwnedWaitQueue, assume_locked, assume_synchronized_read_only, same_thread};
use crate::counters::define_kcounter;
use crate::kconcurrent::{
    Action, ChainLockProof, ChainLockResult, ChainLockTransaction, ChainLockTransactionToken,
    ChainLocked, DONE, EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION, OwnerGuard, TransactionResult,
    assert_no_transaction_active, clt_tag,
};
use crate::kernel::scheduler;
use crate::kernel::scheduler::{
    BaseProfile, EffectiveProfile, InheritedProfileValues, PiNode, PiNodeRef, SchedDiscipline,
    SchedDuration, SchedUtilization, SchedWeight, WaitQueueInheritedSchedulerState,
};
use crate::kernel::thread::{PreemptDisabledToken, Thread};
use crate::kernel::wait_queue::{ForceInheritance, assert_in_wait_queue};
use core::ptr::NonNull;

// Notes on the defined kernel counters.
//
// Adjustments (aka promotions and demotions)
// The number of times that a thread either gained or lost inherited profile
// pressure as a result of a PI event.
//
// Note that the number of promotions does not have to equal the number of
// demotions in the system.  For example, a thread could slowly gain weight as
// fair scheduled threads join a wait queue it owns, then suddenly drop
// back down to its base profile when the thread releases ownership of the
// queue.
//
// In addition to simple promotions and demotions, the number of threads whose
// effective profile changed as a result of another thread's base profile
// changing is also tracked, although whether these changes amount to a
// promotion or a demotion is not computed.
//
// Max chain traversal.
// The maximum traversed length of a PI chain during execution of the propagation
// algorithm.
//
// The length of a propagation chain is defined as the number of nodes in an
// inheritance graph which are affected by a propagation event.  For example, if
// a thread (T1) blocks in an owned wait queue (OWQ1), adding an edge between
// them, and the wait queue has no owner, then the propagation event's chain
// length is 1. This is regardless of whether or not the blocking thread
// currently owns one or more wait queues upstream from it. The OWQ1's IPVs were
// updated, but no other nodes in the graph were affected.  If the OWQ1 had been
// owned by a running/runnable thread (T2), then the chain length of the
// operation would have been two instead, since both OWQ1 and T2 needed to be
// visited and updated.
define_kcounter!(PI_PROMOTIONS, "kernel.pi.adj.promotions", Sum);
define_kcounter!(PI_DEMOTIONS, "kernel.pi.adj.demotions", Sum);
define_kcounter!(PI_BP_CHANGED, "kernel.pi.adj.bp_changed", Sum);
define_kcounter!(MAX_PI_CHAIN_TRAVERSE, "kernel.pi.max_chain_traverse", Max);

/// Option bits for a [`ChainLengthTracker`].
struct ChainLengthTrackerOpt;

impl ChainLengthTrackerOpt {
    const NONE: u32 = 0;
    const RECORD_MAX_LENGTH: u32 = 1;
    const ENFORCE_LENGTH_GUARD: u32 = 2;
}

// We enforce the length guard in everything but release builds. Note that the max length counter
// is only maintained when the length guard is enforced, since `ChainLengthTracker`'s `Drop` gates
// it on `ENFORCE_LENGTH_GUARD` rather than on `RECORD_MAX_LENGTH`.
const ENABLE_PI_CHAIN_GUARDS: u32 = if !cfg!(lk_debuglevel = "0") {
    ChainLengthTrackerOpt::ENFORCE_LENGTH_GUARD
} else {
    ChainLengthTrackerOpt::NONE
};

const DEFAULT_CHAIN_LENGTH_TRACKER_OPT: u32 =
    ChainLengthTrackerOpt::RECORD_MAX_LENGTH | ENABLE_PI_CHAIN_GUARDS;

/// Tracks the number of nodes visited during a PI propagation operation, maintaining the
/// `kernel.pi.max_chain_traverse` counter and (optionally) enforcing a maximum chain length.
struct ChainLengthTracker<const OPTIONS: u32 = DEFAULT_CHAIN_LENGTH_TRACKER_OPT> {
    nodes_visited: u32,
}

impl<const OPTIONS: u32> ChainLengthTracker<OPTIONS> {
    #[inline(always)]
    fn new() -> Self {
        Self { nodes_visited: 0 }
    }

    #[inline(always)]
    fn node_visited(&mut self) {
        if OPTIONS != ChainLengthTrackerOpt::NONE {
            self.nodes_visited = self.nodes_visited.wrapping_add(1);
        }

        if (OPTIONS & ChainLengthTrackerOpt::ENFORCE_LENGTH_GUARD) != ChainLengthTrackerOpt::NONE {
            const MAX_CHAIN_LEN: u32 = 2048;
            assert!(self.nodes_visited <= MAX_CHAIN_LEN, "visited {}", self.nodes_visited);
        }
    }
}

impl<const OPTIONS: u32> Drop for ChainLengthTracker<OPTIONS> {
    #[inline(always)]
    fn drop(&mut self) {
        if (OPTIONS & ChainLengthTrackerOpt::ENFORCE_LENGTH_GUARD) != ChainLengthTrackerOpt::NONE {
            // Note, the only real reason that this is an accurate max at all is
            // because the counter is effectively protected by the thread lock
            // (although there is no real good way to annotate that fact).  When we
            // finally remove the thread lock, we are going to need to do better than
            // this.
            MAX_PI_CHAIN_TRAVERSE.max(i64::from(self.nodes_visited));
        }
    }
}

/// A enum which determines the specific behavior of the propagate method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PropagateOp {
    /// Add a single edge from the upstream node to the downstream node, and
    /// propagate the effects. This happens either when a thread blocks in an
    /// OWQ, or when an owner is assigned to an OWQ.
    AddSingleEdge,

    /// Remove a single edge from the upstream node to the downstream node. This
    /// happens either when a thread unblocks from an OWQ, or when an OWQ becomes
    /// unowned.
    RemoveSingleEdge,

    /// The base profile of an upstream node has changed, causing a change to the
    /// profile pressure without an explicit join or split operation.
    BaseProfileChanged,
}

/// A compile-time tag selecting a [`PropagateOp`], and the matching `propagate` operation.
pub(crate) trait PropagateOpTag: Copy {
    /// The operation selected by this tag.
    const OP: PropagateOp;

    /// Informs the scheduler of the PI change between `upstream` and `downstream`, and updates
    /// the PI kcounters.
    ///
    /// # Panics
    ///
    /// Panics if `upstream` or `downstream` is an [`OwnedWaitQueue`] whose
    /// `inherited_scheduler_state_storage` is `None`.
    ///
    /// # Safety
    ///
    /// - `upstream` and `downstream` must be distinct nodes whose locks, along with every lock in
    ///   the PI chain downstream of `downstream` (including any wait queue `downstream` is blocked
    ///   in), are held by the active `ChainLockTransaction`.
    /// - Interrupts and preemption must be disabled, and no scheduler `queue_lock_` may be held on
    ///   the current CPU.
    /// - No conflicting `ChainLockProof` or live borrow of `upstream`'s or `downstream`'s
    ///   `SchedulerState`, `inherited_scheduler_state_storage` `KCell`, or pointed-to
    ///   `WaitQueueInheritedSchedulerState` may exist across the call.
    unsafe fn propagate<U: PiNode, D: PiNode>(
        upstream: &U,
        downstream: &D,
        old_target_ep: Option<&EffectiveProfile>,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    );
}

/// Tag for [`PropagateOp::AddSingleEdge`].
#[derive(Debug, Clone, Copy)]
pub(super) struct AddSingleEdgeTag;

/// Tag for [`PropagateOp::RemoveSingleEdge`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct RemoveSingleEdgeTag;

/// Tag for [`PropagateOp::BaseProfileChanged`].
#[derive(Debug, Clone, Copy)]
struct BaseProfileChangedTag;

pub(super) const ADD_SINGLE_EDGE_OP: AddSingleEdgeTag = AddSingleEdgeTag;
pub(crate) const REMOVE_SINGLE_EDGE_OP: RemoveSingleEdgeTag = RemoveSingleEdgeTag;
const BASE_PROFILE_CHANGED_OP: BaseProfileChangedTag = BaseProfileChangedTag;

impl PropagateOpTag for AddSingleEdgeTag {
    const OP: PropagateOp = PropagateOp::AddSingleEdge;

    /// # Safety
    ///
    /// See [`PropagateOpTag::propagate`].
    #[inline]
    unsafe fn propagate<U: PiNode, D: PiNode>(
        upstream: &U,
        downstream: &D,
        _old_target_ep: Option<&EffectiveProfile>,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        preempt_disabled_token.assert_held();
        // SAFETY: Forwarded from the caller.
        unsafe {
            scheduler::join_node_to_pi_graph(upstream, downstream, clt_token);
        }
        if D::IS_THREAD {
            PI_PROMOTIONS.add(1);
        }
    }
}

impl PropagateOpTag for RemoveSingleEdgeTag {
    const OP: PropagateOp = PropagateOp::RemoveSingleEdge;

    /// # Safety
    ///
    /// See [`PropagateOpTag::propagate`].
    #[inline]
    unsafe fn propagate<U: PiNode, D: PiNode>(
        upstream: &U,
        downstream: &D,
        old_target_ep: Option<&EffectiveProfile>,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        preempt_disabled_token.assert_held();
        // SAFETY: Forwarded from the caller.
        unsafe {
            scheduler::split_node_from_pi_graph(upstream, downstream, old_target_ep, clt_token);
        }
        if D::IS_THREAD {
            PI_DEMOTIONS.add(1);
        }
    }
}

impl PropagateOpTag for BaseProfileChangedTag {
    const OP: PropagateOp = PropagateOp::BaseProfileChanged;

    /// # Safety
    ///
    /// See [`PropagateOpTag::propagate`].
    #[inline]
    unsafe fn propagate<U: PiNode, D: PiNode>(
        upstream: &U,
        downstream: &D,
        _old_target_ep: Option<&EffectiveProfile>,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        const {
            assert!(
                U::IS_THREAD,
                "Base profile propagation changes may only start from Threads, not OwnedWaitQueues"
            )
        };
        preempt_disabled_token.assert_held();
        let PiNodeRef::Thread(upstream) = upstream.pi_node_ref() else {
            unreachable!();
        };
        // SAFETY: Forwarded from the caller.
        unsafe {
            scheduler::upstream_thread_base_profile_changed(upstream, downstream, clt_token);
        }
        if D::IS_THREAD {
            PI_BP_CHANGED.add(1);
        }
    }
}

#[inline]
fn ipvs_are_consequential(ipvs: Option<&InheritedProfileValues>) -> bool {
    ipvs.is_some_and(InheritedProfileValues::is_consequential)
}

/// Accessors and locked operations for an [`OwnedWaitQueue`] guarded by its lock.
impl ChainLockProof<'_, OwnedWaitQueue> {
    /// Returns `true` if this wait queue currently has inherited deadline utilization pressure.
    #[inline]
    pub(crate) fn has_deadline_pressure(&self) -> bool {
        self.inherited_scheduler_state_storage().is_some_and(|iss_ptr| {
            // SAFETY: By the `inherited_scheduler_state_storage` safety invariant, `iss_ptr`
            // points to the storage of a thread blocked in this queue, which is guarded by this
            // queue's lock (held per `self`) and is not mutated while `self` is borrowed.
            unsafe { (*iss_ptr.as_ptr()).ipvs.uncapped_utilization > SchedUtilization::from_raw(0) }
        })
    }

    /// Gets the effective profile of this `OwnedWaitQueue`.
    ///
    /// The effective profile of an `OwnedWaitQueue` is the composition of the effective profiles
    /// of all the threads currently waiting in that queue. As such, the effective profile may
    /// change as threads are added to or removed from the queue or when the effective profile of
    /// any thread in the queue changes, either due to base profile changes or transitive
    /// propagation of upstream profile changes from owned wait queues that they own.
    #[inline]
    pub fn get_effective_profile(&self) -> EffectiveProfile {
        match self.inherited_scheduler_state_storage() {
            Some(iss_ptr) => {
                // SAFETY: By the `inherited_scheduler_state_storage` safety invariant, `iss_ptr`
                // points to the storage of a thread blocked in this queue, which is guarded by
                // this queue's lock (held per `self`) and is not mutated while `self` is
                // borrowed.
                unsafe { iss_ptr.as_ref() }.get_effective_profile()
            }
            None => EffectiveProfile::default(),
        }
    }

    /// Validates (unconditionally) that the inherited scheduler state storage location refers to
    /// the storage of a thread which is currently blocked in this queue.
    fn validate_sched_state_storage_unconditional(&mut self) {
        if let Some(iss) = self.inherited_scheduler_state_storage() {
            let mut found = false;
            let base = self.as_base();
            for t in base.collection().threads() {
                // SAFETY: `t`'s lock is not held. `t` is blocked in this queue, and this queue's
                // lock (proven held by `self`) is held for the whole loop. The wait queue state
                // of a thread blocked in a queue (including its blocking queue and inherited
                // scheduler state storage) cannot change without also holding that queue's lock
                // (see `assert_in_wait_queue`). `t_proof` is only used for those reads.
                let t_proof = unsafe { assume_synchronized_read_only(t.as_ref()) };
                assert_in_wait_queue(&t_proof, &base);
                if t_proof.wait_queue_state().inherited_scheduler_state_storage() == iss {
                    found = true;
                    break;
                }
            }
            debug_assert!(found);
        } else {
            debug_assert!(self.is_empty());
        }
    }

    /// Validates the inherited scheduler state storage location when extra scheduler invariant
    /// validation is enabled.
    #[inline]
    pub(super) fn validate_sched_state_storage(&mut self) {
        if cfg!(scheduler_extra_invariant_validation) {
            self.validate_sched_state_storage_unconditional();
        }
    }

    /// Updates the inherited scheduler state storage after `t` has been removed from this queue.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `t.owner()` was just removed from `self.owner()`'s collection.
    #[inline]
    pub(crate) unsafe fn update_sched_state_storage_thread_removed(
        &mut self,
        t: &mut ChainLockProof<'_, Thread>,
    ) {
        debug_assert!(self.inherited_scheduler_state_storage().is_some());

        let old_iss = t.wait_queue_state().inherited_scheduler_state_storage();
        if Some(old_iss) == self.inherited_scheduler_state_storage() {
            // SAFETY: The new storage location is either `None` (the collection is empty) or the
            // storage of a thread currently blocked in the collection.
            let new_iss = unsafe {
                let new_iss = self.collection_mut().find_inherited_scheduler_state_storage();
                *self.inherited_scheduler_state_storage_mut() = new_iss;
                new_iss
            };
            if let Some(new_iss) = new_iss {
                debug_assert!(old_iss != new_iss);
                // SAFETY: `old_iss` and `new_iss` point to the distinct storages of `t` and of a
                // thread blocked in this queue, both guarded by this queue's lock (held per
                // `self`), with no other references live.
                unsafe {
                    *new_iss.as_ptr() = *old_iss.as_ptr();
                }
            }
            // SAFETY: `old_iss` points to `t`'s storage, which is no longer used by this queue,
            // and `t` proves `t.owner().lock()` is held.
            unsafe {
                (*old_iss.as_ptr()).reset();
            }
        }

        if let Some(iss) = self.inherited_scheduler_state_storage() {
            let min_deadline = self.collection().min_inheritable_relative_deadline();
            // SAFETY: `iss` points to the storage of a thread blocked in this queue, guarded by
            // this queue's lock (held per `self`), with no other references live.
            unsafe {
                (*iss.as_ptr()).ipvs.min_deadline = min_deadline;
            }
        }
    }

    /// Updates the inherited scheduler state storage after `t` has been added to this queue.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `t.owner()` was just added to `self.owner()`'s collection.
    #[inline]
    pub(super) unsafe fn update_sched_state_storage_thread_added(
        &mut self,
        t: &mut ChainLockProof<'_, Thread>,
    ) {
        if self.inherited_scheduler_state_storage().is_none() {
            debug_assert!(self.count() == 1, "Expected count == 1, instead of {}", self.count());
            let iss = t.wait_queue_state().inherited_scheduler_state_storage();
            // SAFETY: `t.owner()` is the only thread blocked in this queue, so its storage is a
            // valid storage location.
            unsafe {
                *self.inherited_scheduler_state_storage_mut() = Some(iss);
            }
            // SAFETY: `iss` points to `t`'s storage, now guarded by this queue's lock (held per
            // `self`), with no other references live.
            unsafe { iss.as_ref() }.assert_is_reset();
        } else {
            debug_assert!(self.count() > 1, "Expected count > 1, instead of {}", self.count());
        }
    }
}

impl OwnedWaitQueue {
    /// Assert that a thread (which we have locked exclusively) owns a specific
    /// wait queue, meaning that we should be able to examine parts of that queue's
    /// state (like, whether or not it has any blocked threads, and what the IPVs
    /// of the queue currently are).  See comments in `apply_ipv_delta_to_thread` for
    /// details.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `t`'s lock is held by the active transaction.
    #[inline]
    unsafe fn assert_owns_wait_queue(t: &Thread, owq: &OwnedWaitQueue) {
        // SAFETY: `owq`'s lock is not held. `owq.owner` cannot be changed from (or to) `t`
        // without also holding `t`'s lock, which the caller holds, so if `t` is the owner (the
        // asserted invariant) the value read through `owq_proof` is stable. `owq_proof` is only
        // used for this read.
        let owq_proof = unsafe { assume_synchronized_read_only(owq) };
        debug_assert!(same_thread(owq_proof.owner_thread(), Some(t)));
    }

    /// Helper function for propagating inherited profile value add and remove
    /// operations.  Snapshots and returns the combination of a thread's currently
    /// inherited profile values along with its base profile, which should be the
    /// profile pressure it is transmitting to the next node in the graph.
    #[inline(always)]
    fn snapshot_thread_ipv(
        thread_proof: &ChainLockProof<'_, Thread>,
        force_inheritance: ForceInheritance,
    ) -> InheritedProfileValues {
        let mut ret = *thread_proof.inherited_profile_values();
        let bp: &BaseProfile = thread_proof.base_profile();

        if bp.inheritable || force_inheritance == ForceInheritance::Yes {
            if bp.discipline() == SchedDiscipline::Fair {
                ret.total_weight += bp.fair_weight();
            } else {
                ret.assert_consistency();
                let deadline = bp.deadline();
                ret.uncapped_utilization += deadline.utilization;
                ret.min_deadline = core::cmp::min(ret.min_deadline, deadline.deadline_ns);
                if bp.critical {
                    ret.critical_count += 1;
                }
            }
        }

        ret
    }

    /// Apply a change in IPV to a thread.  When `Some`, `old_ipv` refers to the
    /// IPV values which need to be removed from the thread's IPVs, while `new_ipv`
    /// refers to the IPV vales which need to be added to the  thread's IPVs.
    ///
    /// 1) When a graph edge is added, `old_ipv` will be `None` as no IPV pressure
    ///    was removed.
    /// 2) When a graph edge is removed, `new_ipv` will be `None` as no IPV
    ///    pressure was added.
    /// 3) When a thread's base profile changes, neither `old_ipv` nor `new_ipv`
    ///    will be `None`, since the change of a thread's base profile is
    ///    equivalent to the removal of one set of IPV, and the addition of
    ///    another.
    /// 4) It is never correct for both `old_ipv` and `new_ipv` to be `None`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the locks of `thread` and of every node in the PI chain
    /// downstream of the propagation which reached `thread` (including any wait queue `thread` is
    /// blocked in, even if it is not an `OwnedWaitQueue`) are held by the active transaction, and
    /// that no other proof or guard for `thread` is used during the call.
    unsafe fn apply_ipv_delta_to_thread(
        old_ipv: Option<&InheritedProfileValues>,
        new_ipv: Option<&InheritedProfileValues>,
        thread: &Thread,
    ) {
        debug_assert!(old_ipv.is_some() || new_ipv.is_some());

        let mut weight_delta = new_ipv.map_or(SchedWeight::from_raw(0), |ipv| ipv.total_weight);
        let mut util_delta =
            new_ipv.map_or(SchedUtilization::from_raw(0), |ipv| ipv.uncapped_utilization);
        let mut critical_delta: i32 = new_ipv.map_or(0, |ipv| ipv.critical_count);
        if let Some(old_ipv) = old_ipv {
            weight_delta -= old_ipv.total_weight;
            util_delta -= old_ipv.uncapped_utilization;
            critical_delta -= old_ipv.critical_count;
        }

        // SAFETY: Forwarded from the caller.
        let mut thread_proof = unsafe { assume_locked(thread) };

        // Only the fields of the thread's `SchedulerState` which are guarded by its lock are
        // accessed (through field projections), since a thread at the end of a PI chain may be in
        // another CPU's run queue, whose `queue_lock_` guards its other fields.
        // SAFETY: The caller holds the locks of `thread` and of every downstream node in its PI
        // chain, which includes the lock of the wait queue `thread` is blocked in, if any.
        unsafe {
            thread_proof.mark_inherited_profile_changed();
        }
        let thread_min_deadline = {
            let thread_ipv = thread_proof.inherited_profile_values_mut();
            thread_ipv.total_weight += weight_delta;
            thread_ipv.uncapped_utilization += util_delta;
            thread_ipv.critical_count += critical_delta;

            debug_assert!(thread_ipv.total_weight >= SchedWeight::from_raw(0));
            debug_assert!(thread_ipv.uncapped_utilization >= SchedUtilization::from_raw(0));
            debug_assert!(thread_ipv.critical_count >= 0);
            thread_ipv.min_deadline
        };

        // If a set of IPVs is going away, and the value which is going away was the
        // minimum, then we need to recompute the new minimum by checking the
        // minimum across all of this thread's owned wait queues.
        //
        // TODO(johngro): Consider keeping the set of owned wait queues as a WAVL
        // tree, indexed by minimum relative deadline, so that this can be
        // maintained in O(1) time instead of O(N).
        //
        // Notes on locking:
        //
        // We need to iterate over our set of owned queues, and find the minimum
        // deadline across all of the queues.  It is not immediately obvious why it is
        // OK to do this.  We are holding our thread's lock, meaning that queues we
        // own cannot leave our collection (mutating the collection requires holding
        // both the thread's lock as well as the lock of the queue which is being
        // added or removed), but we are not explicitly holding the queue's lock.
        //
        // So, why is it OK for us to examine the queue's state?  Specifically, how
        // many threads are blocked in it, and what the minimum deadline across those
        // threads is currently?  It is because, any modification to the upstream
        // queue's state which would mutate the inherited minimum deadline would also
        // require the mutator to hold the entire PI locking chain from (at least) our
        // upstream queue to the eventual target, which (since we currently own this
        // queue) must pass through us as well.
        //
        // So, any previous change made to this value (while we were the queue's
        // owner) had to be done holding this thread's lock as well (since the entire
        // path is locked).  This include any change which adds or removes us as the
        // queue's owner.  Since we are now holding this thread's lock, any of those
        // previous mutations must have happened-before us, and no new mutations can
        // take place until we drop our lock.
        //
        let new_min_deadline = match new_ipv {
            Some(new_ipv) if new_ipv.min_deadline <= thread_min_deadline => {
                core::cmp::min(thread_min_deadline, new_ipv.min_deadline)
            }
            _ => {
                let mut min_deadline = thread_min_deadline;
                if old_ipv.is_some_and(|old_ipv| old_ipv.min_deadline <= thread_min_deadline) {
                    min_deadline = SchedDuration::from_raw(i64::MAX);

                    for other_queue in thread_proof.owned_wait_queues().iter() {
                        // SAFETY: `other_queue`'s lock is not held. `thread`'s lock is held (per
                        // the caller). Per the "Notes on locking" above, any mutation of
                        // `other_queue`'s inherited scheduler state storage (and of the IPVs it
                        // holds) requires holding the whole PI chain through `thread`, including
                        // `thread`'s lock, so those are stable while `thread`'s lock is held.
                        // (The waiters in `other_queue`'s collection are *not* stable: a requeue
                        // locking operation may temporarily remove them while holding only the
                        // queue locks, so the collection is not read here.) `other_queue_proof` is
                        // only used for the reads of `owner` and the storage location below.
                        let other_queue_proof =
                            unsafe { assume_synchronized_read_only(other_queue) };
                        // SAFETY: `thread`'s lock is held per the caller.
                        unsafe { Self::assert_owns_wait_queue(thread, other_queue) };
                        // A queue has storage if and only if it has (or, transiently during a
                        // thread-initiated removal of its last waiter, just had) waiters. In the
                        // transient case, its `ipvs.min_deadline` has already been reset to the
                        // maximum, so it does not contribute to the minimum.
                        if let Some(other_iss) =
                            other_queue_proof.inherited_scheduler_state_storage()
                        {
                            // SAFETY: The storage of a queue owned by `thread` is stable while
                            // `thread`'s lock is held (see the "Notes on locking" above), and is
                            // only read here.
                            let other_ipvs = unsafe { &other_iss.as_ref().ipvs };
                            min_deadline = core::cmp::min(min_deadline, other_ipvs.min_deadline);
                        }
                    }
                }

                match new_ipv {
                    Some(new_ipv) => core::cmp::min(min_deadline, new_ipv.min_deadline),
                    None => min_deadline,
                }
            }
        };

        let thread_ipv = thread_proof.inherited_profile_values_mut();
        thread_ipv.min_deadline = new_min_deadline;
        thread_ipv.assert_consistency();
    }

    /// Apply a change in IPV to an owned wait queue.  See `apply_ipv_delta_to_thread`
    /// for an explanation of the parameters.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `owq`'s lock is held by the active transaction, that no other
    /// proof or guard for `owq` is used during the call, and that neither `old_ipv` nor `new_ipv`
    /// refers to `owq`'s inherited scheduler state storage.
    #[inline]
    unsafe fn apply_ipv_delta_to_owq(
        old_ipv: Option<&InheritedProfileValues>,
        new_ipv: Option<&InheritedProfileValues>,
        owq: &OwnedWaitQueue,
    ) {
        let mut weight_delta = new_ipv.map_or(SchedWeight::from_raw(0), |ipv| ipv.total_weight);
        let mut util_delta =
            new_ipv.map_or(SchedUtilization::from_raw(0), |ipv| ipv.uncapped_utilization);
        let mut critical_delta: i32 = new_ipv.map_or(0, |ipv| ipv.critical_count);

        if let Some(old_ipv) = old_ipv {
            weight_delta -= old_ipv.total_weight;
            util_delta -= old_ipv.uncapped_utilization;
            critical_delta -= old_ipv.critical_count;
        }

        // SAFETY: Forwarded from the caller.
        let owq_proof = unsafe { assume_locked(owq) };
        debug_assert!(!owq_proof.is_empty() || new_ipv.is_none());
        let iss_ptr = owq_proof
            .inherited_scheduler_state_storage()
            .expect("OwnedWaitQueue has inherited scheduler state storage");
        let min_deadline = owq_proof.collection().min_inheritable_relative_deadline();
        // SAFETY: `iss_ptr` is `owq`'s storage, guarded by `owq`'s lock (held per the caller),
        // with no other references live.
        let iss: &mut WaitQueueInheritedSchedulerState = unsafe { &mut *iss_ptr.as_ptr() };

        iss.ipvs.total_weight += weight_delta;
        iss.ipvs.uncapped_utilization += util_delta;
        iss.ipvs.critical_count += critical_delta;
        iss.ipvs.min_deadline = min_deadline;

        iss.ipvs.assert_consistency();
    }

    /// Begin a propagation operation starting from an upstream thread, and going
    /// through a downstream owned wait queue.  Only for use during edge add/remove
    /// operations. Base profile changes call `finish_propagate` directly when
    /// required.  Note: Links between the upstream thread and downstream queue
    /// should have already been added/removed by the time that this method is
    /// called.
    ///
    /// The entire PI chain starting from the wait queue needs to be locked before
    /// calling this. No locks are released by this operation; the caller unlocks the chain
    /// afterwards.
    ///
    /// # Panics
    ///
    /// Panics if `downstream_node` (when pressure is non-zero) or any visited downstream
    /// [`OwnedWaitQueue`] has `None` `inherited_scheduler_state_storage`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The locks of every node in the PI chain downstream of `downstream_node` (including any
    ///   wait queue a downstream thread is blocked in) are held by the active
    ///   `ChainLockTransaction`, and that PI chain is acyclic and does not contain
    ///   `upstream_node.owner()`. (The locks of `upstream_node` and `downstream_node` themselves
    ///   are proven held by their `ChainLockProof`s.)
    /// - Interrupts and preemption are disabled, and no scheduler `queue_lock_` is held on the
    ///   current CPU.
    /// - Other than `upstream_node` and `downstream_node` (which are mutably borrowed for this
    ///   call), no conflicting `ChainLockProof`, `OwnerGuard`, or live borrow of `SchedulerState`,
    ///   `inherited_scheduler_state_storage` `KCell`, or pointed-to
    ///   `WaitQueueInheritedSchedulerState` exists across the call for `upstream_node.owner()`,
    ///   `downstream_node.owner()`, or any node in the PI chain downstream of `downstream_node`.
    #[inline(always)]
    pub(crate) unsafe fn begin_propagate_thread_owq<Op: PropagateOpTag>(
        upstream_node: &mut ChainLockProof<'_, Thread>,
        downstream_node: &mut ChainLockProof<'_, OwnedWaitQueue>,
        op: Op,
        force_inheritance: ForceInheritance,
        old_target_ep: Option<&EffectiveProfile>,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        // When needed, base profile changes will directly call `finish_propagate`.
        const { assert!(!matches!(Op::OP, PropagateOp::BaseProfileChanged)) };

        let ipv_snapshot = Self::snapshot_thread_ipv(upstream_node, force_inheritance);

        // Fast path for the common case of a fair thread blocking in or unblocking from an
        // unowned wait queue (such as a standard non-PI futex): update the queue's inherited
        // profile values in place without entering the multi-hop `finish_propagate` loop.
        if ipv_snapshot.uncapped_utilization == SchedUtilization::from_raw(0)
            && downstream_node.owner_thread().is_none()
        {
            if ipv_snapshot.total_weight == SchedWeight::from_raw(0) {
                return;
            }
            // Callers insert the thread into `downstream_node` before `AddSingleEdge`,
            // so `count()` must be non-zero. Conversely, callers dequeue the thread
            // before `RemoveSingleEdge`, so `count()` is legitimately 0 when the last
            // waiter leaves (while `inherited_scheduler_state_storage` stays valid
            // until propagation finishes).
            if Op::OP == PropagateOp::AddSingleEdge {
                debug_assert!(downstream_node.count() > 0);
            }
            let owq_iss_nn = downstream_node
                .inherited_scheduler_state_storage()
                .expect("OwnedWaitQueue has inherited scheduler state storage");
            let owq_iss = owq_iss_nn.as_ptr();
            let min_deadline = downstream_node.collection().min_inheritable_relative_deadline();
            // SAFETY: `owq_iss` is `downstream_node`'s storage, guarded by `downstream_node`'s
            // lock (proven held by `downstream_node`), with no other references live.
            unsafe {
                (*owq_iss).ipvs.assert_consistency();
                if Op::OP == PropagateOp::RemoveSingleEdge {
                    (*owq_iss).ipvs.total_weight -= ipv_snapshot.total_weight;
                    (*owq_iss).ipvs.critical_count -= ipv_snapshot.critical_count;
                } else {
                    (*owq_iss).ipvs.total_weight += ipv_snapshot.total_weight;
                    (*owq_iss).ipvs.critical_count += ipv_snapshot.critical_count;
                }
                (*owq_iss).ipvs.min_deadline = min_deadline;
                (*owq_iss).ipvs.assert_consistency();
                if (*owq_iss).ipvs.uncapped_utilization == SchedUtilization::from_raw(0) {
                    (*owq_iss).assert_dynamic_parameters_are_reset();
                }
            }
            let mut len_tracker = ChainLengthTracker::<DEFAULT_CHAIN_LENGTH_TRACKER_OPT>::new();
            len_tracker.node_visited();
            return;
        }

        // `finish_propagate` walks the chain using the nodes' locks directly. The unique borrows
        // of `upstream_node` and `downstream_node` keep those proofs unused during the call.
        let upstream_node: &Thread = upstream_node.owner();
        let downstream_node: &OwnedWaitQueue = downstream_node.owner();
        // SAFETY: The locks of `upstream_node` and `downstream_node` are held (proven by the
        // proofs mutably borrowed above and unused across this call), `ipv_snapshot` is a stack
        // copy, and the caller guarantees that the downstream PI chain is locked and acyclic
        // (without `upstream_node`), that interrupts and preemption are disabled with no scheduler
        // `queue_lock_` held on the current CPU, and that no conflicting proofs, guards, or
        // scheduler/storage borrows exist across the call.
        unsafe {
            Self::begin_propagate_thread_owq_slow(
                upstream_node,
                downstream_node,
                &ipv_snapshot,
                op,
                old_target_ep,
                clt_token,
                preempt_disabled_token,
            );
        }
    }

    /// Out-of-line slow path for [`Self::begin_propagate_thread_owq`] when deadline pressure is
    /// present or `downstream_node` has an owner thread.
    ///
    /// # Safety
    ///
    /// Same as [`Self::finish_propagate`] for `upstream_node` and `downstream_node`.
    #[inline(never)]
    unsafe fn begin_propagate_thread_owq_slow<Op: PropagateOpTag>(
        upstream_node: &Thread,
        downstream_node: &OwnedWaitQueue,
        ipv_snapshot: &InheritedProfileValues,
        op: Op,
        old_target_ep: Option<&EffectiveProfile>,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        // SAFETY: Forwarded from the caller.
        unsafe {
            if Op::OP == PropagateOp::RemoveSingleEdge {
                Self::finish_propagate(
                    upstream_node,
                    downstream_node,
                    None,
                    Some(ipv_snapshot),
                    op,
                    old_target_ep,
                    clt_token,
                    preempt_disabled_token,
                );
            } else if Op::OP == PropagateOp::AddSingleEdge {
                Self::finish_propagate(
                    upstream_node,
                    downstream_node,
                    Some(ipv_snapshot),
                    None,
                    op,
                    old_target_ep,
                    clt_token,
                    preempt_disabled_token,
                );
            }
        }
    }

    /// Begin a propagation operation starting from an upstream owned wait queue,
    /// and going through a downstream thread.  Only for use during edge add/remove
    /// operations. Base profile changes call `finish_propagate` directly when
    /// required.  Note: Links between the upstream queue and downstream thread
    /// should *not* have already been added/removed by the time that this method
    /// is called.  The method will handle updating the links.
    ///
    /// The entire PI chain starting from the wait queue needs to be locked before
    /// calling this. No locks are released by this operation; the caller unlocks the chain
    /// afterwards.
    ///
    /// # Panics
    ///
    /// Panics if `upstream_proof` is non-empty and its `inherited_scheduler_state_storage` (or
    /// that of any visited downstream [`OwnedWaitQueue`]) is `None`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The locks of `downstream_node` and every node in the PI chain downstream of it (including
    ///   any wait queue a downstream thread is blocked in) are held by the active
    ///   `ChainLockTransaction`, and that PI chain is acyclic and does not contain
    ///   `upstream_proof.owner()`. (The lock of the upstream queue is proven held by
    ///   `upstream_proof`.) The transaction need not be finalized: the `assign_owner` paths
    ///   propagate before finalizing, as in C++.
    /// - Interrupts and preemption are disabled, and no scheduler `queue_lock_` is held on the
    ///   current CPU.
    /// - Other than `upstream_proof` (which is mutably borrowed for this call), no conflicting
    ///   `ChainLockProof`, `OwnerGuard`, or live borrow of `SchedulerState`,
    ///   `inherited_scheduler_state_storage` `KCell`, or pointed-to
    ///   `WaitQueueInheritedSchedulerState` exists across the call for `upstream_proof.owner()`,
    ///   `downstream_node`, or any node in the PI chain downstream of `downstream_node`.
    /// - For `RemoveSingleEdge`, `downstream_node` is the queue's current owner, and for
    ///   `AddSingleEdge`, the queue currently has no owner.
    pub(super) unsafe fn begin_propagate_owq_thread<Op: PropagateOpTag>(
        upstream_proof: &mut ChainLockProof<'_, OwnedWaitQueue>,
        downstream_node: &Thread,
        op: Op,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        // When needed, base profile changes will directly call `finish_propagate`.
        const { assert!(!matches!(Op::OP, PropagateOp::BaseProfileChanged)) };

        {
            // SAFETY: `downstream_node` is the (new or current) owner of `upstream_proof.owner()`,
            // the first node of the PI chain downstream of it, whose lock the caller guarantees is
            // held by the active transaction with no other proof or guard in use.
            let mut downstream_proof = unsafe { assume_locked(downstream_node) };
            if Op::OP == PropagateOp::AddSingleEdge {
                // SAFETY: Queues are not destroyed while owned (checked by `teardown`).
                unsafe { upstream_proof.set_owner(&mut downstream_proof) };
            } else if Op::OP == PropagateOp::RemoveSingleEdge {
                // SAFETY: For edge removal, the caller passes the queue's current owner.
                unsafe { upstream_proof.reset_owner(&mut downstream_proof) };
            }
        }

        // If the OWQ we are starting from has no active waiters, then there are no
        // IPV deltas to propagate.  After updating the links, we are finished.
        if upstream_proof.is_empty() {
            return;
        }

        let iss_ptr = upstream_proof
            .inherited_scheduler_state_storage()
            .expect("non-empty OwnedWaitQueue has inherited scheduler state storage");
        // SAFETY: `iss_ptr` is `upstream_node`'s storage, guarded by its lock (proven held by
        // `upstream_proof`). Copy `ipvs` by value so no borrow of the storage remains live while
        // the scheduler (`split_node_from_pi_graph`) updates its dynamic scheduling parameters.
        let ipvs: InheritedProfileValues = unsafe { (*iss_ptr.as_ptr()).ipvs };
        ipvs.assert_consistency();

        let upstream_node: &OwnedWaitQueue = upstream_proof.owner();
        // SAFETY: `upstream_node`'s lock is held (proven by `upstream_proof`, which is mutably
        // borrowed and unused during the call), `ipvs` was copied by value onto the stack so no
        // borrow of `*iss_ptr` remains live, and the caller guarantees that `downstream_node` and
        // the acyclic PI chain downstream of it (not containing `upstream_node`) are locked by the
        // active transaction, that interrupts and preemption are disabled with no scheduler
        // `queue_lock_` held on the current CPU, and that no conflicting proofs, guards, or
        // scheduler/storage borrows exist across the call.
        unsafe {
            if Op::OP == PropagateOp::RemoveSingleEdge {
                Self::finish_propagate(
                    upstream_node,
                    downstream_node,
                    None,
                    Some(&ipvs),
                    op,
                    None,
                    clt_token,
                    preempt_disabled_token,
                );
            } else if Op::OP == PropagateOp::AddSingleEdge {
                Self::finish_propagate(
                    upstream_node,
                    downstream_node,
                    Some(&ipvs),
                    None,
                    op,
                    None,
                    clt_token,
                    preempt_disabled_token,
                );
            }
        }
    }

    /// Finishing handling a propagation operations started from either version of
    /// `begin_propagate`, or from `set_thread_base_profile_and_propagate`.  Traverses the PI chain
    /// propagating IPV deltas, and calls into the scheduler to finish the
    /// operation once the end of the chain is reached.
    ///
    /// # Panics
    ///
    /// Panics if a consequence-bearing propagation visits an [`OwnedWaitQueue`] (including
    /// `upstream_node`) whose `inherited_scheduler_state_storage` is `None`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The locks of `upstream_node`, `downstream_node`, and every node in the PI chain
    ///   downstream of `downstream_node` (including any wait queue a downstream thread is blocked
    ///   in) are held by the active `ChainLockTransaction`, and the chain starting at
    ///   `upstream_node` through `downstream_node` is acyclic (so `upstream_node` is distinct from
    ///   `downstream_node` and from every node downstream of `downstream_node`).
    /// - Interrupts and preemption are disabled, and no scheduler `queue_lock_` is held on the
    ///   current CPU.
    /// - No conflicting `ChainLockProof`, `OwnerGuard`, or live borrow of `SchedulerState`,
    ///   `inherited_scheduler_state_storage` `KCell`, or pointed-to
    ///   `WaitQueueInheritedSchedulerState` (including via `added_ipv` or `lost_ipv`) exists
    ///   across the call for `upstream_node`, `downstream_node`, or any node in the PI chain
    ///   downstream of `downstream_node`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn finish_propagate<Op: PropagateOpTag, U: PiNode, D: PiNode>(
        upstream_node: &U,
        downstream_node: &D,
        added_ipv: Option<&InheritedProfileValues>,
        lost_ipv: Option<&InheritedProfileValues>,
        _op: Op,
        old_target_ep: Option<&EffectiveProfile>,
        clt_token: &ChainLockTransactionToken,
        preempt_disabled_token: &PreemptDisabledToken,
    ) {
        // Propagation must start from a(n) (OWQ|Thread) and proceed to a(n) (Thread|OWQ).
        const {
            assert!(
                U::IS_THREAD != D::IS_THREAD,
                "Bad types for finish_propagate.  Must be either OWQ -> Thread, or Thread -> OWQ"
            )
        };
        const {
            assert!(
                !matches!(Op::OP, PropagateOp::BaseProfileChanged) || U::IS_THREAD,
                "Base profile propagation changes may only start from Threads, not \
                 OwnedWaitQueues"
            )
        };

        let starting_from_thread = U::IS_THREAD;

        if Op::OP == PropagateOp::AddSingleEdge {
            debug_assert!(added_ipv.is_some());
            debug_assert!(lost_ipv.is_none());
        } else if Op::OP == PropagateOp::RemoveSingleEdge {
            debug_assert!(added_ipv.is_none());
            debug_assert!(lost_ipv.is_some());
        } else if Op::OP == PropagateOp::BaseProfileChanged {
            debug_assert!(added_ipv.is_some());
            debug_assert!(lost_ipv.is_some());
        }

        // If neither the IPVs we are adding, nor the IPVs we are removing, are
        // "consequential" (meaning, the have either some fair weight, or some
        // deadline capacity, or both), then we can just get out now.  There are no
        // effective changes to propagate.
        if !ipvs_are_consequential(added_ipv) && !ipvs_are_consequential(lost_ipv) {
            return;
        }

        // When we have finally finished updating everything, make sure to update
        // our max traversal statistic.
        let mut len_tracker = ChainLengthTracker::<DEFAULT_CHAIN_LENGTH_TRACKER_OPT>::new();

        // Set up the references we will use as iterators for traversing the inheritance
        // graph.  Snapshot the starting node's current inherited profile values which
        // we need to propagate.
        let mut owq_iter: &OwnedWaitQueue;
        let mut thread_iter: &Thread;
        let mut skip_phase1 = false;

        match (upstream_node.pi_node_ref(), downstream_node.pi_node_ref()) {
            (PiNodeRef::Thread(upstream), PiNodeRef::OwnedWaitQueue(downstream)) => {
                thread_iter = upstream;
                owq_iter = downstream;

                // Is this a base profile changed operation?  If so, we should already have
                // a link between our thread and the downstream owned wait queue.  Go ahead
                // and assert this.  We don't need to bother to check the other
                // combinations; those have already been asserted during
                // `begin_propagate`.
                if Op::OP == PropagateOp::BaseProfileChanged {
                    thread_iter.lock().assert_held(clt_token);
                    // SAFETY: `thread_iter` is `upstream_node`, whose lock the caller guarantees
                    // is held by the transaction (asserted above), and no other proof or guard
                    // for it is used during the call.
                    let thread_proof = unsafe { assume_locked(thread_iter) };
                    let blocking_wait_queue =
                        thread_proof.wait_queue_state().blocking_wait_queue(thread_proof.token());
                    debug_assert!(
                        blocking_wait_queue == Some(NonNull::from(owq_iter).cast()),
                        "blocking wait queue {:?} owq_iter {:p}",
                        blocking_wait_queue,
                        owq_iter
                    );
                }
            }
            (PiNodeRef::OwnedWaitQueue(upstream), PiNodeRef::Thread(downstream)) => {
                // Base profile changes should never start from OWQs (statically asserted at the
                // top of this function).
                owq_iter = upstream;
                thread_iter = downstream;
                owq_iter.lock().assert_held(clt_token);
                // SAFETY: `owq_iter` is `upstream_node`, whose lock the caller guarantees is held
                // by the transaction (asserted above); the proof is only used for this read.
                debug_assert!(!unsafe { assume_locked(owq_iter) }.is_empty());
                skip_phase1 = true;
            }
            // Statically excluded by the assertion at the top of this function.
            _ => unreachable!(),
        }

        loop {
            if !skip_phase1 {
                // During a thread-initiated RemoveSingleEdge, the final departing thread
                // has already been removed from the initial wait queue collection, so its
                // `count()` may be 0, while its `inherited_scheduler_state_storage` is
                // retained until after `begin_propagate` completes.
                owq_iter.lock().assert_held(clt_token);
                let owq_iss = {
                    // SAFETY: `owq_iter`'s lock is held as part of the locked PI chain.
                    let owq_proof = unsafe { assume_locked(owq_iter) };
                    if starting_from_thread && Op::OP == PropagateOp::RemoveSingleEdge {
                        debug_assert!(
                            owq_proof.count() > 0 || core::ptr::addr_eq(owq_iter, downstream_node)
                        );
                    } else {
                        debug_assert!(owq_proof.count() > 0);
                    }
                    owq_proof
                        .inherited_scheduler_state_storage()
                        .expect("OwnedWaitQueue has inherited scheduler state storage")
                        .as_ptr()
                };

                // Record what our deadline pressure was before we accumulate the upstream
                // pressure into this node.  We will need it to reason about what to do
                // with our dynamic scheduling parameters after IPV accumulation.
                //
                // OWQs which are receiving deadline pressure have defined dynamic
                // scheduler parameters (start_time, finish_time, time_slice_ns) finish
                // times, which they inherited from their upstream deadline threads.  Fair
                // threads do not have things like a defined start time while they are
                // blocked, they will get a new set of dynamic parameters the next time
                // they unblock and are scheduled to run.
                //
                // After we have finished accumulating the IPV deltas, we a few different
                // potential situations:
                //
                // 1) The utilization (deadline pressure) has not changed.  Therefore,
                //    nothing about the dynamic parameters needs to change either.
                // 2) The utilization has changed, and it was 0 before.  This is the first
                //    deadline thread to join the queue, so we can just copy its dynamic
                //    parameters.
                // 3) The utilization has changed, and it is now 0.  The final deadline
                //    thread has left this queue, and our dynamic params are now
                //    undefined.  Strictly speaking, we don't have to do anything, but in
                //    builds with extra checks enabled, we reset the dynamic parameters
                //    so that they have a deterministic value.
                // 4) The utilization has changed, but it was not zero before, and isn't
                //    zero now either.  We call into the scheduler code to compute what
                //    the new dynamic parameters should be.
                //
                // SAFETY: `owq_iss` is `owq_iter`'s storage, guarded by `owq_iter`'s lock (held
                // per the caller). No other reference to it is live during each access below.
                unsafe { (*owq_iss).ipvs.assert_consistency() };
                // SAFETY: As above.
                let utilization_before = unsafe { (*owq_iss).ipvs.uncapped_utilization };
                let old_owq_ep = (utilization_before != SchedUtilization::from_raw(0)).then(|| {
                    match old_target_ep {
                        Some(old_target_ep) => *old_target_ep,
                        // SAFETY: `owq_iter`'s lock is held as part of the locked PI chain.
                        None => unsafe { assume_locked(owq_iter) }.get_effective_profile(),
                    }
                });
                // SAFETY: `owq_iter`'s lock is held, and neither `lost_ipv` nor `added_ipv`
                // refers to `owq_iter`'s storage (they refer to snapshots or to the storage of
                // the upstream queue, which is never `owq_iter`).
                unsafe { Self::apply_ipv_delta_to_owq(lost_ipv, added_ipv, owq_iter) };
                // SAFETY: As above.
                let utilization_after = unsafe { (*owq_iss).ipvs.uncapped_utilization };

                if utilization_before != utilization_after {
                    if utilization_before == SchedUtilization::from_raw(0) {
                        // First deadline thread just arrived, copy its parameters.
                        thread_iter.lock().assert_held(clt_token);
                        // SAFETY: `thread_iter`'s lock is held as part of the locked PI chain.
                        let thread_proof = unsafe { assume_locked(thread_iter) };
                        let (start_time, finish_time, time_slice_ns, time_slice_used_ns) =
                            thread_proof.dynamic_parameters();
                        // SAFETY: As above for `owq_iss`.
                        unsafe {
                            (*owq_iss).start_time = start_time;
                            (*owq_iss).finish_time = finish_time;
                            (*owq_iss).time_slice_ns = time_slice_ns;
                            (*owq_iss).time_slice_used_ns = time_slice_used_ns;
                        }
                    } else if utilization_after == SchedUtilization::from_raw(0) {
                        // Last deadline thread just left, propagate before resetting.
                        // SAFETY:
                        // - `upstream_node` and `owq_iter` are distinct nodes in the acyclic
                        //   locked PI chain (disjoint types when `U = Thread`; strictly downstream
                        //   of `downstream_node` after `skip_phase1` when `U = OwnedWaitQueue`),
                        //   and their locks plus every lock downstream of `owq_iter` are held by
                        //   the active transaction.
                        // - Interrupts and preemption are disabled and no scheduler `queue_lock_`
                        //   is held on the current CPU (per caller).
                        // - No external conflicting proof or scheduler/storage borrow exists (per
                        //   caller), and all local `owq_proof` and `*owq_iss` borrows above have
                        //   ended (`old_owq_ep` is a local value copy).
                        unsafe {
                            Op::propagate(
                                upstream_node,
                                owq_iter,
                                old_owq_ep.as_ref(),
                                clt_token,
                                preempt_disabled_token,
                            );
                        }
                        // SAFETY: As above for `owq_iss`.
                        unsafe { (*owq_iss).reset_dynamic_parameters() };
                    } else {
                        // The overall utilization has changed, but there was deadline
                        // pressure both before and after.  We need to recompute the dynamic
                        // scheduler parameters.
                        // SAFETY:
                        // - `upstream_node` and `owq_iter` are distinct nodes in the acyclic
                        //   locked PI chain (disjoint types when `U = Thread`; strictly downstream
                        //   of `downstream_node` after `skip_phase1` when `U = OwnedWaitQueue`),
                        //   and their locks plus every lock downstream of `owq_iter` are held by
                        //   the active transaction.
                        // - Interrupts and preemption are disabled and no scheduler `queue_lock_`
                        //   is held on the current CPU (per caller).
                        // - No external conflicting proof or scheduler/storage borrow exists (per
                        //   caller), and all local `owq_proof` and `*owq_iss` borrows above have
                        //   ended (`old_owq_ep` is a local value copy).
                        unsafe {
                            Op::propagate(
                                upstream_node,
                                owq_iter,
                                old_owq_ep.as_ref(),
                                clt_token,
                                preempt_disabled_token,
                            );
                        }
                    }
                }

                // If we no longer have any deadline pressure, our parameters should now
                // be reset to initialization defaults.
                if utilization_after == SchedUtilization::from_raw(0) {
                    // SAFETY: As above for `owq_iss`.
                    unsafe { (*owq_iss).assert_dynamic_parameters_are_reset() };
                }

                // Advance to the next thread, if any.  If there isn't another thread,
                // then we are finished, simply break out of the propagation loop.
                len_tracker.node_visited();
                // SAFETY: `owq_iter`'s lock is held as part of the locked PI chain.
                let next_thread = unsafe { assume_locked(owq_iter) }.owner_thread();
                match next_thread {
                    // SAFETY: The owner of a queue is a live thread whose lock is held as part
                    // of the locked PI chain.
                    Some(next_thread) => thread_iter = unsafe { next_thread.as_ref() },
                    None => break,
                }
            }
            skip_phase1 = false;

            {
                // Propagate from the current `owq_iter` to the current `thread_iter`.
                // Apply the change in pressure to the next thread in the chain.
                thread_iter.lock().assert_held(clt_token);
                // SAFETY: `thread_iter`'s lock and every lock downstream in the PI chain
                // (including any wait queue it is blocked in) are held.
                unsafe { Self::apply_ipv_delta_to_thread(lost_ipv, added_ipv, thread_iter) };
                // SAFETY:
                // - `upstream_node` and `thread_iter` are distinct nodes in the acyclic locked PI
                //   chain (disjoint types when `U = OwnedWaitQueue`; strictly downstream via
                //   `owq_iter.owner_thread()` when `U = Thread`), and their locks plus every lock
                //   downstream of `thread_iter` (including any wait queue it is blocked in) are
                //   held by the active transaction.
                // - Interrupts and preemption are disabled and no scheduler `queue_lock_` is held
                //   on the current CPU (per caller).
                // - No external conflicting proof or scheduler/storage borrow exists (per caller),
                //   and all local `owq_proof`, `*owq_iss`, and `apply_ipv_delta_to_thread` borrows
                //   above have ended.
                unsafe {
                    Op::propagate(
                        upstream_node,
                        thread_iter,
                        None,
                        clt_token,
                        preempt_disabled_token,
                    );
                }
                len_tracker.node_visited();

                // SAFETY: `thread_iter`'s lock is held as part of the locked PI chain.
                let thread_proof = unsafe { assume_locked(thread_iter) };
                let blocking_wait_queue =
                    thread_proof.wait_queue_state().blocking_wait_queue(thread_proof.token());
                // SAFETY: A thread's blocking wait queue is live while the thread is blocked in
                // it and the thread's lock is held, and it carries provenance over the enclosing
                // `OwnedWaitQueue` if its magic is `OWNED_MAGIC` (`blocking_wait_queue` safety
                // invariant).
                let next = blocking_wait_queue.and_then(|wq| unsafe { Self::downcast_ptr(wq) });
                match next {
                    // SAFETY: As above; the queue's lock is held as part of the locked PI chain.
                    Some(next_owq) => owq_iter = unsafe { next_owq.as_ref() },
                    None => break,
                }
            }
        }
    }

    /// Changes a thread's base profile and deals with profile propagation side effects.
    pub fn set_thread_base_profile_and_propagate(thread: &Thread, profile: &BaseProfile) {
        assert_no_transaction_active();
        // To change this thread's base profile, we need to start by locking the
        // entire PI chain starting from this thread.
        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            // SAFETY: `EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION` disables preemption for the
            // duration of this transaction.
            let preempt_disabled = unsafe { PreemptDisabledToken::new() };
            let mut thread_guard = OwnerGuard::new(thread, token);
            let wq = {
                let thread_proof = thread_guard.proof();
                thread_proof.wait_queue_state().blocking_wait_queue(thread_proof.token())
            };
            // SAFETY: A thread's blocking wait queue is live while the thread is blocked in it
            // and the thread's lock is held, and it carries provenance over the enclosing
            // `OwnedWaitQueue` if its magic is `OWNED_MAGIC` (`blocking_wait_queue` safety
            // invariant).
            let owq = wq.and_then(|wq| unsafe { Self::downcast_ptr(wq) });
            // SAFETY: As above, the queue is live while `thread` is blocked in it, and `thread`'s
            // lock is held until the end of this transaction.
            let owq: Option<&OwnedWaitQueue> = owq.map(|owq| unsafe { owq.as_ref() });

            // Lock the rest of the PI chain, restarting if we need to.
            // SAFETY: The transaction is not finalized and no downstream locks are held. On
            // success, the chain is unlocked below.
            if unsafe { Self::lock_pi_chain_from_thread(&mut thread_guard.proof(), token) }
                == ChainLockResult::Backoff
            {
                thread_guard.release();
                return Action::Backoff.into();
            }

            // Finished obtaining locks.  We can now propagate.
            ChainLockTransaction::finalize(token);

            // If our thread is blocked in an owned wait queue, we need observe the
            // thread's transmitted IPVs before and after the base profile change in order
            // to properly handle propagation.
            let mut old_ipvs = InheritedProfileValues::default();
            if owq.is_some() {
                old_ipvs = Self::snapshot_thread_ipv(&thread_guard.proof(), ForceInheritance::No);
            }

            // Regardless of the state of the thread whose base profile has changed, we
            // need to update the base profile and let the scheduler know.  The scheduler
            // code will handle:
            // 1) Updating our effective profile
            // 2) Repositioning us in our wait queue (if we are blocked)
            // 3) Updating our dynamic scheduling parameters (if we are either runnable or
            //    a blocked deadline thread)
            // 4) Updating the scheduler's state (if we happen to be a runnable thread).
            {
                let mut thread_proof = thread_guard.proof();
                *thread_proof.base_profile_mut() = *profile;
                // SAFETY: `thread_guard` holds `thread`'s lock, and `lock_pi_chain_from_thread`
                // locked the rest of its PI chain, including the wait queue it is blocked in, if
                // any.
                unsafe {
                    thread_proof.mark_base_profile_changed();
                }
            }
            // SAFETY: The entire PI chain starting from `thread` is locked, the transaction is
            // finalized, and `thread`'s base profile was just changed.
            unsafe {
                scheduler::thread_base_profile_changed(thread, token);
            }

            // Now, if we are blocked in an owned wait queue, propagate the consequences
            // of the base profile change downstream.
            if let Some(owq) = owq {
                owq.lock().assert_held(token);
                let new_ipvs =
                    Self::snapshot_thread_ipv(&thread_guard.proof(), ForceInheritance::No);
                // SAFETY: The entire acyclic PI chain starting from `thread` was locked by
                // `lock_pi_chain_from_thread`, interrupts and preemption are disabled by
                // `EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION` with no scheduler `queue_lock_` held
                // (`assert_no_transaction_active` at entry), `new_ipvs` and `old_ipvs` are stack
                // copies, and no conflicting proofs, guards, or scheduler/storage borrows exist
                // across the call.
                unsafe {
                    Self::finish_propagate(
                        thread,
                        owq,
                        Some(&new_ipvs),
                        Some(&old_ipvs),
                        BASE_PROFILE_CHANGED_OP,
                        None,
                        token,
                        &preempt_disabled,
                    );
                }
            }

            // Finished, drop the locks we are holding and make sure we break out of the
            // retry loop.
            let thread = thread_guard.into_unguarded();
            // SAFETY: The entire PI chain starting from `thread` is held, and `thread_guard` has
            // been disarmed.
            unsafe {
                Self::unlock_pi_chain_common(thread, core::ptr::null(), token);
            }
            DONE.into()
        };
        ChainLockTransaction::until_done(
            EAGER_RESCHED_DISABLE_AND_IRQ_SAVE_OPTION,
            clt_tag!("OwnedWaitQueue::SetThreadBaseProfileAndPropagate"),
            do_transaction,
        );
    }
}
