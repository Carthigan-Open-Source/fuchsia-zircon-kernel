// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Residency-aware processor idle state selection and non-timer early-wakeup prediction.

use zx_types::zx_duration_mono_t;

use super::{IdlePowerModel, IdlePowerState};

/// Maximum number of idle states addressable by a `u8` `state_index`.
const MAX_IDLE_STATES: usize = u8::MAX as usize + 1;

/// Timing tolerance beyond an idle state's `exit_latency_ns` used to classify whether an idle
/// period ended at its scheduled timer deadline or was interrupted early by an external wakeup
/// (such as an IPI or device IRQ).
const TIMER_WAKEUP_SLACK_NS: zx_duration_mono_t = 50_000;

/// Early wakeups after sleeps at or above this threshold are long enough to exceed processor and
/// cluster break-even residencies, so the predictor clears any short-sleep cap rather than
/// tracking multi-hundred-millisecond intervals.
const MAX_TRACKED_EARLY_WAKEUP_NS: zx_duration_mono_t = 100_000_000;

/// Maximum number of strictly-narrowing idle state candidates returned by
/// [`select_idle_state_where`] (for example: system C4 -> cluster C3 -> per-CPU C2, plus headroom
/// for deeper hierarchies).
pub const MAX_IDLE_SELECTION_CANDIDATES: usize = 4;

/// Mechanism available to wake a processor from idle states that stop its local architectural
/// timer ([`super::IdleStateFlags::LOCAL_TIMER_STOPS`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TimerStopSupport {
    /// No always-on wakeup timer is available; all `LOCAL_TIMER_STOPS` states are skipped.
    Unsupported,
    /// An always-on external wakeup timer can wake every CPU, including the boot CPU and domains
    /// containing it.
    AlwaysOnWakeupTimer,
}

/// Ordered candidate chain of deep idle states selected from
/// [`super::EnergyModel::idle_states`].
///
/// Entries are non-zero `EnergyModel::idle_states` indices ordered deepest to shallowest with
/// strictly narrowing coordination scopes, ending with at most one per-CPU
/// (`coordination_scope_mask(scope_cpu_mask) == 0`) fallback. Under OS-initiated coordination,
/// platform entry layers are expected to track peer idle state and voted scopes in the OS and
/// walk this chain locally to pick the deepest state whose peers are all idle (cascading down
/// multi-level hierarchies such as system C4 -> cluster C3 -> per-CPU C2 without paying platform
/// denial round trips on normal non-last entries, and recording the calling CPU's widest
/// compatible domain vote even when entering a shallower state).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct IdleSelection {
    candidates: [u8; MAX_IDLE_SELECTION_CANDIDATES],
    len: u8,
}

impl IdleSelection {
    /// Constructs an [`IdleSelection`] from `1..=MAX_IDLE_SELECTION_CANDIDATES` non-zero
    /// `EnergyModel::idle_states` indices ordered deepest to shallowest.
    #[cfg(test)]
    fn from_candidates(slice: &[u8]) -> Option<Self> {
        if slice.is_empty() || slice.len() > MAX_IDLE_SELECTION_CANDIDATES || slice.contains(&0) {
            return None;
        }
        let mut candidates = [0u8; MAX_IDLE_SELECTION_CANDIDATES];
        candidates[..slice.len()].copy_from_slice(slice);
        Some(Self { candidates, len: slice.len() as u8 })
    }

    /// Returns the candidate `EnergyModel::idle_states` indices ordered deepest to shallowest.
    #[inline]
    pub fn candidates(&self) -> &[u8] {
        &self.candidates[..usize::from(self.len)]
    }

    /// Resolves every candidate index in `self` against `idle_states` into a self-contained,
    /// deepest-to-shallowest [`SelectedIdleStates`] chain of candidates, preserving 1:1 chain
    /// positions with [`Self::candidates`].
    ///
    /// Returns `None` if `self` is empty or if any candidate index is `0` or out of bounds of
    /// `idle_states`.
    pub fn resolve(&self, idle_states: &[IdlePowerState]) -> Option<SelectedIdleStates> {
        let candidates = self.candidates();
        if candidates.is_empty() {
            return None;
        }
        let mut states = [IdlePowerState::default(); MAX_IDLE_SELECTION_CANDIDATES];
        for (pos, &idx) in candidates.iter().enumerate() {
            if idx == 0 {
                return None;
            }
            let &state = idle_states.get(usize::from(idx))?;
            states[pos] = state;
        }
        Some(SelectedIdleStates { states, len: candidates.len() as u8 })
    }
}

/// Ordered deepest-to-shallowest chain of resolved deep [`IdlePowerState`] candidates snapshotted
/// from [`super::EnergyModel::idle_states`].
///
/// Constructing a `SelectedIdleStates` via [`IdleSelection::resolve`] binds each entry to the
/// chain position used by [`IdleAttemptOutcome::Entered::candidate_pos`], allowing callers to
/// release locks across sleep while preventing [`resolve_idle_wakeup`] callers from accidentally
/// passing the full `EnergyModel::idle_states()` slice.
#[derive(Copy, Clone, Debug)]
pub struct SelectedIdleStates {
    states: [IdlePowerState; MAX_IDLE_SELECTION_CANDIDATES],
    len: u8,
}

impl SelectedIdleStates {
    /// Returns the resolved deep idle candidates ordered deepest to shallowest (`len >= 1`).
    #[inline]
    pub fn as_slice(&self) -> &[IdlePowerState] {
        &self.states[..usize::from(self.len)]
    }

    /// Returns the deepest selected candidate (`self.as_slice()[0]`).
    #[inline]
    pub const fn primary(&self) -> &IdlePowerState {
        &self.states[0]
    }
}

/// Per-CPU exponentially weighted moving average (EWMA) predictor for non-timer early wakeups.
///
/// Tracks short idle periods terminated prior to the CPU's scheduled timer deadline (for example,
/// during cross-CPU IPI bursts) so the idle selector avoids entering deep power-gated states when
/// expected residency falls below `min_residency_ns`. Timer-bound wakeups act as right-censored
/// observations: short timers do not erase an active burst prediction, whereas sleeping past the
/// predicted interval without an early wakeup decays or clears the cap.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IdleWakeupPredictor {
    ewma_early_ns: zx_duration_mono_t,
    has_prediction: bool,
}

impl IdleWakeupPredictor {
    /// Creates a predictor with no active early-wakeup cap.
    #[inline]
    pub const fn new() -> Self {
        Self { ewma_early_ns: 0, has_prediction: false }
    }

    /// Clears any active early-wakeup prediction (for example, when a CPU goes offline).
    #[inline]
    pub fn reset(&mut self) {
        self.ewma_early_ns = 0;
        self.has_prediction = false;
    }

    /// Returns the expected idle duration in nanoseconds given `time_until_timer_ns` until the
    /// calling CPU's next timer deadline.
    #[inline]
    fn expected_sleep_ns(&self, time_until_timer_ns: zx_duration_mono_t) -> zx_duration_mono_t {
        let timer_ns = time_until_timer_ns.max(0);
        if self.has_prediction { timer_ns.min(self.ewma_early_ns) } else { timer_ns }
    }

    /// Updates the predictor after waking from an idle period that started with `planned_timer_ns`
    /// remaining until the next local timer, lasted `actual_sleep_ns`, and exited a state with
    /// worst-case `exit_latency_ns`.
    pub fn record_wakeup(
        &mut self,
        planned_timer_ns: zx_duration_mono_t,
        actual_sleep_ns: zx_duration_mono_t,
        exit_latency_ns: zx_duration_mono_t,
    ) {
        let sleep_ns = actual_sleep_ns.max(0);
        if sleep_ns >= MAX_TRACKED_EARLY_WAKEUP_NS {
            self.reset();
            return;
        }

        let timer_margin = exit_latency_ns.max(0).saturating_add(TIMER_WAKEUP_SLACK_NS);
        let woke_early = sleep_ns.saturating_add(timer_margin) < planned_timer_ns;

        if woke_early {
            if self.has_prediction {
                // Weight the latest observation at 3/4 so both sudden IPI bursts and sudden burst
                // endings adapt within one to two wakeups without floating-point or 128-bit math.
                // Both operands are `< MAX_TRACKED_EARLY_WAKEUP_NS`, so the sum fits in `i64`.
                self.ewma_early_ns = (self.ewma_early_ns + 3 * sleep_ns) / 4;
            } else {
                self.ewma_early_ns = sleep_ns;
                self.has_prediction = true;
            }
        } else if self.has_prediction && sleep_ns > self.ewma_early_ns {
            // The CPU slept all the way to its timer deadline past `ewma_early_ns` with no
            // intervening external wakeup. Clear the cap once a timer sleep lasts at least twice
            // the predicted burst interval; otherwise advance the floor to `sleep_ns`.
            if sleep_ns >= self.ewma_early_ns.saturating_mul(2) {
                self.reset();
            } else {
                self.ewma_early_ns = sleep_ns;
            }
        }
    }
}

#[inline]
fn cpu_bit_for(cpu_num: u32) -> u64 {
    if cpu_num < u64::BITS { 1u64 << cpu_num } else { 0 }
}

#[inline]
fn selectable_min_effective_sleep_ns(
    state: &IdlePowerState,
    cpu_bit: u64,
    timer_stop_support: TimerStopSupport,
) -> Option<zx_duration_mono_t> {
    if state.local_timer_stops() && timer_stop_support == TimerStopSupport::Unsupported {
        return None;
    }

    let scope_mask = state.scope_cpu_mask();
    if scope_mask != 0 && (cpu_bit & scope_mask) == 0 {
        return None;
    }

    state.min_effective_sleep_ns()
}

/// Normalizes `scope_cpu_mask` for multi-CPU coordination: per-CPU states should use `0`, and any
/// single-bit mask (`count_ones() <= 1`) involves only one CPU so it requires no peer coordination
/// (after CPU eligibility has been checked).
#[inline]
pub const fn coordination_scope_mask(scope_cpu_mask: u64) -> u64 {
    if scope_cpu_mask.count_ones() <= 1 { 0 } else { scope_cpu_mask }
}

/// Returns `true` when `prev_scope` is strictly narrower than `next_scope` (treating `0` as the
/// single calling CPU, strictly narrower than every multi-CPU domain mask).
///
/// Callers must pass normalized masks from [`coordination_scope_mask`].
#[inline]
const fn is_strictly_narrower_scope(prev_scope: u64, next_scope: u64) -> bool {
    if next_scope == 0 {
        return false;
    }
    prev_scope == 0 || (prev_scope != next_scope && (next_scope & prev_scope) == prev_scope)
}

/// Test-only unfiltered wrapper around [`has_selectable_idle_state_where`] accepting all interfaces.
#[cfg(test)]
fn has_selectable_idle_state(
    idle_states: &[IdlePowerState],
    cpu_num: u32,
    timer_stop_support: TimerStopSupport,
) -> bool {
    has_selectable_idle_state_where(idle_states, cpu_num, timer_stop_support, |_| true)
}

/// Returns `true` when `idle_states` contains at least one deep idle state beyond baseline shallow
/// idle (`index 0`, enforced as a `ClockGated` architectural idle entry by
/// [`super::EnergyModel::create_from_config`]) that `cpu_num` can enter under `timer_stop_support`
/// and satisfies `is_supported` (for example, filtering to control interfaces supported by the
/// active platform and excluding states disabled by firmware or hardware debug state).
///
/// Callers can check this before querying the timer queue when a domain has only shallow idle or
/// when no `LOCAL_TIMER_STOPS` wakeup timer is available.
pub fn has_selectable_idle_state_where(
    idle_states: &[IdlePowerState],
    cpu_num: u32,
    timer_stop_support: TimerStopSupport,
    mut is_supported: impl FnMut(&IdlePowerState) -> bool,
) -> bool {
    debug_assert!(idle_states.len() <= MAX_IDLE_STATES);
    if idle_states.len() <= 1 {
        return false;
    }
    debug_assert!(matches!(idle_states[0].power_model(), IdlePowerModel::ClockGated));
    let cpu_bit = cpu_bit_for(cpu_num);
    for state in idle_states.iter().take(MAX_IDLE_STATES).skip(1) {
        if selectable_min_effective_sleep_ns(state, cpu_bit, timer_stop_support).is_some()
            && is_supported(state)
        {
            return true;
        }
    }
    false
}

/// Test-only unfiltered wrapper around [`select_idle_state_where`] accepting all interfaces.
#[cfg(test)]
fn select_idle_state(
    idle_states: &[IdlePowerState],
    cpu_num: u32,
    timer_stop_support: TimerStopSupport,
    time_until_timer_ns: zx_duration_mono_t,
    predictor: &IdleWakeupPredictor,
) -> Option<IdleSelection> {
    select_idle_state_where(
        idle_states,
        cpu_num,
        timer_stop_support,
        time_until_timer_ns,
        predictor,
        |_| true,
    )
}

/// Selects an ordered deepest-to-shallowest candidate chain of eligible deep idle states from
/// `idle_states` (ordered shallowest to deepest, with index `0` enforced by
/// [`super::EnergyModel::create_from_config`] to be baseline shallow `ClockGated` idle), filtering
/// each structurally eligible candidate through `is_supported` before comparing against
/// `expected_sleep_ns`, or returns `None` when the CPU should remain in baseline shallow idle
/// (`index 0`).
///
/// Checking `is_supported` ahead of the residency threshold lets callers observe when an
/// otherwise-eligible state has been disabled by the platform even during a short idle interval.
/// Per-CPU states should set `scope_cpu_mask == 0` (single-bit masks are still filtered for CPU
/// eligibility and treated as per-CPU coordination scope).
///
/// Multi-CPU domain candidates are bounded here by the calling CPU's own expected sleep (derived
/// from `time_until_timer_ns` and `predictor`) rather than pruned against peers' current remaining
/// timers upfront, so a long-sleeping CPU still publishes its compatible domain vote across its
/// sleep even if a peer is near waking and will soon re-enter a long sleep. Platform entry layers
/// that coordinate domain entry are expected to gate immediate last-core domain entry against live
/// peer remaining deadlines using [`IdlePowerState::min_effective_sleep_ns`], cascading the
/// immediate idle entry call to a shallower candidate while preserving the wider domain vote.
// TODO(https://fxbug.dev/578188233): Accept an explicit per-CPU wake-latency tolerance constraint
// (for example, from scheduler QoS or imminent deadline-thread headroom) to bound
// `exit_latency_ns` independently of `time_until_timer_ns`.
pub fn select_idle_state_where(
    idle_states: &[IdlePowerState],
    cpu_num: u32,
    timer_stop_support: TimerStopSupport,
    time_until_timer_ns: zx_duration_mono_t,
    predictor: &IdleWakeupPredictor,
    mut is_supported: impl FnMut(&IdlePowerState) -> bool,
) -> Option<IdleSelection> {
    debug_assert!(idle_states.len() <= MAX_IDLE_STATES);
    if idle_states.len() <= 1 || time_until_timer_ns <= 0 {
        return None;
    }
    debug_assert!(matches!(idle_states[0].power_model(), IdlePowerModel::ClockGated));

    let expected_sleep_ns = predictor.expected_sleep_ns(time_until_timer_ns);
    if expected_sleep_ns <= 0 {
        return None;
    }

    let cpu_bit = cpu_bit_for(cpu_num);

    // Maintain a monotonic shallowest-to-deepest stack of strictly-widening scopes, storing
    // `(state_index, normalized_scope_mask, power_gated_residual_nw)`, so every deeper state
    // replaces shallower states of equal or non-subset scope (e.g. a deeper per-CPU state
    // supersedes shallower per-CPU and domain states, while `[C2 (0), C3 (cluster), C4 (0xff)]`
    // is preserved for multi-tier OSI cascading).
    let mut stack = [(0u8, 0u64, None::<u64>); MAX_IDLE_SELECTION_CANDIDATES];
    let mut len = 0usize;

    for (idx, state) in idle_states.iter().enumerate().take(MAX_IDLE_STATES).skip(1) {
        let idx_u8 = idx as u8;

        let Some(min_sleep_ns) =
            selectable_min_effective_sleep_ns(state, cpu_bit, timer_stop_support)
        else {
            continue;
        };
        if !is_supported(state) {
            continue;
        }
        if expected_sleep_ns < min_sleep_ns {
            continue;
        }

        let scope_mask = coordination_scope_mask(state.scope_cpu_mask());
        let residual_nw = match state.power_model() {
            IdlePowerModel::PowerGated { residual_power_nw } => Some(residual_power_nw),
            IdlePowerModel::ClockGated => None,
        };

        // Skip misconfigured deeper `PowerGated` states whose residual power is strictly higher
        // than an already-eligible shallower `PowerGated` candidate of the same normalized
        // coordination scope. Residual power is intentionally not compared across different scopes
        // so core-only `0 nW` per-CPU states do not suppress characterized cluster or system
        // states (and a wider deeper state is kept even if its `residual_power_nw` exceeds a
        // characterized narrower candidate's), while equal `residual_power_nw` tiers still compose.
        if let Some(nw) = residual_nw
            && stack[..len].iter().any(|&(_, prev_scope, prev_nw)| {
                prev_scope == scope_mask && prev_nw.is_some_and(|best| nw > best)
            })
        {
            continue;
        }

        // TODO(https://fxbug.dev/578188233): If a platform defines a per-CPU state with a larger
        // `min_residency_ns` than a lower-power cluster state (e.g., `S1(0, 100 uW) ->
        // S2(cluster, 50 uW) -> S3(0, 80 uW)`), popping here drops `S2` even though `[S2, S3]`
        // still strictly narrows (cluster -> per-CPU). Revisit if a platform needs that ordering.
        while len > 0 && !is_strictly_narrower_scope(stack[len - 1].1, scope_mask) {
            len -= 1;
        }

        if len == MAX_IDLE_SELECTION_CANDIDATES {
            // Preserve the per-CPU fallback (`stack[0]`) and narrower, more-reachable domain
            // levels by evicting the second-widest entry (`stack[len - 1]`, directly below the
            // incoming widest state).
            len -= 1;
        }

        stack[len] = (idx_u8, scope_mask, residual_nw);
        len += 1;
    }

    if len == 0 {
        return None;
    }

    // Reverse into deepest-to-shallowest order so `candidates[0]` is the primary state.
    let mut candidates = [0u8; MAX_IDLE_SELECTION_CANDIDATES];
    for i in 0..len {
        candidates[i] = stack[len - 1 - i].0;
    }
    Some(IdleSelection { candidates, len: len as u8 })
}

/// Platform outcome of a deep-idle attempt passed to [`resolve_idle_wakeup`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IdleAttemptOutcome {
    /// Platform idle entry succeeded for the candidate at `candidate_pos` in the submitted
    /// deepest-to-shallowest candidate chain.
    ///
    /// - For a multi-CPU domain state (`scope_cpu_mask.count_ones() > 1`), `domain_last_cpu`
    ///   indicates whether all online peer CPUs in that domain were already idle at entry. Under
    ///   OS-initiated coordination this is `true` for every successful domain entry. Under
    ///   platform-coordinated mode, idle entry succeeds for both non-last and last cores, so the
    ///   platform layer infers `domain_last_cpu` heuristically by sampling peer idle state
    ///   immediately before entry (which can race with peers entering or waking concurrently).
    ///   When `domain_last_cpu` is `true`, [`resolve_idle_wakeup`] charges the domain state across
    ///   the calling core's full sleep duration as an approximation even if a peer wakes earlier
    ///   and exits the domain before this core wakes.
    /// - `denied_by_platform` is `true` when the platform or firmware rejected a deeper candidate
    ///   before succeeding on `candidate_pos`. Platform entry layers are expected to pre-filter
    ///   OS-initiated domain candidates using OS-tracked peer idle state so `denied_by_platform`
    ///   fires only on concurrent entry/wakeup races or misconfigured state IDs rather than on
    ///   normal non-last core entries.
    Entered { candidate_pos: u8, domain_last_cpu: bool, denied_by_platform: bool },
    /// No deep idle state was entered; the CPU fell back to baseline shallow architectural idle,
    /// with `denied_by_platform == true` only when the platform or firmware denied entry.
    ShallowFallback { denied_by_platform: bool },
}

/// Energy-accounting, predictor, and diagnostic counter actions derived from an
/// [`IdleAttemptOutcome`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct IdleWakeupResolution {
    /// Deep `EnergyModel::idle_states` index whose steady-state idle power applies to the sleep
    /// interval, or `None` when the sleep remains in baseline shallow idle (`index 0`).
    pub entered_state_index: Option<u8>,
    /// Timer deadline horizon passed to [`IdleWakeupPredictor::record_wakeup`]
    /// (`non_ignored_remaining_ns` when a deep idle state executed, or `all_timers_remaining_ns`
    /// when baseline shallow idle ran).
    pub planned_timer_ns: zx_duration_mono_t,
    /// Worst-case exit latency of the state that executed (`0` for baseline shallow idle).
    pub exit_latency_ns: zx_duration_mono_t,
    /// Whether this transition completed a per-CPU deep idle entry.
    pub count_cpu_entry: bool,
    /// Whether this transition completed a coordinated multi-CPU domain deep idle entry.
    pub count_domain_entry: bool,
    /// Whether the platform or firmware denied at least one requested deep idle state, forcing a
    /// shallower candidate (domain or per-CPU) or baseline architectural idle.
    pub count_denied_fallback: bool,
}

/// Maps a platform [`IdleAttemptOutcome`] and its submitted deepest-to-shallowest
/// [`SelectedIdleStates`] chain to the state index for deep-idle energy accounting, the timer
/// horizon and exit latency for [`IdleWakeupPredictor::record_wakeup`], and diagnostic counter
/// increments.
pub fn resolve_idle_wakeup(
    outcome: IdleAttemptOutcome,
    selected: &SelectedIdleStates,
    non_ignored_remaining_ns: zx_duration_mono_t,
    all_timers_remaining_ns: zx_duration_mono_t,
) -> IdleWakeupResolution {
    let candidates = selected.as_slice();
    match outcome {
        IdleAttemptOutcome::Entered { candidate_pos, domain_last_cpu, denied_by_platform } => {
            let pos = usize::from(candidate_pos);
            let Some(entered) = candidates.get(pos) else {
                return IdleWakeupResolution {
                    entered_state_index: None,
                    planned_timer_ns: non_ignored_remaining_ns,
                    exit_latency_ns: 0,
                    count_cpu_entry: false,
                    count_domain_entry: false,
                    count_denied_fallback: denied_by_platform,
                };
            };

            if coordination_scope_mask(entered.scope_cpu_mask()) == 0 {
                IdleWakeupResolution {
                    entered_state_index: Some(entered.state_index()),
                    planned_timer_ns: non_ignored_remaining_ns,
                    exit_latency_ns: entered.exit_latency_ns(),
                    count_cpu_entry: true,
                    count_domain_entry: false,
                    count_denied_fallback: denied_by_platform,
                }
            } else if domain_last_cpu {
                IdleWakeupResolution {
                    entered_state_index: Some(entered.state_index()),
                    planned_timer_ns: non_ignored_remaining_ns,
                    exit_latency_ns: entered.exit_latency_ns(),
                    count_cpu_entry: false,
                    count_domain_entry: true,
                    count_denied_fallback: denied_by_platform,
                }
            } else {
                // Under platform-coordinated mode, earlier cores pass a domain vote that the
                // platform holds in the per-CPU state until the last core arrives. Charge the
                // deepest per-CPU fallback in `candidates[pos + 1..]` (or baseline shallow idle if
                // none exists) rather than crediting every core with a cluster/system entry.
                let cpu_fallback = candidates[pos + 1..]
                    .iter()
                    .find(|state| coordination_scope_mask(state.scope_cpu_mask()) == 0);
                IdleWakeupResolution {
                    entered_state_index: cpu_fallback.map(IdlePowerState::state_index),
                    planned_timer_ns: non_ignored_remaining_ns,
                    exit_latency_ns: cpu_fallback.map_or(0, IdlePowerState::exit_latency_ns),
                    count_cpu_entry: cpu_fallback.is_some(),
                    count_domain_entry: false,
                    count_denied_fallback: denied_by_platform,
                }
            }
        }
        IdleAttemptOutcome::ShallowFallback { denied_by_platform } => IdleWakeupResolution {
            entered_state_index: None,
            planned_timer_ns: all_timers_remaining_ns,
            exit_latency_ns: 0,
            count_cpu_entry: false,
            count_domain_entry: false,
            count_denied_fallback: denied_by_platform,
        },
    }
}

/// Returns the portion of `total_idle_ns` attributable to baseline shallow idle (`index 0`) after
/// subtracting `deep_idle_ns` already charged to a deep idle state, clamped to a non-negative
/// duration.
#[inline]
pub const fn shallow_idle_duration_ns(
    total_idle_ns: zx_duration_mono_t,
    deep_idle_ns: zx_duration_mono_t,
) -> zx_duration_mono_t {
    if total_idle_ns <= 0 {
        return 0;
    }
    let deep = if deep_idle_ns > 0 { deep_idle_ns } else { 0 };
    let remaining = total_idle_ns.saturating_sub(deep);
    if remaining > 0 { remaining } else { 0 }
}

/// Computes idle energy consumption in nanojoules (`P_idle_nw * dt_s`) over `duration_ns`.
///
/// Splits whole and sub-second intervals and decomposes `power_nw` into whole watts (`power_nw /
/// 1e9`) and sub-watt remainder (`power_nw % 1e9`) so `power_rem_nw * subsec_ns < 1e18` never
/// overflows `u64`. This evaluates `floor(power_nw * duration_ns / 1e9)` (saturating at
/// `u64::MAX`) with exact 64-bit integer arithmetic across all power and duration ranges, without
/// fixed-point truncation or 128-bit division.
#[inline]
pub const fn compute_idle_energy_nj(power_nw: u64, duration_ns: zx_duration_mono_t) -> u64 {
    if power_nw == 0 || duration_ns <= 0 {
        return 0;
    }
    const NSEC_PER_SEC: u64 = 1_000_000_000;

    let duration = duration_ns as u64;
    let whole_secs = duration / NSEC_PER_SEC;
    let subsec_ns = duration % NSEC_PER_SEC;
    let power_w = power_nw / NSEC_PER_SEC;
    let power_rem_nw = power_nw % NSEC_PER_SEC;
    let subsec_nj =
        power_w.saturating_mul(subsec_ns).saturating_add((power_rem_nw * subsec_ns) / NSEC_PER_SEC);
    power_nw.saturating_mul(whole_secs).saturating_add(subsec_nj)
}

#[cfg(test)]
mod tests {
    use zx_types::{ZX_TIME_INFINITE, zx_duration_mono_t};

    use super::{
        IdleAttemptOutcome, IdleSelection, IdleWakeupPredictor, IdleWakeupResolution,
        MAX_IDLE_SELECTION_CANDIDATES, SelectedIdleStates, TimerStopSupport,
        compute_idle_energy_nj, coordination_scope_mask, has_selectable_idle_state,
        has_selectable_idle_state_where, resolve_idle_wakeup, select_idle_state,
        select_idle_state_where, shallow_idle_duration_ns,
    };
    use crate::energy_model::{
        ActivePowerLevelConfig, EnergyModel, IdlePowerModel, IdlePowerState, IdlePowerStateConfig,
        IdleStateFlags, PowerDomainConfig,
    };
    use crate::power_level_controller::ControlInterface;

    const BOOT_CPU: u32 = 0;
    const ALWAYS_ON: TimerStopSupport = TimerStopSupport::AlwaysOnWakeupTimer;

    fn selection(candidates: &[u8]) -> Option<IdleSelection> {
        Some(IdleSelection::from_candidates(candidates).expect("non-empty non-zero candidates"))
    }

    fn resolved_selection(idle_states: &[IdlePowerState], candidates: &[u8]) -> SelectedIdleStates {
        IdleSelection::from_candidates(candidates)
            .expect("non-empty non-zero candidates")
            .resolve(idle_states)
            .expect("candidates resolve to PSCI states")
    }

    fn build_model(idle_states: &[IdlePowerStateConfig<'_>], cpu_mask: u64) -> EnergyModel {
        let active_levels = [ActivePowerLevelConfig {
            options: 0,
            processing_rate: 1_000,
            frequency_khz: 0,
            active_power_nw: 100_000_000,
            static_power_nw: 10_000_000,
            control_interface: ControlInterface::CpuDriver,
            control_argument: 0,
            diagnostic_name: "opp0",
        }];
        EnergyModel::create_from_config(
            &PowerDomainConfig {
                domain_id: 0,
                cpu_mask,
                active_levels: &active_levels,
                idle_states,
                active_transitions: &[],
            },
            1_000,
        )
        .expect("valid energy model")
    }

    fn sample_cluster_idle_configs(cluster_mask: u64) -> [IdlePowerStateConfig<'static>; 4] {
        [
            IdlePowerStateConfig::ARM_WFI,
            // Index 1: Per-core C2.
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 150_000,
                exit_latency_ns: 250_000,
                min_residency_ns: 2_500_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4000_0003,
                diagnostic_name: "PSCI_CPU",
            },
            // Index 2: Cluster C3.
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 350_000,
                exit_latency_ns: 650_000,
                min_residency_ns: 4_000_000,
                scope_cpu_mask: cluster_mask,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4001_0033,
                diagnostic_name: "PSCI_DOMAIN",
            },
            // Index 3: System C4 (includes all CPUs `0xff`, including boot CPU 0).
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 800_000,
                exit_latency_ns: 1_500_000,
                min_residency_ns: 10_000_000,
                scope_cpu_mask: 0xff,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4002_0333,
                diagnostic_name: "PSCI_SYSTEM",
            },
        ]
    }

    #[test]
    fn empty_and_wfi_only_models_select_baseline_idle() {
        let predictor = IdleWakeupPredictor::new();
        let empty_model = build_model(&[], 0x1c);
        assert!(!has_selectable_idle_state(empty_model.idle_states(), 2, ALWAYS_ON));
        assert_eq!(
            select_idle_state(
                empty_model.idle_states(),
                2,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor
            ),
            None
        );

        let wfi_only = build_model(&[IdlePowerStateConfig::ARM_WFI], 0x1c);
        assert!(!has_selectable_idle_state(wfi_only.idle_states(), 2, ALWAYS_ON));
        assert_eq!(
            select_idle_state(wfi_only.idle_states(), 2, ALWAYS_ON, ZX_TIME_INFINITE, &predictor),
            None
        );

        assert_eq!(IdleSelection::from_candidates(&[]), None);
        assert_eq!(IdleSelection::from_candidates(&[0]), None);
        assert_eq!(IdleSelection::from_candidates(&[1, 2, 3, 4, 5]), None);
        let sel = IdleSelection::from_candidates(&[3, 2, 1]).unwrap();
        assert_eq!(sel.candidates(), &[3, 2, 1]);
    }

    #[test]
    fn overflowing_latency_state_is_unselectable() {
        let predictor = IdleWakeupPredictor::new();
        // A PSCI state whose `entry_latency_ns + exit_latency_ns + 1` overflows
        // `zx_duration_mono_t` is rejected consistently by both `has_selectable_idle_state` and
        // `select_idle_state`.
        let overflow_latency_model = build_model(
            &[
                IdlePowerStateConfig::ARM_WFI,
                IdlePowerStateConfig {
                    power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                    entry_latency_ns: ZX_TIME_INFINITE,
                    exit_latency_ns: 0,
                    min_residency_ns: 1_000_000,
                    scope_cpu_mask: 0,
                    flags: IdleStateFlags::empty(),
                    control_interface: ControlInterface::ArmPsci,
                    control_argument: 0x4000_0001,
                    diagnostic_name: "overflow-lat",
                },
            ],
            0x1c,
        );
        assert!(!has_selectable_idle_state(overflow_latency_model.idle_states(), 2, ALWAYS_ON));
        assert_eq!(
            select_idle_state(
                overflow_latency_model.idle_states(),
                2,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            None
        );
    }

    #[test]
    fn residency_and_latency_boundaries_table_driven() {
        struct Case {
            name: &'static str,
            cpu_num: u32,
            timer_stop_support: TimerStopSupport,
            timer_ns: zx_duration_mono_t,
            expected: Option<IdleSelection>,
        }

        // Cluster `0x1c` (CPUs 2..=4):
        // - Index 1 (C2): entry+exit = 400_000 ns, min_residency = 2_500_000 ns, mask = 0.
        // - Index 2 (C3): entry+exit = 1_000_000 ns, min_residency = 4_000_000 ns, mask = 0x1c.
        // - Index 3 (System C4): min_residency = 10_000_000 ns, mask = 0xff.
        let configs = sample_cluster_idle_configs(0x1c);
        let model = build_model(&configs, 0x1c);
        let predictor = IdleWakeupPredictor::new();

        let cases = [
            Case {
                name: "zero timer stays in WFI",
                cpu_num: 2,
                timer_stop_support: ALWAYS_ON,
                timer_ns: 0,
                expected: None,
            },
            Case {
                name: "negative timer stays in WFI",
                cpu_num: 2,
                timer_stop_support: ALWAYS_ON,
                timer_ns: -500,
                expected: None,
            },
            Case {
                name: "1 ns below C2 min_residency stays in WFI",
                cpu_num: 2,
                timer_stop_support: ALWAYS_ON,
                timer_ns: 2_499_999,
                expected: None,
            },
            Case {
                name: "exact C2 min_residency selects C2 alone",
                cpu_num: 2,
                timer_stop_support: ALWAYS_ON,
                timer_ns: 2_500_000,
                expected: selection(&[1]),
            },
            Case {
                name: "1 ns below C3 min_residency selects C2",
                cpu_num: 2,
                timer_stop_support: ALWAYS_ON,
                timer_ns: 3_999_999,
                expected: selection(&[1]),
            },
            Case {
                name: "exact C3 min_residency selects C3 -> C2",
                cpu_num: 2,
                timer_stop_support: ALWAYS_ON,
                timer_ns: 4_000_000,
                expected: selection(&[2, 1]),
            },
            Case {
                name: "1 ns below C4 min_residency selects C3 -> C2",
                cpu_num: 2,
                timer_stop_support: ALWAYS_ON,
                timer_ns: 9_999_999,
                expected: selection(&[2, 1]),
            },
            Case {
                name: "exact C4 min_residency builds full 3-tier C4 -> C3 -> C2 chain",
                cpu_num: 2,
                timer_stop_support: ALWAYS_ON,
                timer_ns: 10_000_000,
                expected: selection(&[3, 2, 1]),
            },
            Case {
                name: "infinite timer builds full 3-tier C4 -> C3 -> C2 chain",
                cpu_num: 4,
                timer_stop_support: ALWAYS_ON,
                timer_ns: ZX_TIME_INFINITE,
                expected: selection(&[3, 2, 1]),
            },
            Case {
                name: "CPU outside cluster mask 0x1c skips C3 and builds C4 -> C2",
                cpu_num: 5,
                timer_stop_support: ALWAYS_ON,
                timer_ns: ZX_TIME_INFINITE,
                expected: selection(&[3, 1]),
            },
            Case {
                name: "boot CPU 0 outside 0x1c builds C4 -> C2 under AlwaysOnWakeupTimer",
                cpu_num: BOOT_CPU,
                timer_stop_support: ALWAYS_ON,
                timer_ns: ZX_TIME_INFINITE,
                expected: selection(&[3, 1]),
            },
            Case {
                name: "cpu_num >= 64 skips domain states via cpu_bit guard and selects per-CPU C2",
                cpu_num: 64,
                timer_stop_support: ALWAYS_ON,
                timer_ns: ZX_TIME_INFINITE,
                expected: selection(&[1]),
            },
            Case {
                name: "Unsupported timer-stop mode skips all LOCAL_TIMER_STOPS states",
                cpu_num: 2,
                timer_stop_support: TimerStopSupport::Unsupported,
                timer_ns: ZX_TIME_INFINITE,
                expected: None,
            },
        ];

        for case in cases {
            let actual = select_idle_state(
                model.idle_states(),
                case.cpu_num,
                case.timer_stop_support,
                case.timer_ns,
                &predictor,
            );
            assert_eq!(actual, case.expected, "failed case: {}", case.name);
        }
    }

    #[test]
    fn eligibility_filters_and_missing_fallback_table_driven() {
        // Sorted indices after `EnergyModel::create_from_config` orders by `min_residency_ns`:
        // - Index 0: `ARM_WFI` (`0` ns).
        // - Index 1: `NON_PSCI` (`RiscvSbi` with a 64-bit `control_argument`, `3_000_000` ns).
        // - Index 2: `INVALID_U64_PSCI` (out-of-`u32` `ArmPsci` argument, `3_000_000` ns).
        // - Index 3: `PSCI_CPU_HIGH_LAT` (per-CPU, `min_residency_ns = 3_500_000`, round-trip
        //   transition latency `4_600_000` ns).
        // - Index 4: `PSCI_CLUSTER_4MS` (cluster `0x1c`, `min_residency_ns = 4_000_000`,
        //   round-trip transition latency `1_000_000` ns).
        let configs = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 100_000,
                exit_latency_ns: 100_000,
                min_residency_ns: 3_000_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::RiscvSbi,
                control_argument: u64::from(u32::MAX) + 7,
                diagnostic_name: "NON_PSCI",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 100_000,
                exit_latency_ns: 100_000,
                min_residency_ns: 3_000_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: u64::from(u32::MAX) + 1,
                diagnostic_name: "INVALID_U64_PSCI",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 2_000_000,
                exit_latency_ns: 2_600_000,
                min_residency_ns: 3_500_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4000_0003,
                diagnostic_name: "PSCI_CPU_HIGH_LAT",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 350_000,
                exit_latency_ns: 650_000,
                min_residency_ns: 4_000_000,
                scope_cpu_mask: 0x1c,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4001_0033,
                diagnostic_name: "PSCI_CLUSTER_4MS",
            },
        ];
        let model = build_model(&configs, 0x1c);
        let predictor = IdleWakeupPredictor::new();
        let is_arm_psci_u32 = |state: &IdlePowerState| {
            state.control() == ControlInterface::ArmPsci
                && u32::try_from(state.control_argument()).is_ok()
        };

        // Without a platform filter, arch-neutral selection accepts non-PSCI interfaces with full
        // 64-bit control arguments.
        let non_psci_only = build_model(&configs[..2], 0x1c);
        assert!(has_selectable_idle_state(non_psci_only.idle_states(), 2, ALWAYS_ON));
        assert_eq!(
            select_idle_state(non_psci_only.idle_states(), 2, ALWAYS_ON, 3_500_000, &predictor),
            selection(&[1])
        );

        // Under an ARM PSCI platform predicate at 3.5 ms, both `NON_PSCI` and `INVALID_U64_PSCI`
        // are filtered out and `PSCI_CPU_HIGH_LAT` exceeds round-trip latency, keeping baseline
        // shallow idle.
        assert_eq!(
            select_idle_state_where(
                model.idle_states(),
                2,
                ALWAYS_ON,
                3_500_000,
                &predictor,
                is_arm_psci_u32,
            ),
            None
        );

        // At 4.5 ms and at the exact 4.6 ms round-trip latency boundary (`expected_sleep_ns <=
        // transition_latency_ns`), cluster state (index 4) is eligible while per-CPU state
        // (index 3) is still gated by round-trip latency, producing `[4]` with no per-CPU fallback.
        assert_eq!(
            select_idle_state_where(
                model.idle_states(),
                2,
                ALWAYS_ON,
                4_500_000,
                &predictor,
                is_arm_psci_u32,
            ),
            selection(&[4])
        );
        assert_eq!(
            select_idle_state_where(
                model.idle_states(),
                2,
                ALWAYS_ON,
                4_600_000,
                &predictor,
                is_arm_psci_u32,
            ),
            selection(&[4])
        );

        // At 4.600_001 ms (and 6 ms), both per-CPU (index 3) and cluster (index 4) are eligible.
        assert_eq!(
            select_idle_state_where(
                model.idle_states(),
                2,
                ALWAYS_ON,
                4_600_001,
                &predictor,
                is_arm_psci_u32,
            ),
            selection(&[4, 3])
        );
        assert_eq!(
            select_idle_state_where(
                model.idle_states(),
                2,
                ALWAYS_ON,
                6_000_000,
                &predictor,
                is_arm_psci_u32,
            ),
            selection(&[4, 3])
        );

        // A model whose non-zero states fail the platform predicate is not selectable under it.
        let filtered_only = build_model(&configs[..3], 0x1c);
        assert!(!has_selectable_idle_state_where(
            filtered_only.idle_states(),
            2,
            ALWAYS_ON,
            is_arm_psci_u32,
        ));

        // A predictor with `expected_sleep_ns == 0` forces baseline shallow idle even with a
        // positive timer.
        let mut zero_predictor = IdleWakeupPredictor::new();
        zero_predictor.record_wakeup(20_000_000, 0, 0);
        assert_eq!(zero_predictor.expected_sleep_ns(20_000_000), 0);
        assert_eq!(
            select_idle_state(model.idle_states(), 2, ALWAYS_ON, 20_000_000, &zero_predictor),
            None
        );
    }

    #[test]
    fn timer_stop_support_and_scope_chain_deduplication() {
        // Cluster 0 (`0x03`, CPUs 0 and 1): under `AlwaysOnWakeupTimer`, both CPU 0 and CPU 1
        // build the full 3-tier chain `[C4 (0xff), Cluster 0 C3 (0x03), C2 (0)]`. Under
        // `Unsupported`, all `LOCAL_TIMER_STOPS` states are skipped.
        let cluster0_configs = sample_cluster_idle_configs(0x03);
        let cluster0_model = build_model(&cluster0_configs, 0x03);
        let predictor = IdleWakeupPredictor::new();

        assert!(has_selectable_idle_state(cluster0_model.idle_states(), BOOT_CPU, ALWAYS_ON));
        assert!(has_selectable_idle_state(cluster0_model.idle_states(), 1, ALWAYS_ON));
        assert!(!has_selectable_idle_state(
            cluster0_model.idle_states(),
            BOOT_CPU,
            TimerStopSupport::Unsupported,
        ));
        assert_eq!(
            select_idle_state(
                cluster0_model.idle_states(),
                BOOT_CPU,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[3, 2, 1])
        );
        assert_eq!(
            select_idle_state(
                cluster0_model.idle_states(),
                1,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[3, 2, 1])
        );

        // Verify a state that does NOT stop the local timer remains eligible even under
        // `TimerStopSupport::Unsupported`, and check strict `expected_sleep_ns > entry + exit`.
        let retention_configs = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 500_000 },
                entry_latency_ns: 40_000,
                exit_latency_ns: 60_000,
                min_residency_ns: 100_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0000_0002,
                diagnostic_name: "PSCI_RETENTION",
            },
        ];
        let retention_model = build_model(&retention_configs, 0x03);
        assert!(has_selectable_idle_state(
            retention_model.idle_states(),
            BOOT_CPU,
            TimerStopSupport::Unsupported,
        ));
        assert_eq!(
            select_idle_state(
                retention_model.idle_states(),
                BOOT_CPU,
                TimerStopSupport::Unsupported,
                100_000,
                &predictor,
            ),
            None,
            "sleep equal to entry + exit latency yields zero residency and must stay in WFI"
        );
        assert_eq!(
            select_idle_state(
                retention_model.idle_states(),
                BOOT_CPU,
                TimerStopSupport::Unsupported,
                100_001,
                &predictor,
            ),
            selection(&[1])
        );

        // Duplicate scopes at multiple depths keep only the deepest eligible state per scope:
        // `[C1(0), C2(0), C3_ret(0x1c), C3(0x1c), C4(0xff)]` -> `[C4(5), C3(4), C2(2)]`.
        let multi_scope_configs = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 2_000_000 },
                entry_latency_ns: 20_000,
                exit_latency_ns: 30_000,
                min_residency_ns: 200_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0000_0001,
                diagnostic_name: "PSCI_C1",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 500_000 },
                entry_latency_ns: 150_000,
                exit_latency_ns: 250_000,
                min_residency_ns: 2_500_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4000_0002,
                diagnostic_name: "PSCI_C2",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 300_000 },
                entry_latency_ns: 250_000,
                exit_latency_ns: 350_000,
                min_residency_ns: 3_000_000,
                scope_cpu_mask: 0x1c,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0100_0003,
                diagnostic_name: "PSCI_C3_RET",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 100_000 },
                entry_latency_ns: 450_000,
                exit_latency_ns: 650_000,
                min_residency_ns: 4_000_000,
                scope_cpu_mask: 0x1c,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4100_0003,
                diagnostic_name: "PSCI_C3",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 800_000,
                exit_latency_ns: 1_500_000,
                min_residency_ns: 10_000_000,
                scope_cpu_mask: 0xff,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4002_0333,
                diagnostic_name: "PSCI_C4",
            },
        ];
        let multi_scope_model = build_model(&multi_scope_configs, 0x1c);
        assert_eq!(
            select_idle_state(
                multi_scope_model.idle_states(),
                2,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[5, 4, 2])
        );

        // A deeper per-CPU state supersedes any shallower domain state because it requires no
        // peer coordination.
        let deeper_cpu_configs = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 500_000 },
                entry_latency_ns: 100_000,
                exit_latency_ns: 100_000,
                min_residency_ns: 1_000_000,
                scope_cpu_mask: 0x1c,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x0100_0001,
                diagnostic_name: "PSCI_CL_SHALLOW",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 100_000 },
                entry_latency_ns: 200_000,
                exit_latency_ns: 200_000,
                min_residency_ns: 2_000_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4000_0002,
                diagnostic_name: "PSCI_CPU_DEEP",
            },
        ];
        let deeper_cpu_model = build_model(&deeper_cpu_configs, 0x1c);
        assert_eq!(
            select_idle_state(
                deeper_cpu_model.idle_states(),
                2,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[2])
        );

        // Five strictly nested scopes (`0`, `0x03`, `0x0f`, `0xff`, `0xffff`) cap at
        // `MAX_IDLE_SELECTION_CANDIDATES` (4) by evicting the second-widest entry (`4`),
        // preserving the deepest primary (`5`), narrower reachable domains (`3`, `2`), and the
        // per-CPU fallback (`1`).
        let five_level_configs = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 400_000 },
                entry_latency_ns: 10_000,
                exit_latency_ns: 10_000,
                min_residency_ns: 1_000_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 1,
                diagnostic_name: "L1",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 300_000 },
                entry_latency_ns: 20_000,
                exit_latency_ns: 20_000,
                min_residency_ns: 2_000_000,
                scope_cpu_mask: 0x03,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 2,
                diagnostic_name: "L2",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 200_000 },
                entry_latency_ns: 30_000,
                exit_latency_ns: 30_000,
                min_residency_ns: 3_000_000,
                scope_cpu_mask: 0x0f,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 3,
                diagnostic_name: "L3",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 100_000 },
                entry_latency_ns: 40_000,
                exit_latency_ns: 40_000,
                min_residency_ns: 4_000_000,
                scope_cpu_mask: 0xff,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 4,
                diagnostic_name: "L4",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 50_000,
                exit_latency_ns: 50_000,
                min_residency_ns: 5_000_000,
                scope_cpu_mask: 0xffff,
                flags: IdleStateFlags::LOCAL_TIMER_STOPS,
                control_interface: ControlInterface::ArmPsci,
                control_argument: 5,
                diagnostic_name: "L5",
            },
        ];
        let five_level_model = build_model(&five_level_configs, 0x03);
        let capped = select_idle_state(
            five_level_model.idle_states(),
            0,
            ALWAYS_ON,
            ZX_TIME_INFINITE,
            &predictor,
        );
        assert_eq!(MAX_IDLE_SELECTION_CANDIDATES, 4);
        assert_eq!(capped, selection(&[5, 3, 2, 1]));

        // Five strictly nested domain-only scopes (no per-CPU fallback) also evict the
        // second-widest entry (`4`), keeping the narrowest cluster domain (`1`) reachable.
        let mut five_domain_configs = five_level_configs;
        five_domain_configs[1].scope_cpu_mask = 0x03;
        five_domain_configs[2].scope_cpu_mask = 0x0f;
        five_domain_configs[3].scope_cpu_mask = 0x3f;
        five_domain_configs[4].scope_cpu_mask = 0xff;
        five_domain_configs[5].scope_cpu_mask = 0xffff;
        let five_domain_model = build_model(&five_domain_configs, 0x03);
        assert_eq!(
            select_idle_state(
                five_domain_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[5, 3, 2, 1])
        );

        // A single-bit `scope_cpu_mask` restricts eligibility to that CPU and is normalized to
        // per-CPU coordination scope (superseding shallower per-CPU states and counting as a
        // per-CPU entry rather than a multi-CPU domain entry in `resolve_idle_wakeup`).
        assert_eq!(coordination_scope_mask(0), 0);
        assert_eq!(coordination_scope_mask(1u64 << 0), 0);
        assert_eq!(coordination_scope_mask(1u64 << 63), 0);
        assert_eq!(coordination_scope_mask(0x03), 0x03);
        let mut single_bit_configs = deeper_cpu_configs;
        single_bit_configs[1].scope_cpu_mask = 0;
        single_bit_configs[2].scope_cpu_mask = 1u64 << 0;
        let single_bit_model = build_model(&single_bit_configs, 0x03);
        assert_eq!(
            select_idle_state(
                single_bit_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[2])
        );
        assert_eq!(
            select_idle_state(
                single_bit_model.idle_states(),
                1,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[1])
        );
        let single_bit_selected = resolved_selection(single_bit_model.idle_states(), &[2]);
        assert_eq!(
            resolve_idle_wakeup(
                IdleAttemptOutcome::Entered {
                    candidate_pos: 0,
                    domain_last_cpu: false,
                    denied_by_platform: false,
                },
                &single_bit_selected,
                10_000_000,
                10_000_000,
            ),
            IdleWakeupResolution {
                entered_state_index: Some(2),
                planned_timer_ns: 10_000_000,
                exit_latency_ns: single_bit_selected.primary().exit_latency_ns(),
                count_cpu_entry: true,
                count_domain_entry: false,
                count_denied_fallback: false,
            }
        );

        // Core-only `0 nW` per-CPU states do NOT suppress characterized wider cluster/system
        // states, whereas a deeper `PowerGated` state of the *same* normalized scope with strictly
        // higher `residual_power_nw` (`c3-worse-power`, 500 uW > `c3-low-power`, 200 uW at scope
        // `0x03`) is skipped while wider `0 nW` tiers still compose.
        let non_monotonic_power_configs = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 50_000,
                exit_latency_ns: 100_000,
                min_residency_ns: 1_000_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4000_0001,
                diagnostic_name: "c2-core-zero-nw",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 200_000 },
                entry_latency_ns: 100_000,
                exit_latency_ns: 150_000,
                min_residency_ns: 2_000_000,
                scope_cpu_mask: 0x03,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4001_0002,
                diagnostic_name: "c3-low-power",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 500_000 },
                entry_latency_ns: 120_000,
                exit_latency_ns: 200_000,
                min_residency_ns: 3_000_000,
                scope_cpu_mask: 0x03,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4001_0003,
                diagnostic_name: "c3-worse-power",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 100_000 },
                entry_latency_ns: 200_000,
                exit_latency_ns: 400_000,
                min_residency_ns: 6_000_000,
                scope_cpu_mask: 0x0f,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4002_0004,
                diagnostic_name: "c4-cluster-100uw",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 300_000,
                exit_latency_ns: 600_000,
                min_residency_ns: 12_000_000,
                scope_cpu_mask: 0xff,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4003_0005,
                diagnostic_name: "c5-zero-nw",
            },
        ];
        let non_monotonic_model = build_model(&non_monotonic_power_configs, 0x03);
        assert_eq!(
            select_idle_state(
                non_monotonic_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[5, 4, 2, 1])
        );

        // Residual power is also not compared across scopes when both tiers are characterized:
        // `cpu(0, 100 uW) -> cluster(0x03, 200 uW)` keeps `[2, 1]`.
        let mut cross_scope_characterized = deeper_cpu_configs;
        cross_scope_characterized[1].scope_cpu_mask = 0;
        cross_scope_characterized[1].power_model =
            IdlePowerModel::PowerGated { residual_power_nw: 100_000 };
        cross_scope_characterized[2].scope_cpu_mask = 0x03;
        cross_scope_characterized[2].power_model =
            IdlePowerModel::PowerGated { residual_power_nw: 200_000 };
        let cross_scope_model = build_model(&cross_scope_characterized, 0x03);
        assert_eq!(
            select_idle_state(
                cross_scope_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[2, 1])
        );

        // Same-scope non-monotonic `PowerGated` states (`S1(0, 100 uW)` followed by
        // `S2(0, 200 uW)`) keep the shallower, lower-power state.
        let mut same_scope_worse_configs = deeper_cpu_configs;
        same_scope_worse_configs[1].scope_cpu_mask = 0;
        same_scope_worse_configs[1].power_model =
            IdlePowerModel::PowerGated { residual_power_nw: 100_000 };
        same_scope_worse_configs[2].scope_cpu_mask = 0;
        same_scope_worse_configs[2].power_model =
            IdlePowerModel::PowerGated { residual_power_nw: 200_000 };
        let same_scope_worse_model = build_model(&same_scope_worse_configs, 0x03);
        assert_eq!(
            select_idle_state(
                same_scope_worse_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[1])
        );

        // A lower-power shallower domain state must NOT suppress a higher-power deeper per-CPU
        // state, because the per-CPU state is always reachable without peer coordination.
        let mut domain_then_worse_cpu_configs = deeper_cpu_configs;
        domain_then_worse_cpu_configs[1].scope_cpu_mask = 0x03;
        domain_then_worse_cpu_configs[1].power_model =
            IdlePowerModel::PowerGated { residual_power_nw: 100_000 };
        domain_then_worse_cpu_configs[2].scope_cpu_mask = 0;
        domain_then_worse_cpu_configs[2].power_model =
            IdlePowerModel::PowerGated { residual_power_nw: 200_000 };
        let domain_then_worse_cpu_model = build_model(&domain_then_worse_cpu_configs, 0x03);
        assert_eq!(
            select_idle_state(
                domain_then_worse_cpu_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[2])
        );

        // Similarly, `S1(0, 100 uW) -> S2(0x03, 50 uW) -> S3(0, 80 uW)` keeps `S3` (`[3]`)
        // because `S3` beats `S1` at per-CPU scope and `S2` is a wider domain state; raising `S3`
        // to `120 uW` (> `S1`'s `100 uW`) skips `S3` and keeps `[2, 1]`.
        let mut mixed_scope_power_configs = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 100_000 },
                entry_latency_ns: 50_000,
                exit_latency_ns: 50_000,
                min_residency_ns: 1_000_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4000_0001,
                diagnostic_name: "cpu-100uw",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 50_000 },
                entry_latency_ns: 100_000,
                exit_latency_ns: 100_000,
                min_residency_ns: 2_000_000,
                scope_cpu_mask: 0x03,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4001_0002,
                diagnostic_name: "cluster-50uw",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 80_000 },
                entry_latency_ns: 150_000,
                exit_latency_ns: 150_000,
                min_residency_ns: 3_000_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 0x4000_0003,
                diagnostic_name: "cpu-80uw",
            },
        ];
        let mixed_better_cpu_model = build_model(&mixed_scope_power_configs, 0x03);
        assert_eq!(
            select_idle_state(
                mixed_better_cpu_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[3])
        );
        mixed_scope_power_configs[3].power_model =
            IdlePowerModel::PowerGated { residual_power_nw: 120_000 };
        let mixed_worse_cpu_model = build_model(&mixed_scope_power_configs, 0x03);
        assert_eq!(
            select_idle_state(
                mixed_worse_cpu_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[2, 1])
        );

        // Non-subset overlapping scopes (`0x07` followed by `0x0d` for CPU 0) and a deeper
        // narrower domain (`0x03` following `0x0f`) pop their non-subset predecessor.
        let mut overlapping_configs = deeper_cpu_configs;
        overlapping_configs[1].scope_cpu_mask = 0x07;
        overlapping_configs[2].scope_cpu_mask = 0x0d;
        let overlapping_model = build_model(&overlapping_configs, 0x03);
        assert_eq!(
            select_idle_state(
                overlapping_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[2])
        );

        let mut narrower_domain_configs = deeper_cpu_configs;
        narrower_domain_configs[1].scope_cpu_mask = 0x0f;
        narrower_domain_configs[2].scope_cpu_mask = 0x03;
        let narrower_domain_model = build_model(&narrower_domain_configs, 0x03);
        assert_eq!(
            select_idle_state(
                narrower_domain_model.idle_states(),
                0,
                ALWAYS_ON,
                ZX_TIME_INFINITE,
                &predictor,
            ),
            selection(&[2])
        );
    }

    #[test]
    fn predictor_record_wakeup_rules_table_driven() {
        struct Case {
            name: &'static str,
            seed: Option<zx_duration_mono_t>,
            planned_timer_ns: zx_duration_mono_t,
            actual_sleep_ns: zx_duration_mono_t,
            exit_latency_ns: zx_duration_mono_t,
            query_timer_ns: zx_duration_mono_t,
            expected_sleep_ns: zx_duration_mono_t,
        }

        let cases = [
            Case {
                name: "exact slack boundary is classified as timer wakeup",
                seed: None,
                planned_timer_ns: 1_000_000,
                actual_sleep_ns: 700_000,
                exit_latency_ns: 250_000,
                query_timer_ns: ZX_TIME_INFINITE,
                expected_sleep_ns: ZX_TIME_INFINITE,
            },
            Case {
                name: "1 ns below slack boundary seeds initial early-wakeup prediction",
                seed: None,
                planned_timer_ns: 1_000_000,
                actual_sleep_ns: 699_999,
                exit_latency_ns: 250_000,
                query_timer_ns: ZX_TIME_INFINITE,
                expected_sleep_ns: 699_999,
            },
            Case {
                name: "active prediction updates 1/4 old + 3/4 new EWMA",
                seed: Some(3_000_000),
                planned_timer_ns: 20_000_000,
                actual_sleep_ns: 200_000,
                exit_latency_ns: 250_000,
                query_timer_ns: 20_000_000,
                expected_sleep_ns: 900_000,
            },
            Case {
                name: "short timer wakeup is right-censored and preserves burst cap",
                seed: Some(900_000),
                planned_timer_ns: 100_000,
                actual_sleep_ns: 100_000,
                exit_latency_ns: 0,
                query_timer_ns: 20_000_000,
                expected_sleep_ns: 900_000,
            },
            Case {
                name: "timer wakeup at 2*ewma - 1 raises floor without clearing cap",
                seed: Some(900_000),
                planned_timer_ns: 1_799_999,
                actual_sleep_ns: 1_799_999,
                exit_latency_ns: 0,
                query_timer_ns: ZX_TIME_INFINITE,
                expected_sleep_ns: 1_799_999,
            },
            Case {
                name: "timer wakeup at exact 2*ewma clears burst cap",
                seed: Some(1_799_999),
                planned_timer_ns: 3_599_998,
                actual_sleep_ns: 3_599_998,
                exit_latency_ns: 0,
                query_timer_ns: ZX_TIME_INFINITE,
                expected_sleep_ns: ZX_TIME_INFINITE,
            },
            Case {
                name: "shorter upcoming timer wins over larger active ewma cap",
                seed: Some(15_075_000),
                planned_timer_ns: 100_000,
                actual_sleep_ns: 100_000,
                exit_latency_ns: 0,
                query_timer_ns: 3_000_000,
                expected_sleep_ns: 3_000_000,
            },
            Case {
                name: "early wakeup 1 ns below MAX_TRACKED_EARLY_WAKEUP_NS stays tracked",
                seed: Some(20_000_000),
                planned_timer_ns: ZX_TIME_INFINITE,
                actual_sleep_ns: 99_999_999,
                exit_latency_ns: 0,
                query_timer_ns: ZX_TIME_INFINITE,
                expected_sleep_ns: 79_999_999,
            },
            Case {
                name: "early wakeup at MAX_TRACKED_EARLY_WAKEUP_NS resets cap",
                seed: Some(20_000_000),
                planned_timer_ns: ZX_TIME_INFINITE,
                actual_sleep_ns: 100_000_000,
                exit_latency_ns: 0,
                query_timer_ns: 500_000_000,
                expected_sleep_ns: 500_000_000,
            },
            Case {
                name: "timer wakeup equal to ewma stays right-censored without clearing cap",
                seed: Some(900_000),
                planned_timer_ns: 900_000,
                actual_sleep_ns: 900_000,
                exit_latency_ns: 0,
                query_timer_ns: ZX_TIME_INFINITE,
                expected_sleep_ns: 900_000,
            },
            Case {
                name: "negative actual_sleep_ns and exit_latency_ns clamp to zero",
                seed: None,
                planned_timer_ns: 1_000_000,
                actual_sleep_ns: -500,
                exit_latency_ns: -100,
                query_timer_ns: 1_000_000,
                expected_sleep_ns: 0,
            },
            Case {
                name: "large negative exit_latency_ns clamps margin to TIMER_WAKEUP_SLACK_NS",
                seed: None,
                planned_timer_ns: 100_000,
                actual_sleep_ns: 60_000,
                exit_latency_ns: -1_000_000,
                query_timer_ns: ZX_TIME_INFINITE,
                expected_sleep_ns: ZX_TIME_INFINITE,
            },
            Case {
                name: "non-positive planned_timer_ns is treated as on-time timer wakeup",
                seed: Some(900_000),
                planned_timer_ns: 0,
                actual_sleep_ns: 100_000,
                exit_latency_ns: 0,
                query_timer_ns: ZX_TIME_INFINITE,
                expected_sleep_ns: 900_000,
            },
            Case {
                name: "positive on-time timer wakeup recovers from zero-ns early cap",
                seed: Some(0),
                planned_timer_ns: 100_000,
                actual_sleep_ns: 100_000,
                exit_latency_ns: 0,
                query_timer_ns: ZX_TIME_INFINITE,
                expected_sleep_ns: ZX_TIME_INFINITE,
            },
        ];

        for case in cases {
            let mut predictor = IdleWakeupPredictor::new();
            if let Some(seed_ns) = case.seed {
                predictor.record_wakeup(ZX_TIME_INFINITE, seed_ns, 0);
            }
            predictor.record_wakeup(
                case.planned_timer_ns,
                case.actual_sleep_ns,
                case.exit_latency_ns,
            );
            assert_eq!(
                predictor.expected_sleep_ns(case.query_timer_ns),
                case.expected_sleep_ns,
                "{}",
                case.name
            );
        }

        let mut reset_predictor = IdleWakeupPredictor::new();
        reset_predictor.record_wakeup(ZX_TIME_INFINITE, 500_000, 0);
        assert_eq!(reset_predictor.expected_sleep_ns(ZX_TIME_INFINITE), 500_000);
        reset_predictor.reset();
        assert_eq!(reset_predictor.expected_sleep_ns(ZX_TIME_INFINITE), ZX_TIME_INFINITE);
    }

    #[test]
    fn early_wakeup_predictor_demotes_during_ipi_burst_and_recovers() {
        let configs = sample_cluster_idle_configs(0x1c);
        let model = build_model(&configs, 0x1c);
        let mut predictor = IdleWakeupPredictor::new();

        // An early wakeup at 3 ms (while timer was at 20 ms) demotes C4/C3 to C2 (2.5 ms).
        predictor.record_wakeup(20_000_000, 3_000_000, 650_000);
        assert_eq!(
            select_idle_state(model.idle_states(), 2, ALWAYS_ON, 20_000_000, &predictor),
            selection(&[1])
        );

        // Rapid 200 us IPI wakeup updates EWMA to 900 us, demoting selection to WFI (`None`).
        predictor.record_wakeup(20_000_000, 200_000, 250_000);
        assert_eq!(
            select_idle_state(model.idle_states(), 2, ALWAYS_ON, 20_000_000, &predictor),
            None
        );

        // Once a timer sleeps to `2 * ewma` (`1.8 ms`), the cap resets and C4 -> C3 -> C2 is
        // selectable again; when an active cap (`15.075 ms`) exceeds a shorter upcoming timer
        // (`3 ms`), the shorter timer deadline still wins and selects C2.
        predictor.record_wakeup(1_800_000, 1_800_000, 0);
        assert_eq!(
            select_idle_state(model.idle_states(), 2, ALWAYS_ON, 20_000_000, &predictor),
            selection(&[3, 2, 1])
        );
        predictor.record_wakeup(ZX_TIME_INFINITE, 300_000, 0);
        predictor.record_wakeup(ZX_TIME_INFINITE, 20_000_000, 0);
        assert_eq!(predictor.expected_sleep_ns(ZX_TIME_INFINITE), 15_075_000);
        assert_eq!(predictor.expected_sleep_ns(3_000_000), 3_000_000);
        assert_eq!(
            select_idle_state(model.idle_states(), 2, ALWAYS_ON, 3_000_000, &predictor),
            selection(&[1])
        );
        assert_eq!(
            select_idle_state(model.idle_states(), 2, ALWAYS_ON, ZX_TIME_INFINITE, &predictor),
            selection(&[3, 2, 1])
        );
    }

    #[test]
    fn selected_idle_states_resolution_and_validation() {
        let configs = sample_cluster_idle_configs(0x1c);
        let model = build_model(&configs, 0x1c);
        let states = model.idle_states();

        let sel = IdleSelection::from_candidates(&[3, 2, 1]).unwrap();
        let resolved = sel.resolve(states).expect("valid PSCI chain resolves");
        let resolved_indices: [u8; 3] =
            core::array::from_fn(|i| resolved.as_slice()[i].state_index());
        assert_eq!(resolved.as_slice().len(), 3);
        assert_eq!(resolved_indices, [3, 2, 1]);
        assert_eq!(resolved.primary().state_index(), states[3].state_index());
        assert_eq!(resolved.primary().control_argument(), states[3].control_argument());

        // Empty, out-of-bounds, or partially out-of-bounds slices fail closed with `None` so
        // `SelectedIdleStates` chain positions never silently diverge from `IdleSelection`.
        assert!(sel.resolve(&[]).is_none());
        assert!(sel.resolve(&states[..1]).is_none());
        assert!(sel.resolve(&states[..2]).is_none());

        // Arch-neutral resolution accepts non-PSCI control interfaces (with full 64-bit
        // `control_argument` values) alongside `ArmPsci` candidates, leaving interface validation
        // to the platform predicate.
        let non_psci_configs = [
            IdlePowerStateConfig::ARM_WFI,
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 100_000,
                exit_latency_ns: 100_000,
                min_residency_ns: 1_000_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::RiscvSbi,
                control_argument: u64::from(u32::MAX) + 9,
                diagnostic_name: "RISCV_SBI",
            },
            IdlePowerStateConfig {
                power_model: IdlePowerModel::PowerGated { residual_power_nw: 0 },
                entry_latency_ns: 100_000,
                exit_latency_ns: 100_000,
                min_residency_ns: 2_000_000,
                scope_cpu_mask: 0,
                flags: IdleStateFlags::empty(),
                control_interface: ControlInterface::ArmPsci,
                control_argument: 2,
                diagnostic_name: "PSCI_VALID",
            },
        ];
        let non_psci_model = build_model(&non_psci_configs, 0x1c);
        let sbi_resolved = IdleSelection::from_candidates(&[1])
            .unwrap()
            .resolve(non_psci_model.idle_states())
            .expect("non-PSCI selection resolves");
        assert_eq!(sbi_resolved.as_slice().len(), 1);
        assert_eq!(sbi_resolved.primary().control(), ControlInterface::RiscvSbi);
        assert_eq!(sbi_resolved.primary().control_argument(), u64::from(u32::MAX) + 9);

        let mixed_resolved = IdleSelection::from_candidates(&[2, 1])
            .unwrap()
            .resolve(non_psci_model.idle_states())
            .expect("mixed-interface selection resolves");
        assert_eq!(mixed_resolved.as_slice().len(), 2);
        assert_eq!(mixed_resolved.as_slice()[0].state_index(), 2);
        assert_eq!(mixed_resolved.as_slice()[1].state_index(), 1);
    }

    #[test]
    fn resolve_idle_wakeup_table_driven() {
        let configs = sample_cluster_idle_configs(0x1c);
        let model = build_model(&configs, 0x1c);
        let states = model.idle_states();
        let chain_c2 = resolved_selection(states, &[1]);
        let chain_c3 = resolved_selection(states, &[2]);
        let chain_c3_c2 = resolved_selection(states, &[2, 1]);
        let chain_c4_c3 = resolved_selection(states, &[3, 2]);
        let chain_c4_c3_c2 = resolved_selection(states, &[3, 2, 1]);
        let non_ignored_ns = 12_000_000;
        let all_timers_ns = 3_000_000;

        let cases = [
            (
                "per-CPU primary credits C2",
                IdleAttemptOutcome::Entered {
                    candidate_pos: 0,
                    domain_last_cpu: false,
                    denied_by_platform: false,
                },
                &chain_c2,
                IdleWakeupResolution {
                    entered_state_index: Some(1),
                    planned_timer_ns: non_ignored_ns,
                    exit_latency_ns: 250_000,
                    count_cpu_entry: true,
                    count_domain_entry: false,
                    count_denied_fallback: false,
                },
            ),
            (
                "3-tier C4 last-CPU credits system C4",
                IdleAttemptOutcome::Entered {
                    candidate_pos: 0,
                    domain_last_cpu: true,
                    denied_by_platform: false,
                },
                &chain_c4_c3_c2,
                IdleWakeupResolution {
                    entered_state_index: Some(3),
                    planned_timer_ns: non_ignored_ns,
                    exit_latency_ns: 1_500_000,
                    count_cpu_entry: false,
                    count_domain_entry: true,
                    count_denied_fallback: false,
                },
            ),
            (
                "3-tier cascade into cluster C3 (pos 1) credits C3 domain entry",
                IdleAttemptOutcome::Entered {
                    candidate_pos: 1,
                    domain_last_cpu: true,
                    denied_by_platform: false,
                },
                &chain_c4_c3_c2,
                IdleWakeupResolution {
                    entered_state_index: Some(2),
                    planned_timer_ns: non_ignored_ns,
                    exit_latency_ns: 650_000,
                    count_cpu_entry: false,
                    count_domain_entry: true,
                    count_denied_fallback: false,
                },
            ),
            (
                "firmware-denied C4 retrying cluster C3 credits C3 and counts denial",
                IdleAttemptOutcome::Entered {
                    candidate_pos: 1,
                    domain_last_cpu: true,
                    denied_by_platform: true,
                },
                &chain_c4_c3_c2,
                IdleWakeupResolution {
                    entered_state_index: Some(2),
                    planned_timer_ns: non_ignored_ns,
                    exit_latency_ns: 650_000,
                    count_cpu_entry: false,
                    count_domain_entry: true,
                    count_denied_fallback: true,
                },
            ),
            (
                "3-tier cascade into per-CPU C2 (pos 2) credits C2",
                IdleAttemptOutcome::Entered {
                    candidate_pos: 2,
                    domain_last_cpu: false,
                    denied_by_platform: false,
                },
                &chain_c4_c3_c2,
                IdleWakeupResolution {
                    entered_state_index: Some(1),
                    planned_timer_ns: non_ignored_ns,
                    exit_latency_ns: 250_000,
                    count_cpu_entry: true,
                    count_domain_entry: false,
                    count_denied_fallback: false,
                },
            ),
            (
                "PC non-last core voting C4 charges deepest per-CPU fallback C2",
                IdleAttemptOutcome::Entered {
                    candidate_pos: 0,
                    domain_last_cpu: false,
                    denied_by_platform: false,
                },
                &chain_c4_c3_c2,
                IdleWakeupResolution {
                    entered_state_index: Some(1),
                    planned_timer_ns: non_ignored_ns,
                    exit_latency_ns: 250_000,
                    count_cpu_entry: true,
                    count_domain_entry: false,
                    count_denied_fallback: false,
                },
            ),
            (
                "PC non-last core with no per-CPU fallback charges shallow idle",
                IdleAttemptOutcome::Entered {
                    candidate_pos: 0,
                    domain_last_cpu: false,
                    denied_by_platform: false,
                },
                &chain_c4_c3,
                IdleWakeupResolution {
                    entered_state_index: None,
                    planned_timer_ns: non_ignored_ns,
                    exit_latency_ns: 0,
                    count_cpu_entry: false,
                    count_domain_entry: false,
                    count_denied_fallback: false,
                },
            ),
            (
                "firmware-denied retry to C2 credits C2 and counts denial",
                IdleAttemptOutcome::Entered {
                    candidate_pos: 1,
                    domain_last_cpu: false,
                    denied_by_platform: true,
                },
                &chain_c3_c2,
                IdleWakeupResolution {
                    entered_state_index: Some(1),
                    planned_timer_ns: non_ignored_ns,
                    exit_latency_ns: 250_000,
                    count_cpu_entry: true,
                    count_domain_entry: false,
                    count_denied_fallback: true,
                },
            ),
            (
                "out-of-bounds candidate_pos defensively falls back to shallow idle",
                IdleAttemptOutcome::Entered {
                    candidate_pos: 3,
                    domain_last_cpu: false,
                    denied_by_platform: false,
                },
                &chain_c3,
                IdleWakeupResolution {
                    entered_state_index: None,
                    planned_timer_ns: non_ignored_ns,
                    exit_latency_ns: 0,
                    count_cpu_entry: false,
                    count_domain_entry: false,
                    count_denied_fallback: false,
                },
            ),
            (
                "shallow fallback without denial uses all_timers_ns",
                IdleAttemptOutcome::ShallowFallback { denied_by_platform: false },
                &chain_c3,
                IdleWakeupResolution {
                    entered_state_index: None,
                    planned_timer_ns: all_timers_ns,
                    exit_latency_ns: 0,
                    count_cpu_entry: false,
                    count_domain_entry: false,
                    count_denied_fallback: false,
                },
            ),
            (
                "shallow fallback after firmware denial counts denial",
                IdleAttemptOutcome::ShallowFallback { denied_by_platform: true },
                &chain_c3,
                IdleWakeupResolution {
                    entered_state_index: None,
                    planned_timer_ns: all_timers_ns,
                    exit_latency_ns: 0,
                    count_cpu_entry: false,
                    count_domain_entry: false,
                    count_denied_fallback: true,
                },
            ),
        ];

        for (name, outcome, selected, expected) in cases {
            assert_eq!(
                resolve_idle_wakeup(outcome, selected, non_ignored_ns, all_timers_ns),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn shallow_idle_duration_clamps_non_negative() {
        assert_eq!(shallow_idle_duration_ns(10_000_000, 6_000_000), 4_000_000);
        assert_eq!(shallow_idle_duration_ns(10_000_000, 10_000_000), 0);
        assert_eq!(shallow_idle_duration_ns(10_000_000, 12_000_000), 0);
        assert_eq!(shallow_idle_duration_ns(0, 0), 0);
        assert_eq!(shallow_idle_duration_ns(-100, 0), 0);
        assert_eq!(shallow_idle_duration_ns(5_000_000, -50), 5_000_000);
    }

    #[test]
    fn compute_idle_energy_nj_boundaries() {
        // - 10 mW (`10_000_000` nW) for 0.5 s (`500_000_000` ns) = 5 mJ (`5_000_000` nJ).
        // - 10 mW for 1.5 s (`1_500_000_000` ns) exercises both whole-second and subsecond terms.
        // - 10 mW for 1 ms (`1_000_000` ns) and 500 ns: exact integer sub-second math avoids
        //   fixed-point truncation (`10_000` nJ and `5` nJ).
        // - High powers whose raw `power_nw * subsec_ns` product would overflow `u64` (40 W for
        //   0.5 s = `20_000_000_000` nJ, 20 W for 0.95 s = `19_000_000_000` nJ, `u64::MAX` nW for
        //   0.5 s and 0.999_999_999 s) stay exact via whole-watt/remainder decomposition.
        // - 1 mW for 10 h (`36_000_000_000_000` ns) = 36 J (`36_000_000_000` nJ) without shift
        //   saturation.
        // - Extreme power/duration products saturate cleanly at `u64::MAX`.
        assert_eq!(compute_idle_energy_nj(10_000_000, 500_000_000), 5_000_000);
        assert_eq!(compute_idle_energy_nj(10_000_000, 1_500_000_000), 15_000_000);
        assert_eq!(compute_idle_energy_nj(10_000_000, 1_000_000), 10_000);
        assert_eq!(compute_idle_energy_nj(10_000_000, 500), 5);
        assert_eq!(compute_idle_energy_nj(40_000_000_000, 500_000_000), 20_000_000_000);
        assert_eq!(compute_idle_energy_nj(20_000_000_000, 950_000_000), 19_000_000_000);
        assert_eq!(compute_idle_energy_nj(u64::MAX, 500_000_000), 9_223_372_036_854_775_807);
        assert_eq!(compute_idle_energy_nj(u64::MAX, 999_999_999), 18_446_744_055_262_807_541);
        assert_eq!(compute_idle_energy_nj(1_000_000, 36_000_000_000_000), 36_000_000_000);
        assert_eq!(compute_idle_energy_nj(u64::MAX, 2_000_000_000), u64::MAX);
        assert_eq!(compute_idle_energy_nj(0, 500_000_000), 0);
        assert_eq!(compute_idle_energy_nj(10_000_000, 0), 0);
        assert_eq!(compute_idle_energy_nj(10_000_000, -1_000), 0);
    }

    #[test]
    fn predicate_filters_unsupported_idle_states() {
        let predictor = IdleWakeupPredictor::new();
        let configs = sample_cluster_idle_configs(0x0f);
        let model = build_model(&configs, 0x0f);
        let states = model.idle_states();

        // Rejecting all states makes neither `has_selectable_idle_state_where` nor
        // `select_idle_state_where` succeed, and the predicate visits every structurally eligible
        // candidate (skipping index 0, `LOCAL_TIMER_STOPS` under `Unsupported`, and foreign scopes)
        // even when `time_until_timer_ns` is below every state's `min_residency_ns`.
        assert!(!has_selectable_idle_state_where(states, 1, ALWAYS_ON, |_| false));
        let mut visited = [0u8; 4];
        let mut visited_len = 0usize;
        assert_eq!(
            select_idle_state_where(states, 1, ALWAYS_ON, 100_000, &predictor, |s| {
                visited[visited_len] = s.state_index();
                visited_len += 1;
                false
            }),
            None
        );
        assert_eq!(&visited[..visited_len], &[1, 2, 3]);

        let mut unsupported_calls = 0usize;
        assert_eq!(
            select_idle_state_where(
                states,
                1,
                TimerStopSupport::Unsupported,
                100_000,
                &predictor,
                |_| {
                    unsupported_calls += 1;
                    true
                }
            ),
            None
        );
        assert_eq!(unsupported_calls, 0);

        let mut foreign_visited = [0u8; 4];
        let mut foreign_len = 0usize;
        assert_eq!(
            select_idle_state_where(states, 5, ALWAYS_ON, 100_000, &predictor, |s| {
                foreign_visited[foreign_len] = s.state_index();
                foreign_len += 1;
                false
            }),
            None
        );
        assert_eq!(&foreign_visited[..foreign_len], &[1, 3]);

        // Disabling C2 (`0x4000_0003`) while keeping C3/C4 leaves `has_selectable_idle_state_where`
        // true, drops C2 from the long-sleep chain `[C4, C3]`, and returns `None` when only C2
        // would have met residency (`3 ms`).
        let no_c2 = |s: &IdlePowerState| s.control_argument() != 0x4000_0003;
        assert!(has_selectable_idle_state_where(states, 1, ALWAYS_ON, no_c2));
        assert_eq!(
            select_idle_state_where(states, 1, ALWAYS_ON, 3_000_000, &predictor, no_c2),
            None
        );
        assert_eq!(
            select_idle_state_where(states, 1, ALWAYS_ON, 20_000_000, &predictor, no_c2),
            selection(&[3, 2])
        );

        // Disabling a middle domain tier (C3) or the deepest tier (C4) preserves strict
        // deepest-to-shallowest scope ordering across the surviving states.
        let no_c3 = |s: &IdlePowerState| s.state_index() != 2;
        assert!(has_selectable_idle_state_where(states, 1, ALWAYS_ON, no_c3));
        assert_eq!(
            select_idle_state_where(states, 1, ALWAYS_ON, 20_000_000, &predictor, no_c3),
            selection(&[3, 1])
        );
        let no_c4 = |s: &IdlePowerState| s.state_index() != 3;
        assert!(has_selectable_idle_state_where(states, 1, ALWAYS_ON, no_c4));
        assert_eq!(
            select_idle_state_where(states, 1, ALWAYS_ON, 20_000_000, &predictor, no_c4),
            selection(&[2, 1])
        );
    }
}
