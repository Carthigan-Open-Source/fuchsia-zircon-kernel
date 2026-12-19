// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Several threads using one driver instance at once.
//!
//! A test gives a *round*: a short list of requests for each of a few threads, and some faults
//! for a device to cause. [`run_round`] has them made concurrently, on threads of their own
//! which take turns in an order chosen by a seed (`host_env`, "Threads"), beside a thread which
//! is the hardware's side of things (the device's accesses, and the driver's interrupt handlers)
//! and one which is the driver's worker. When all are done nothing is running, and the checks
//! the tests make between operations can be made as they are in a test with one thread.
//!
//! # What is checked
//!
//! - **The hardware models watch throughout.** They see one order of register accesses, stores
//!   and cleans, whichever threads made them, and report what they report in any test.
//! - **The results must be those of the requests made in some order.** The reference
//!   specification says what each request does given what came before. With requests
//!   overlapping there is no one "before", so a round is accepted if there is an order of its
//!   requests in which every result seen and the state the driver is left in are what the
//!   specification gives ([`explain`]). The order must keep each thread's own, and must put a
//!   request which had returned before one which had not yet been made. Only the fault state and
//!   the quarantine of each BTI depend on the order; everything else a request does is the same
//!   whenever it is done.
//! - **Then the usual comparison** of what the hardware lets each device reach with what the
//!   specification says, by the caller, with nothing running.
//!
//! # What is not
//!
//! - Nothing is compared *during* a round but what the models check at each event.
//! - One thread takes every interrupt, so two handlers never run at once, as they could on two
//!   CPUs.
//! - The SMMUv3 model's check that a leaked pin's memory outlives its BTI's bypass needs to be
//!   told which BTI a close belongs to, which it cannot be with several closes at once.
//! - A round with a power transition in it does not hold the driver to acting on a fault the
//!   hardware recorded: the record may be lost with the power.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::boxed::Box;
use std::collections::HashSet;
use std::sync::Mutex;
use std::vec::Vec;

use debug::dprintf;
use zx_status::Status;

use super::{
    AbstractIommuSpec, BtiHandle, DmaFaultType, MAX_DISCONTIG_PAGES, MAX_MODEL_BTIS, PmtHandle,
};
use crate::arm_smmu::common::constants::PAGE_SIZE;
use crate::arm_smmu::common::env::SmmuEnv;
use crate::arm_smmu::common::{ArmSmmuMode, RequireContiguousMapping, SmmuPinnedVmo, host_env};

/// One request made by one thread of a round.
#[derive(Clone, Copy, Debug)]
pub enum MtOp {
    /// `zx_bti_create`. The ID is in the shared sequences' `(mask << 16) | id` form.
    CreateBti { bti_id: u64 },
    /// The BTI's last handle is closed. Nothing else in the round uses the BTI, and it has no
    /// pin which is not unpinned earlier in the same thread's list.
    CloseBti(BtiHandle),
    /// `zx_bti_pin` of `pages` pages: a run starting at `base_pa` if `contiguous`, and every
    /// other page from there if not. With `then_unpin`, followed at once by `zx_pmt_unpin` and
    /// the close of the new handle.
    Pin {
        bti: BtiHandle,
        base_pa: u64,
        pages: usize,
        perms: u32,
        contiguous: bool,
        then_unpin: bool,
    },
    /// `zx_pmt_unpin`, and the close of the handle.
    Unpin(PmtHandle),
    /// The handle of a pin is closed while its memory is still pinned.
    Leak(PmtHandle),
    /// `zx_bti_release_quarantine`.
    ReleaseQuarantine(BtiHandle),
}

/// What became of an [`MtOp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MtOutcome {
    /// Of `CreateBti`.
    Bti(Result<BtiHandle, Status>),
    /// Of `Pin`: the new pin and its device address, or nothing if it was to be unpinned at
    /// once.
    Pin(Result<Option<(PmtHandle, u64)>, Status>),
    /// Of the others.
    Done,
}

/// What whoever sequences the SMMU's power does during a round.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MtPower {
    /// Nothing.
    #[default]
    Stays,
    /// Has the driver prepare the SMMU for power-off, and then re-initialize it, without the
    /// power ever going.
    PrepareAndReinit,
    /// As `PrepareAndReinit`, with the power removed and restored in between.
    Cycle,
}

/// A step of [`MtPower`], for [`MtHarness::mt_power`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MtPowerStep {
    /// The driver prepares the SMMU for power-off.
    Prepare,
    /// The power goes.
    Off,
    /// The power comes back.
    On,
    /// The driver re-initializes the SMMU.
    Reinit,
}

/// A round of concurrent requests.
#[derive(Clone, Debug, Default)]
pub struct MtRound {
    /// Chooses the order in which the threads take turns.
    pub schedule_seed: u64,
    /// The requests of each thread, in the order it makes them.
    pub threads: Vec<Vec<MtOp>>,
    /// Streams whose device reads an address which is never mapped, one after another, while
    /// the threads run.
    pub faults: Vec<u16>,
    /// What happens to the SMMU's power while the threads run. It is in use again by the end.
    pub power: MtPower,
}

/// What a harness provides for [`run_round`].
///
/// The functions without `self` are called on the round's threads, in the middle of each
/// other, and so touch nothing but the driver. The rest are called with nothing running.
pub trait MtHarness {
    /// A reference to a BTI of the driver.
    type Bti: Clone + Send + 'static;
    /// A reference to a PMT of the driver.
    type Pmt: Send + 'static;

    /// Readies the hardware model for calls into the driver from any thread, and for device
    /// accesses in the middle of them (`SimStage1TlbAndPwc::set_mid_operation`). Returns
    /// `false` if there is no SMMU to call.
    fn mt_begin(&mut self) -> bool;
    /// Undoes `mt_begin`.
    fn mt_end(&mut self);
    /// The reference specification.
    fn mt_spec(&mut self) -> &mut AbstractIommuSpec;
    /// The BTI behind a handle.
    fn mt_bti(&self, bti: BtiHandle) -> Option<Self::Bti>;
    /// Takes the BTI behind a handle, which is then free.
    fn mt_take_bti(&mut self, bti: BtiHandle) -> Option<Self::Bti>;
    /// Whether the handle is free.
    fn mt_bti_slot_free(&self, slot: usize) -> bool;
    /// Makes `bti` the BTI behind the free handle `slot`.
    fn mt_store_bti(&mut self, slot: usize, bti: Self::Bti);
    /// Takes the PMT behind a handle, which is then free.
    fn mt_take_pmt(&mut self, pmt: PmtHandle) -> Option<Self::Pmt>;
    /// Whether the handle is free.
    fn mt_pmt_slot_free(&self, slot: usize) -> bool;
    /// Makes `pmt` the PMT behind the free handle `slot`.
    fn mt_store_pmt(&mut self, slot: usize, pmt: Self::Pmt);
    /// Something which creates a BTI given its ID in the shared sequences' form.
    fn mt_bti_creator(&self) -> Box<dyn Fn(u64) -> Result<Self::Bti, Status> + Send>;
    /// Something which has the device on a stream read an address which is never mapped (given
    /// the stream) and delivers whatever interrupts are pending and unmasked (always). It
    /// returns whether the hardware recorded a fault for the access, which the driver must then
    /// act on, and whether an interrupt handler ran.
    fn mt_device(&self) -> Box<dyn FnMut(Option<u16>) -> (bool, bool) + Send + '_>;

    /// Something which makes a step of a power transition, returning whether the driver
    /// reported success.
    fn mt_power(&self) -> Box<dyn FnMut(MtPowerStep) -> bool + Send + '_>;
    /// Notes that the round's power transition, if it had one, is over, and whether every step
    /// of it succeeded: the hardware is in use again.
    fn mt_power_done(&mut self, succeeded: bool);

    /// The BTI's last handle is closed.
    fn mt_close_bti(bti: Self::Bti);
    /// `zx_bti_pin`.
    fn mt_map(
        bti: &Self::Bti,
        vmo: SmmuPinnedVmo,
        perms: u32,
        contiguous: RequireContiguousMapping,
    ) -> Result<Self::Pmt, Status>;
    /// The device address of the start of a pin.
    fn mt_pmt_iova(pmt: &Self::Pmt) -> u64;
    /// `zx_pmt_unpin`, and the close of the handle.
    fn mt_unpin(pmt: Self::Pmt);
    /// The handle is closed with the memory still pinned.
    fn mt_leak(pmt: Self::Pmt);
    /// `zx_bti_release_quarantine`.
    fn mt_release_quarantine(bti: &Self::Bti);
    /// Whether the BTI is in its fault state, and how many pins it has quarantined.
    fn mt_bti_state(bti: &Self::Bti) -> (bool, usize);
}

// What a request did, as its thread left it.
enum Raw<H: MtHarness> {
    Bti(Result<H::Bti, Status>),
    Pin(Result<Option<(H::Pmt, u64)>, Status>),
    Done,
}

// What `explain` needs to know of a request or a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    // Does nothing which depends on the order.
    Free,
    // A pin on this BTI which succeeded: the BTI was not in its fault state.
    PinOk(usize),
    // A pin on this BTI refused with `BAD_STATE`: it was.
    PinRefused(usize),
    // A pin of this BTI's leaked: the BTI enters its fault state with one more quarantined.
    Leak(usize, usize),
    // The BTI leaves its fault state and its quarantine is emptied.
    Release(usize),
    // A device of this BTI faulted: the BTI enters its fault state if it is not in it.
    Fault(usize),
    // As `Fault`, or nothing: the fault was recorded in hardware which was then prepared for
    // power-off, and whether the driver heard of it first depends on where it had got to.
    FaultOrNot(usize),
}

type BtiStates = [(bool, usize); MAX_MODEL_BTIS];

/// When a step was begun and when it was over, by a clock which ticks at each such moment of
/// a round. A fault is over when the driver has finished acting on it, which nothing shows:
/// `u64::MAX`.
type Span = (u64, u64);

/// Looks for an order of `lists`' steps which takes the BTIs from `start` to `end` (where
/// `end` says: a BTI which is gone is in no state to compare). Returns the steps in that
/// order, as `(list, index)`.
///
/// The order keeps each list's own, and it keeps what was seen to happen: a step which was
/// over (`spans`) before another was begun comes before it. Two steps are only free to go
/// either way round if they overlapped.
fn explain(
    lists: &[Vec<Step>],
    spans: &[Vec<Span>],
    start: &BtiStates,
    end: &[Option<(bool, usize)>; MAX_MODEL_BTIS],
) -> Option<Vec<(usize, usize)>> {
    fn search(
        lists: &[Vec<Step>],
        spans: &[Vec<Span>],
        at: &mut Vec<usize>,
        state: &mut BtiStates,
        end: &[Option<(bool, usize)>; MAX_MODEL_BTIS],
        order: &mut Vec<(usize, usize)>,
        dead: &mut HashSet<(Vec<usize>, BtiStates)>,
    ) -> bool {
        if at.iter().zip(lists).all(|(at, list)| *at == list.len()) {
            return state.iter().zip(end).all(|(state, end)| end.is_none_or(|end| end == *state));
        }
        if dead.contains(&(at.clone(), *state)) {
            return false;
        }
        for list in 0..lists.len() {
            let Some(step) = lists[list].get(at[list]).copied() else {
                continue;
            };
            // Not before a step which was over when this one was begun. (Each list's steps
            // are in the order they were made, so its next is the first of them to be over.)
            let begun = spans[list][at[list]].0;
            let overtakes = (0..lists.len())
                .any(|other| spans[other].get(at[other]).is_some_and(|span| span.1 < begun));
            if overtakes {
                continue;
            }
            let before = *state;
            let possible = match step {
                Step::Free => true,
                Step::PinOk(bti) => !state[bti].0,
                Step::PinRefused(bti) => state[bti].0,
                Step::Leak(bti, _) => {
                    state[bti] = (true, state[bti].1 + 1);
                    true
                }
                Step::Release(bti) => {
                    state[bti] = (false, 0);
                    true
                }
                Step::Fault(bti) | Step::FaultOrNot(bti) => {
                    state[bti].0 = true;
                    true
                }
            };
            if possible {
                order.push((list, at[list]));
                at[list] += 1;
                if search(lists, spans, at, state, end, order, dead) {
                    return true;
                }
                if matches!(step, Step::FaultOrNot(_)) {
                    // And as if it had not happened.
                    *state = before;
                    if search(lists, spans, at, state, end, order, dead) {
                        return true;
                    }
                }
                at[list] -= 1;
                order.pop();
            }
            *state = before;
        }
        dead.insert((at.clone(), *state));
        false
    }
    let mut order = Vec::new();
    let mut state = *start;
    search(
        lists,
        spans,
        &mut std::vec![0; lists.len()],
        &mut state,
        end,
        &mut order,
        &mut HashSet::new(),
    )
    .then_some(order)
}

/// Checks [`explain`] on rounds whose answer is known: an oracle which accepted everything
/// would pass every test which uses it.
pub fn test_explain() -> bool {
    let mut unfaulted: BtiStates = [(false, 0); MAX_MODEL_BTIS];
    let mut faulted = unfaulted;
    faulted[0] = (true, 0);
    let as_end = |states: &BtiStates| states.map(Some);
    let overlapping = |lists: &[Vec<Step>]| -> Vec<Vec<Span>> {
        lists.iter().map(|list| list.iter().map(|_| (1, u64::MAX)).collect()).collect()
    };
    let mut ok = true;
    let mut expect = |what: &str, found: bool, wanted: bool| {
        if found != wanted {
            dprintf!(INFO, "explain: {}: explained {}, expected {}\n", what, found, wanted);
            ok = false;
        }
    };

    // A pin refused beside a release: the pin first. Not if the release was over before the
    // pin was asked for.
    let lists = [std::vec![Step::Release(0)], std::vec![Step::PinRefused(0)]];
    let found = explain(&lists, &overlapping(&lists), &faulted, &as_end(&unfaulted));
    expect("refused, then released", found == Some(std::vec![(1, 0), (0, 0)]), true);
    let spans = [std::vec![(1, 2)], std::vec![(3, 4)]];
    expect(
        "refused after the release was over",
        explain(&lists, &spans, &faulted, &as_end(&unfaulted)).is_some(),
        false,
    );

    // A pin which succeeds on a BTI in its fault state needs a release before it.
    let lists = [std::vec![Step::PinOk(0)]];
    expect(
        "pin on a faulted BTI",
        explain(&lists, &overlapping(&lists), &faulted, &as_end(&faulted)).is_some(),
        false,
    );
    let lists = [std::vec![Step::PinOk(0)], std::vec![Step::Release(0)]];
    expect(
        "pin after a release",
        explain(&lists, &overlapping(&lists), &faulted, &as_end(&unfaulted)).is_some(),
        true,
    );

    // A fault leaves its BTI in its fault state unless a release comes after it; and a
    // thread's own order is kept: a pin made before a leak by the same thread cannot be
    // refused because of it.
    let lists = [std::vec![Step::Fault(0)], std::vec![Step::Free]];
    expect(
        "a fault lost",
        explain(&lists, &overlapping(&lists), &unfaulted, &as_end(&unfaulted)).is_some(),
        false,
    );
    let lists = [std::vec![Step::Fault(0)], std::vec![Step::Release(0)]];
    for end in [&unfaulted, &faulted] {
        expect(
            "a fault beside a release",
            explain(&lists, &overlapping(&lists), &unfaulted, &as_end(end)).is_some(),
            true,
        );
    }
    let mut leaked = unfaulted;
    leaked[0] = (true, 1);
    let lists = [std::vec![Step::PinRefused(0), Step::Leak(0, 3)]];
    expect(
        "refused before its own thread's leak",
        explain(&lists, &overlapping(&lists), &unfaulted, &as_end(&leaked)).is_some(),
        false,
    );
    let lists = [std::vec![Step::Leak(0, 3), Step::PinRefused(0)]];
    expect(
        "refused after its own thread's leak",
        explain(&lists, &overlapping(&lists), &unfaulted, &as_end(&leaked)).is_some(),
        true,
    );

    // A leak before a release is emptied by it; after it, it is still there. And a BTI which
    // is gone is not compared.
    let lists = [std::vec![Step::Leak(0, 3)], std::vec![Step::Release(0)]];
    unfaulted[1] = (true, 2);
    let mut wrong_count = leaked;
    wrong_count[0] = (true, 2);
    wrong_count[1] = (true, 2);
    leaked[1] = (true, 2);
    for (end, wanted) in [(&unfaulted, true), (&leaked, true), (&wrong_count, false)] {
        expect(
            "a leak beside a release",
            explain(&lists, &overlapping(&lists), &unfaulted, &as_end(end)).is_some(),
            wanted,
        );
    }
    let mut gone = as_end(&wrong_count);
    gone[0] = None;
    expect(
        "a BTI which is gone",
        explain(&lists, &overlapping(&lists), &unfaulted, &gone).is_some(),
        true,
    );
    ok
}

/// Returns whether `fault` is one the hardware reports to the driver, as against none, or one
/// of a model's own diagnostics.
pub fn is_reported_fault(fault: DmaFaultType) -> bool {
    matches!(
        fault,
        DmaFaultType::TranslationFault
            | DmaFaultType::PermissionFault
            | DmaFaultType::AccessFlagFault
            | DmaFaultType::AddressSizeFault
    )
}

fn discontiguous_pages(base_pa: u64, pages: usize) -> ([u64; MAX_DISCONTIG_PAGES], usize) {
    let mut out = [0u64; MAX_DISCONTIG_PAGES];
    let pages = pages.min(MAX_DISCONTIG_PAGES);
    for (i, page) in out.iter_mut().take(pages).enumerate() {
        *page = base_pa + (i as u64) * 2 * PAGE_SIZE;
    }
    (out, pages)
}

/// Makes the requests of `round` concurrently (see the module), tells the reference
/// specification what they did, and returns what became of each.
///
/// Returns `None`, having logged why, if the round cannot be run as given or if no order of
/// its requests accounts for what the driver did.
pub fn run_round<H: MtHarness>(h: &mut H, round: &MtRound) -> Option<Vec<Vec<MtOutcome>>> {
    macro_rules! give_up {
        ($($arg:tt)*) => {{
            dprintf!(INFO, "CONCURRENT ROUND FAILURE (schedule seed {:#x}): ", round.schedule_seed);
            dprintf!(INFO, $($arg)*);
            dprintf!(INFO, "\n  round: {:?}\n", round);
            return None;
        }};
    }
    // Where the BTIs stand, and which BTI each stream which is to fault belongs to.
    let mut start: BtiStates = [(false, 0); MAX_MODEL_BTIS];
    for (idx, state) in start.iter_mut().enumerate() {
        let spec = h.mt_spec();
        if spec.bti(idx).occupied {
            *state = (spec.bti(idx).in_fault, spec.expected_bti_quarantine_count(idx));
        }
    }
    let fault_owners: Vec<Option<usize>> = round
        .faults
        .iter()
        .map(|sid| {
            let spec = h.mt_spec();
            (0..MAX_MODEL_BTIS).find(|idx| {
                spec.bti(*idx).occupied && spec.bti(*idx).matches_stream_id(u32::from(*sid))
            })
        })
        .collect();

    // Upfront validation before taking any handles from `h`, so `give_up!` never drops taken
    // BTI/PMT handles unclosed or unpinned.
    let extra_threads = 2 + usize::from(round.power != MtPower::Stays);
    if round.threads.len() + extra_threads > host_env::MAX_CONCURRENT_THREADS {
        give_up!(
            "too many threads ({} + {} helper threads > {})",
            round.threads.len(),
            extra_threads,
            host_env::MAX_CONCURRENT_THREADS
        );
    }
    let free_bti_list: Vec<usize> = (0..MAX_MODEL_BTIS)
        .filter(|slot| h.mt_bti_slot_free(*slot) && !h.mt_spec().bti(*slot).occupied)
        .collect();
    let free_pmt_list: Vec<usize> = (0..super::MAX_MODEL_PMTS)
        .filter(|slot| h.mt_pmt_slot_free(*slot) && !h.mt_spec().pmt(*slot).occupied)
        .collect();
    {
        let mut needed_btis = 0usize;
        let mut needed_pmts = 0usize;
        let mut closing_btis = HashSet::new();
        let mut taking_pmts = HashSet::new();
        for ops in &round.threads {
            for op in ops {
                match *op {
                    MtOp::CreateBti { .. } => {
                        needed_btis += 1;
                        if needed_btis > free_bti_list.len() {
                            give_up!("no handle left for a new BTI");
                        }
                    }
                    MtOp::CloseBti(bti) => {
                        if h.mt_bti(bti).is_none() || !closing_btis.insert(bti.0) {
                            give_up!("no BTI behind {:?}", bti);
                        }
                    }
                    MtOp::Pin { bti, pages, contiguous, then_unpin, .. } => {
                        if !contiguous && pages > MAX_DISCONTIG_PAGES {
                            give_up!(
                                "discontiguous pin of {pages} pages exceeds MAX_DISCONTIG_PAGES ({MAX_DISCONTIG_PAGES})"
                            );
                        }
                        if h.mt_bti(bti).is_none() || closing_btis.contains(&bti.0) {
                            give_up!("no BTI behind {:?}", bti);
                        }
                        if !then_unpin {
                            needed_pmts += 1;
                            if needed_pmts > free_pmt_list.len() {
                                give_up!("no handle left for a new pin");
                            }
                        }
                    }
                    MtOp::Unpin(pmt) | MtOp::Leak(pmt) => {
                        if h.mt_pmt_slot_free(pmt.0) || !taking_pmts.insert(pmt.0) {
                            give_up!("no pin behind {:?}", pmt);
                        }
                    }
                    MtOp::ReleaseQuarantine(bti) => {
                        if h.mt_bti(bti).is_none() || closing_btis.contains(&bti.0) {
                            give_up!("no BTI behind {:?}", bti);
                        }
                    }
                }
            }
        }
    }
    if !h.mt_begin() {
        give_up!("there is no SMMU");
    }

    // Everything a request needs from the harness is taken from it now: the threads do not
    // touch it. A new BTI or pin is given its handle now, too.
    let mut free_bti_slots = free_bti_list.into_iter();
    let mut free_pmt_slots = free_pmt_list.into_iter();
    // For each request: the handle its result will have, if it has one.
    let mut slots: Vec<Vec<Option<usize>>> = Vec::new();
    let mut steps: Vec<Vec<Step>> = Vec::new();
    let mut actions: Vec<Vec<Box<dyn FnOnce() -> Raw<H> + Send>>> = Vec::new();
    let mut alive: Vec<(usize, H::Bti)> = Vec::new();
    for idx in 0..MAX_MODEL_BTIS {
        if let Some(bti) = h.mt_bti(BtiHandle(idx)) {
            alive.push((idx, bti));
        }
    }
    for ops in &round.threads {
        let mut thread_slots = Vec::new();
        let mut thread_steps = Vec::new();
        let mut thread_actions: Vec<Box<dyn FnOnce() -> Raw<H> + Send>> = Vec::new();
        for op in ops {
            let mut slot = None;
            let mut step = Step::Free;
            match *op {
                MtOp::CreateBti { bti_id } => {
                    let free = free_bti_slots.next().expect("validated upfront");
                    slot = Some(free);
                    let create = h.mt_bti_creator();
                    thread_actions.push(Box::new(move || Raw::Bti(create(bti_id))));
                }
                MtOp::CloseBti(bti) => {
                    let bti_ref = h.mt_take_bti(bti).expect("validated upfront");
                    alive.retain(|(idx, _)| *idx != bti.0);
                    thread_actions.push(Box::new(move || {
                        H::mt_close_bti(bti_ref);
                        Raw::Done
                    }));
                }
                MtOp::Pin { bti, base_pa, pages, perms, contiguous, then_unpin } => {
                    let bti_ref = h.mt_bti(bti).expect("validated upfront");
                    if !then_unpin {
                        let free = free_pmt_slots.next().expect("validated upfront");
                        slot = Some(free);
                    }
                    // Decided when the result is known.
                    step = Step::PinOk(bti.0);
                    thread_actions.push(Box::new(move || {
                        let size = (pages as u64) * PAGE_SIZE;
                        let (vmo, required) = if contiguous {
                            (
                                SmmuPinnedVmo::new_contiguous_with_offset(base_pa, pages, 0, size),
                                RequireContiguousMapping::Yes,
                            )
                        } else {
                            let (list, count) = discontiguous_pages(base_pa, pages);
                            (
                                SmmuPinnedVmo::new_discontiguous_with_offset(
                                    &list[..count],
                                    0,
                                    size,
                                ),
                                RequireContiguousMapping::No,
                            )
                        };
                        Raw::Pin(H::mt_map(&bti_ref, vmo, perms, required).map(|pmt| {
                            if then_unpin {
                                H::mt_unpin(pmt);
                                None
                            } else {
                                let iova = H::mt_pmt_iova(&pmt);
                                Some((pmt, iova))
                            }
                        }))
                    }));
                }
                MtOp::Unpin(pmt) => {
                    let pmt_ref = h.mt_take_pmt(pmt).expect("validated upfront");
                    thread_actions.push(Box::new(move || {
                        H::mt_unpin(pmt_ref);
                        Raw::Done
                    }));
                }
                MtOp::Leak(pmt) => {
                    let pmt_ref = h.mt_take_pmt(pmt).expect("validated upfront");
                    step = Step::Leak(h.mt_spec().pmt(pmt.0).bti_idx, pmt.0);
                    thread_actions.push(Box::new(move || {
                        H::mt_leak(pmt_ref);
                        Raw::Done
                    }));
                }
                MtOp::ReleaseQuarantine(bti) => {
                    let bti_ref = h.mt_bti(bti).expect("validated upfront");
                    step = Step::Release(bti.0);
                    thread_actions.push(Box::new(move || {
                        H::mt_release_quarantine(&bti_ref);
                        Raw::Done
                    }));
                }
            }
            thread_slots.push(slot);
            thread_steps.push(step);
        }
        slots.push(thread_slots);
        steps.push(thread_steps);
        actions.push(thread_actions);
    }

    let device = Mutex::new(h.mt_device());
    let power_succeeded = AtomicBool::new(true);
    let faults = round.faults.clone();
    // For each fault, whether the hardware recorded it.
    let recorded: Mutex<Vec<bool>> = Mutex::new(Vec::new());
    let results: Mutex<Vec<Vec<Raw<H>>>> =
        Mutex::new(round.threads.iter().map(|_| Vec::new()).collect());
    let requesters_left = AtomicUsize::new(actions.len());
    // When each request, and then each fault, was begun and was over.
    let clock = AtomicU64::new(0);
    let tick = || clock.fetch_add(1, Ordering::Relaxed) + 1;
    let spans: Mutex<Vec<Vec<Span>>> =
        Mutex::new(round.threads.iter().map(|_| Vec::new()).collect());
    let fault_spans: Mutex<Vec<Span>> = Mutex::new(Vec::new());
    let device_done = AtomicBool::new(false);
    let mut bodies: Vec<Box<dyn FnOnce() + Send + '_>> = Vec::new();
    for (thread, thread_actions) in actions.into_iter().enumerate() {
        let (results, requesters_left, spans, tick) = (&results, &requesters_left, &spans, &tick);
        bodies.push(Box::new(move || {
            for action in thread_actions {
                let begun = tick();
                let result = action();
                spans.lock().unwrap()[thread].push((begun, tick()));
                results.lock().unwrap()[thread].push(result);
            }
            requesters_left.fetch_sub(1, Ordering::AcqRel);
        }));
    }
    {
        let (requesters_left, device_done) = (&requesters_left, &device_done);
        let (device, recorded, fault_spans, tick) = (&device, &recorded, &fault_spans, &tick);
        // The hardware: a device's accesses, and the interrupts they and the driver cause.
        bodies.push(Box::new(move || {
            for sid in faults {
                fault_spans.lock().unwrap().push((tick(), u64::MAX));
                let (fault_recorded, _) = (device.lock().unwrap())(Some(sid));
                recorded.lock().unwrap().push(fault_recorded);
                SmmuEnv::host_yield_thread();
            }
            while requesters_left.load(Ordering::Acquire) != 0 {
                let _ = (device.lock().unwrap())(None);
                SmmuEnv::host_yield_thread();
            }
            device_done.store(true, Ordering::Release);
        }));
        // Whoever sequences the power. A few turns are given up before each step, so that
        // where the steps fall among the requests differs from round to round.
        if round.power != MtPower::Stays {
            let mut power = h.mt_power();
            let power_succeeded = &power_succeeded;
            let mut pauses = round.schedule_seed.rotate_left(17);
            bodies.push(Box::new(move || {
                let steps: &[MtPowerStep] = if round.power == MtPower::Cycle {
                    &[MtPowerStep::Prepare, MtPowerStep::Off, MtPowerStep::On, MtPowerStep::Reinit]
                } else {
                    &[MtPowerStep::Prepare, MtPowerStep::Reinit]
                };
                for step in steps {
                    for _ in 0..pauses % 8 {
                        SmmuEnv::host_yield_thread();
                    }
                    pauses /= 8;
                    if !power(*step) {
                        power_succeeded.store(false, Ordering::Release);
                    }
                }
            }));
        }
        // The driver's worker thread.
        bodies.push(Box::new(move || {
            loop {
                let last_time = device_done.load(Ordering::Acquire);
                host_env::run_deferred_work_as_worker();
                if last_time {
                    break;
                }
                SmmuEnv::host_yield_thread();
            }
        }));
    }
    host_env::set_work_has_own_thread(true);
    let run = host_env::run_concurrently(round.schedule_seed, bodies);
    // For whoever is looking into a failure: how much each round's threads took turns.
    if std::env::var_os("ARM_SMMU_CONCURRENT_TRACE").is_some() {
        std::eprintln!("round {:#x}: {:?}", round.schedule_seed, run);
    }
    // The requests have been made. The hardware and the worker carry on until neither has
    // anything left to do: an interrupt which was masked while the worker dealt with the one
    // before is taken once the worker has unmasked it.
    loop {
        let (_, handler_ran) = (device.lock().unwrap())(None);
        host_env::run_deferred_work_as_worker();
        if !handler_ran {
            break;
        }
    }
    host_env::set_work_has_own_thread(false);
    drop(device);
    h.mt_power_done(power_succeeded.load(Ordering::Acquire));
    h.mt_end();
    // A fault the hardware recorded puts its BTI in its fault state. One it did not (the
    // stream is not translated, or its BTI was already in that state, or the access found a
    // table half way through being unlinked) does nothing. Each is a list of its own: the
    // driver need not act on two faults in the order the devices caused them (two context
    // banks' interrupts are two interrupts).
    let fault_steps: Vec<Vec<Step>> = fault_owners
        .iter()
        .zip(recorded.into_inner().unwrap())
        .map(|(owner, recorded)| match owner {
            Some(idx) if recorded && round.power != MtPower::Stays => {
                std::vec![Step::FaultOrNot(*idx)]
            }
            Some(idx) if recorded => std::vec![Step::Fault(*idx)],
            _ => std::vec![Step::Free],
        })
        .collect();

    // Nothing is running. What did the requests do?
    let results = results.into_inner().unwrap();
    // From here on a round which is given up on has pins and BTIs which nobody will be given:
    // let go of them as their owner would, so that the test can end in good order.
    macro_rules! give_up {
        ($($arg:tt)*) => {{
            dprintf!(INFO, "CONCURRENT ROUND FAILURE (schedule seed {:#x}): ", round.schedule_seed);
            dprintf!(INFO, $($arg)*);
            dprintf!(INFO, "\n  round: {:?}\n", round);
            let _ = h.mt_begin();
            for result in results.into_iter().flatten() {
                match result {
                    Raw::Pin(Ok(Some((pmt, _)))) => H::mt_unpin(pmt),
                    Raw::Bti(Ok(bti)) => H::mt_close_bti(bti),
                    _ => {}
                }
            }
            h.mt_end();
            return None;
        }};
    }
    for (thread, ops) in round.threads.iter().enumerate() {
        for (i, (op, result)) in ops.iter().zip(&results[thread]).enumerate() {
            match (op, result) {
                (MtOp::Pin { .. }, Raw::Pin(Ok(_))) => {}
                (MtOp::Pin { bti, .. }, Raw::Pin(Err(Status::BAD_STATE))) => {
                    steps[thread][i] = Step::PinRefused(bti.0);
                }
                (MtOp::Pin { .. }, Raw::Pin(Err(status))) => {
                    give_up!("thread {} request {}: {:?} failed with {:?}", thread, i, op, status);
                }
                (MtOp::CreateBti { bti_id }, Raw::Bti(result)) => {
                    // The stream IDs of a new BTI may not overlap those of one which exists.
                    // (The caller does not create two which overlap in one round, or one which
                    // overlaps a BTI the round closes.)
                    let mask = ((bti_id >> 16) & 0x7fff) as u32;
                    let id = ((bti_id & 0x7fff) as u32) & !mask;
                    let spec = h.mt_spec();
                    let overlaps = (0..MAX_MODEL_BTIS).any(|idx| {
                        let other = spec.bti(idx);
                        spec.bti_is_bound_in_hw(idx)
                            && ((other.sid_val ^ id) & !(other.sid_mask | mask)) == 0
                    });
                    let as_expected = match result {
                        Ok(_) => !overlaps,
                        Err(status) => overlaps && *status == Status::ALREADY_EXISTS,
                    };
                    if !as_expected {
                        give_up!(
                            "thread {} request {}: {:?} gave {:?} (overlap: {})",
                            thread,
                            i,
                            op,
                            result.as_ref().err(),
                            overlaps
                        );
                    }
                }
                _ => {}
            }
        }
    }
    if !power_succeeded.load(Ordering::Acquire) {
        give_up!("a step of the power transition failed");
    }
    let mut end = start.map(Some);
    for (idx, bti) in &alive {
        end[*idx] = Some(H::mt_bti_state(bti));
    }
    for ops in &round.threads {
        for op in ops {
            if let MtOp::CloseBti(bti) = op {
                // Nothing else in the round used it, and nothing is left to compare.
                end[bti.0] = None;
            }
        }
    }
    steps.extend(fault_steps);
    let mut spans = spans.into_inner().unwrap();
    spans.extend(fault_spans.into_inner().unwrap().into_iter().map(|span| std::vec![span]));
    let Some(order) = explain(&steps, &spans, &start, &end) else {
        give_up!(
            "no order of the requests leaves the BTIs as the driver has them.\n  steps: {:?}\n  \
             begun and over: {:?}\n  (fault state, quarantined) before: {:?}\n  after: {:?}",
            steps,
            spans,
            &start[..],
            &end[..]
        );
    };

    // Tell the specification. First what unmaps, so that a pin which was given a device
    // address another pin gave up in the same round is not taken to overlap it.
    let mut outcomes: Vec<Vec<MtOutcome>> = Vec::new();
    let spec = h.mt_spec();
    for ops in &round.threads {
        for op in ops {
            if let MtOp::Unpin(pmt) = op {
                spec.on_pmt_unpinned(pmt.0);
                spec.on_pmt_zero_handles(pmt.0);
                spec.on_pmt_dropped(pmt.0);
            }
        }
    }
    // (A fault which may or may not have been acted on: the BTI's state says which.)
    for (list, index) in order {
        match steps[list][index] {
            Step::Leak(_, pmt) => {
                spec.on_pmt_zero_handles(pmt);
                spec.on_pmt_dropped(pmt);
            }
            Step::Release(bti) => spec.on_bti_release_quarantine(bti),
            Step::Fault(bti) => spec.set_bti_fault(bti, true),
            Step::FaultOrNot(bti) => {
                if end[bti].is_some_and(|(in_fault, _)| in_fault) {
                    spec.set_bti_fault(bti, true);
                }
            }
            Step::Free | Step::PinOk(_) | Step::PinRefused(_) => {}
        }
    }
    for (thread, (ops, results)) in round.threads.iter().zip(results).enumerate() {
        let mut thread_outcomes = Vec::new();
        for (i, (op, result)) in ops.iter().zip(results).enumerate() {
            let outcome = match (*op, result) {
                (MtOp::CloseBti(bti), _) => {
                    let spec = h.mt_spec();
                    spec.on_bti_zero_handles(bti.0);
                    spec.on_bti_dropped(bti.0);
                    MtOutcome::Done
                }
                (MtOp::CreateBti { bti_id }, Raw::Bti(Ok(bti))) => {
                    let slot = slots[thread][i].expect("given a handle above");
                    h.mt_store_bti(slot, bti);
                    let sid_mask = ((bti_id >> 16) & 0x7fff) as u32;
                    let sid_val = ((bti_id & 0x7fff) as u32) & !sid_mask;
                    let canon_bti_id = (u64::from(sid_mask) << 16) | u64::from(sid_val);
                    h.mt_spec().on_bti_created(slot, canon_bti_id, sid_val, sid_mask);
                    MtOutcome::Bti(Ok(BtiHandle(slot)))
                }
                (_, Raw::Bti(Err(status))) => MtOutcome::Bti(Err(status)),
                (
                    MtOp::Pin { bti, base_pa, pages, perms, contiguous, .. },
                    Raw::Pin(Ok(Some((pmt, iova)))),
                ) => {
                    let slot = slots[thread][i].expect("given a handle above");
                    h.mt_store_pmt(slot, pmt);
                    let size = (pages as u64) * PAGE_SIZE;
                    if contiguous {
                        h.mt_spec()
                            .on_pmt_mapped_contiguous(slot, bti.0, iova, base_pa, size, perms);
                    } else {
                        let (list, count) = discontiguous_pages(base_pa, pages);
                        h.mt_spec().on_pmt_mapped_discontiguous(
                            slot,
                            bti.0,
                            iova,
                            &list[..count],
                            size,
                            perms,
                        );
                    }
                    MtOutcome::Pin(Ok(Some((PmtHandle(slot), iova))))
                }
                (_, Raw::Pin(Ok(_))) => MtOutcome::Pin(Ok(None)),
                (_, Raw::Pin(Err(status))) => MtOutcome::Pin(Err(status)),
                _ => MtOutcome::Done,
            };
            thread_outcomes.push(outcome);
        }
        outcomes.push(thread_outcomes);
    }
    Some(outcomes)
}

// ------------------------------------------------------------------
// The randomized sequence
// ------------------------------------------------------------------

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.next().is_multiple_of(n)
    }
}

#[derive(Clone, Copy)]
struct StressPmt {
    handle: PmtHandle,
    iova: u64,
    pages: usize,
}

struct StressBti {
    handle: BtiHandle,
    sid: u16,
    pmts: Vec<StressPmt>,
    // Pins of this BTI's which the driver holds in quarantine.
    quarantined: usize,
}

/// How many BTIs the sequence keeps in use at most. Few, so that each is used by several
/// threads in most rounds.
const STRESS_MAX_BTIS: usize = 3;
/// How many pins a BTI is given at most.
const STRESS_MAX_PMTS_PER_BTI: usize = 8;
/// How many pins and quarantined pins there may be in all: the handles a harness has, less
/// what one round can add.
const STRESS_MAX_PMTS: usize = super::MAX_MODEL_PMTS - 16;

/// What [`run_concurrent_mini_stress`] did.
#[derive(Clone, Copy, Debug, Default)]
pub struct MtStressStats {
    /// Rounds run.
    pub rounds: usize,
    /// Requests made in them.
    pub requests: usize,
    /// Requests made on a BTI which another thread also made a request on in the same round.
    pub shared_bti_requests: usize,
    /// Rounds during which the SMMU was prepared for power-off and re-initialized.
    pub power_rounds: usize,
}

/// Runs rounds of concurrent requests, chosen by `seed`, against a few BTIs in `mode`, until
/// `rounds` have been run or `budget` has passed, checking after each round what
/// `run_randomized_mini_stress` checks after each step.
///
/// A seed gives the same requests and the same schedules every time, on the same build.
pub fn run_concurrent_mini_stress<S: super::SmmuUnderTest>(
    sut: &mut S,
    mode: ArmSmmuMode,
    seed: u64,
    rounds: usize,
    budget: core::time::Duration,
    stats: &mut MtStressStats,
) -> bool {
    use crate::arm_smmu::common::constants::{
        IOMMU_FLAG_PERM_EXECUTE, IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE,
    };
    macro_rules! check {
        ($cond:expr, $round:expr) => {
            if !($cond) {
                dprintf!(
                    INFO,
                    "CONCURRENT SEQUENCE FAILURE at {}:{}: {}\n  seed {:#x}, round {}: {:?}\n",
                    file!(),
                    line!(),
                    stringify!($cond),
                    seed,
                    stats.rounds,
                    $round
                );
                return false;
            }
        };
    }
    let mode_str = match mode {
        ArmSmmuMode::Enforced => "enforced",
        ArmSmmuMode::Passthru => "passthru",
        ArmSmmuMode::Disabled => "disabled",
    };
    dprintf!(
        INFO,
        "[Backend: {}] ConcurrentMiniStress({}, seed={:#x}, rounds={})\n",
        sut.backend_name(),
        mode_str,
        seed,
        rounds
    );
    let started = std::time::Instant::now();
    let mut rng = SplitMix64(seed);
    sut.reset_default(mode_str);
    check!(sut.create_smmu() == Ok(()), ());

    let mut btis: Vec<StressBti> = Vec::new();
    for sid in [0x100u16, 0x101] {
        let Ok(handle) = sut.create_bti(sid as u64) else {
            return false;
        };
        btis.push(StressBti { handle, sid, pmts: Vec::new(), quarantined: 0 });
    }
    let mut next_phys_page: u64 = 0x1_0000_0000;
    let mut recently_unmapped: [Option<(u16, u64, usize)>; 8] = [None; 8];
    let mut recent_next = 0usize;

    while stats.rounds < rounds && started.elapsed() < budget {
        // Which BTIs (by position in `btis`) the round closes, and which it uses otherwise.
        let mut closing: Vec<usize> = Vec::new();
        let mut used: Vec<Vec<usize>> = Vec::new();
        let mut claimed: Vec<PmtHandle> = Vec::new();
        let mut new_sids: Vec<u16> = Vec::new();
        let mut new_pins = 0usize;
        let held: usize = btis.iter().map(|b| b.pmts.len() + b.quarantined).sum();
        let mut round = MtRound { schedule_seed: rng.next(), ..MtRound::default() };

        let thread_count = 2 + rng.below(3);
        for _ in 0..thread_count {
            let op_count = 1 + rng.below(3);
            let mut ops: Vec<MtOp> = Vec::new();
            let mut thread_used: Vec<usize> = Vec::new();
            // Not every choice can be made every time: give up on a thread's list after a few
            // which could not.
            let mut tries = 0;
            while ops.len() < op_count && tries < 12 {
                tries += 1;
                let open: Vec<usize> = (0..btis.len()).filter(|b| !closing.contains(b)).collect();
                let action = rng.below(100);
                if action < 8 {
                    // Create a BTI, or try to create one whose stream is taken.
                    if rng.one_in(4) && !open.is_empty() {
                        let b = open[rng.below(open.len())];
                        thread_used.push(b);
                        ops.push(MtOp::CreateBti { bti_id: btis[b].sid as u64 });
                    } else if btis.len() + new_sids.len() < STRESS_MAX_BTIS {
                        let sid = 0x100 + rng.below(32) as u16;
                        if btis.iter().all(|b| b.sid != sid) && !new_sids.contains(&sid) {
                            new_sids.push(sid);
                            ops.push(MtOp::CreateBti { bti_id: sid as u64 });
                        }
                    }
                } else if action < 14 {
                    // Close a BTI nothing else in the round uses: unpin what it has, release
                    // its quarantine, and close it.
                    let free: Vec<usize> = open
                        .iter()
                        .copied()
                        .filter(|b| {
                            !used.iter().any(|u| u.contains(b))
                                && !thread_used.contains(b)
                                && btis[*b].pmts.len() <= 3
                        })
                        .collect();
                    if !free.is_empty() && open.len() > 1 {
                        let b = free[rng.below(free.len())];
                        closing.push(b);
                        for pmt in &btis[b].pmts {
                            ops.push(MtOp::Unpin(pmt.handle));
                            claimed.push(pmt.handle);
                        }
                        if btis[b].quarantined != 0 || sut.bti_in_fault_state(btis[b].handle) {
                            ops.push(MtOp::ReleaseQuarantine(btis[b].handle));
                        }
                        ops.push(MtOp::CloseBti(btis[b].handle));
                        break;
                    }
                } else if open.is_empty() {
                    continue;
                } else if action < 55 {
                    let b = open[rng.below(open.len())];
                    if btis[b].pmts.len() < STRESS_MAX_PMTS_PER_BTI
                        && held + new_pins < STRESS_MAX_PMTS
                    {
                        let contiguous = rng.one_in(2);
                        // Mostly small. One contiguous pin in twelve spans several last-level
                        // tables, and is invalidated by ASID when it is unmapped.
                        let pages = if contiguous && rng.one_in(12) {
                            257 + rng.below(512)
                        } else {
                            1 + rng.below(16)
                        };
                        let perms = [
                            IOMMU_FLAG_PERM_READ,
                            IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE,
                            IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_EXECUTE,
                            IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE | IOMMU_FLAG_PERM_EXECUTE,
                        ][rng.below(4)];
                        let then_unpin = rng.one_in(4);
                        let base_pa = next_phys_page;
                        next_phys_page += (pages as u64) * 2 * PAGE_SIZE;
                        if !then_unpin {
                            new_pins += 1;
                        }
                        thread_used.push(b);
                        ops.push(MtOp::Pin {
                            bti: btis[b].handle,
                            base_pa,
                            pages,
                            perms,
                            contiguous,
                            then_unpin,
                        });
                    }
                } else if action < 88 {
                    // Unpin, or one time in six leak, a pin nothing else in the round has.
                    let b = open[rng.below(open.len())];
                    let unclaimed: Vec<StressPmt> = btis[b]
                        .pmts
                        .iter()
                        .copied()
                        .filter(|p| !claimed.contains(&p.handle))
                        .collect();
                    if !unclaimed.is_empty() {
                        let pmt = unclaimed[rng.below(unclaimed.len())];
                        claimed.push(pmt.handle);
                        thread_used.push(b);
                        ops.push(if rng.one_in(6) {
                            MtOp::Leak(pmt.handle)
                        } else {
                            MtOp::Unpin(pmt.handle)
                        });
                    }
                } else {
                    let b = open[rng.below(open.len())];
                    thread_used.push(b);
                    ops.push(MtOp::ReleaseQuarantine(btis[b].handle));
                }
            }
            if !ops.is_empty() {
                round.threads.push(ops);
                used.push(thread_used);
            }
        }
        // A device or two which fault, in one round in three.
        if rng.one_in(3) {
            for _ in 0..1 + rng.below(2) {
                let open: Vec<usize> = (0..btis.len()).filter(|b| !closing.contains(b)).collect();
                if !open.is_empty() {
                    round.faults.push(btis[open[rng.below(open.len())]].sid);
                }
            }
        }
        if round.threads.is_empty() {
            continue;
        }
        // In one round in eight the SMMU is prepared for power-off and re-initialized while
        // the requests are made, half the time losing its power in between.
        if rng.one_in(8) {
            round.power = if rng.one_in(2) { MtPower::Cycle } else { MtPower::PrepareAndReinit };
        }

        let Some(outcomes) = sut.run_concurrent_round(&round) else {
            check!(false, round);
            return false;
        };
        stats.rounds += 1;
        if round.power != MtPower::Stays {
            stats.power_rounds += 1;
        }
        for (thread, thread_used) in used.iter().enumerate() {
            stats.requests += round.threads[thread].len();
            stats.shared_bti_requests += thread_used
                .iter()
                .filter(|b| {
                    used.iter().enumerate().any(|(other, u)| other != thread && u.contains(b))
                })
                .count();
        }

        // What the round left.
        for (ops, outcomes) in round.threads.iter().zip(&outcomes) {
            for (op, outcome) in ops.iter().zip(outcomes) {
                match (*op, *outcome) {
                    (MtOp::CreateBti { bti_id }, MtOutcome::Bti(Ok(handle))) => {
                        btis.push(StressBti {
                            handle,
                            sid: bti_id as u16,
                            pmts: Vec::new(),
                            quarantined: 0,
                        });
                    }
                    (MtOp::Pin { bti, pages, .. }, MtOutcome::Pin(Ok(Some((handle, iova))))) => {
                        let owner = btis.iter_mut().find(|b| b.handle == bti);
                        check!(owner.is_some(), round);
                        owner.unwrap().pmts.push(StressPmt { handle, iova, pages });
                    }
                    (MtOp::Unpin(handle) | MtOp::Leak(handle), _) => {
                        for bti in &mut btis {
                            if let Some(at) = bti.pmts.iter().position(|p| p.handle == handle) {
                                let pmt = bti.pmts.remove(at);
                                recently_unmapped[recent_next % recently_unmapped.len()] =
                                    Some((bti.sid, pmt.iova, pmt.pages));
                                recent_next += 1;
                            }
                        }
                    }
                    (MtOp::CloseBti(handle), _) => btis.retain(|b| b.handle != handle),
                    _ => {}
                }
            }
        }
        for bti in &mut btis {
            bti.quarantined = sut.bti_quarantine_count(bti.handle);
        }

        // With nothing running: the checks made after every step of the sequence with one
        // thread.
        check!(sut.verify_invariants(), round);
        for bti in &btis {
            if mode == ArmSmmuMode::Enforced {
                for pmt in &bti.pmts {
                    let iova = pmt.iova + (rng.below(pmt.pages) as u64) * PAGE_SIZE + 0x40;
                    for perm in
                        [IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, IOMMU_FLAG_PERM_EXECUTE]
                    {
                        check!(
                            sut.translate_dma(u32::from(bti.sid), iova, perm)
                                == sut.spec_translate_dma(u32::from(bti.sid), iova, perm),
                            round
                        );
                    }
                }
            } else {
                check!(
                    sut.translate_dma(u32::from(bti.sid), 0x1234_5000, IOMMU_FLAG_PERM_READ)
                        == sut.spec_translate_dma(
                            u32::from(bti.sid),
                            0x1234_5000,
                            IOMMU_FLAG_PERM_READ
                        ),
                    round
                );
            }
        }
        if mode == ArmSmmuMode::Enforced {
            for &(sid, base, pages) in recently_unmapped.iter().flatten() {
                for iova in [base + 0x18, base + (rng.below(pages) as u64) * PAGE_SIZE + 0x7f0] {
                    check!(
                        sut.translate_dma(u32::from(sid), iova, IOMMU_FLAG_PERM_READ)
                            == sut.spec_translate_dma(u32::from(sid), iova, IOMMU_FLAG_PERM_READ),
                        round
                    );
                }
            }
        }
    }

    for bti in btis {
        for pmt in &bti.pmts {
            sut.pmt_unpin_and_drop(pmt.handle);
        }
        if sut.bti_in_fault_state(bti.handle) {
            sut.bti_release_quarantine(bti.handle);
        }
        sut.drop_bti(bti.handle);
    }
    sut.destroy_smmu();
    check!(!sut.has_hazard(), ());
    check!(sut.pmm_allocated_page_count() == 0, ());
    true
}
