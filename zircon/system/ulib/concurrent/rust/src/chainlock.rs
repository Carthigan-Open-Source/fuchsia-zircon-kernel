// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::marker::{PhantomData, PhantomPinned};
use core::mem::offset_of;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use crate::chainlock_transaction::{
    AtomicToken, ChainLockTransactionToken, ContentionState, Token, Transaction,
};

use borrowed_token::BorrowedToken;

// # General Chain Lock Facility
//
// Chain locks are a type of spin lock designed for use cases where multiple CPUs need to acquire
// various sets of locks in different orders, such as in dynamic object graphs where nodes have
// lock-synchronized states and references to other nodes. Chain locks provide an arbitration
// mechanism that is particularly useful in operations that require locking multiple nodes
// simultaneously, such as propagating state changes or altering the graph's connectivity.
// Operations initiated from different nodes in the graph may require locks on some of the same
// nodes, but in different orders. If ordinary spin locks were used, such lock order variations
// could lead to deadlocks.
//
// Similar to other spin locks, chain locks use atomic variables for lock state and memory
// ordering, and require disabling interrupts to guarantee IRQ-safe critical sections. However,
// chain locks differ from spin locks in that they don't use CPU IDs or other static values to
// indicate the locked state and identify the owner. Instead, the locked value is derived from a
// global generation counter that provides a priority invariant used in arbitration. An operation
// that requires one or more chain locks is performed in a transaction that carries a unique
// generation count. Within a transaction, a CPU can attempt to lock multiple chain locks using the
// same generation count, giving rise to the name "chain lock."
//
// The generation count provides a fair arbitration mechanism when multiple CPUs attempt to acquire
// the same locks in potentially different orders. During arbitration, the transaction with the
// lowest generation count has the highest priority. If a CPU encounters contention and has a
// transaction with a higher priority than the lock's current owner, it simply spins until the lock
// is released. However, if the transaction has a lower priority, the CPU must back off by
// releasing all held chain locks and restarting the locking sequence. This is because the CPU with
// the higher priority transaction may be waiting to acquire one or more of these locks. Once a
// transaction is complete its generation count is retired and never reused, ensuring that all
// transactions eventually make progress, even under heavy contention.
//

/// Result of attempting to acquire a [`ChainLock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Result {
    /// Lock successfully acquired.
    Ok,

    /// Lock is held by a lower priority transaction. Returned only by internal try-acquire logic.
    /// Other acquire methods spin internally and do not return this result.
    Retry,

    /// Lock is held by a higher priority transaction, requiring the current transaction to follow
    /// the back off protocol.
    Backoff,

    /// Lock is already held by the current transaction and would otherwise deadlock, requiring the
    /// current transaction to follow the cycle detected protocol. May be fatal in some
    /// environments.
    Cycle,
}

/// Specifies whether [`ChainLock::try_acquire_with_options`] is allowed when the active
/// transaction has already been finalized.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllowFinalized {
    /// Disallow acquiring the lock if the active transaction is already finalized.
    No = 0,
    /// Allow acquiring the lock even if the active transaction is already finalized.
    Yes = 1,
}

/// Specifies whether [`ChainLock::try_acquire_with_options`] should record contention backoff
/// state if acquisition fails due to a higher-priority transaction holding the lock.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordBackoff {
    /// Do not record backoff state on contention.
    No = 0,
    /// Record backoff state on contention with a higher-priority transaction.
    Yes = 1,
}

/// Result of a single uncontended acquire CAS attempt.
#[must_use]
#[derive(Clone, Copy)]
enum AttemptResult {
    /// Lock was transitioned from unlocked to the caller's transaction token.
    Acquired,
    /// Lock was already held by a transaction with the observed token.
    Contended(Token),
}

mod borrowed_token {
    use core::marker::PhantomData;
    use core::ops::Deref;

    use crate::chainlock_transaction::ChainLockTransactionToken;

    /// Zero-sized capability token borrowing a caller's [`ChainLockTransactionToken<T>`] for `'a`.
    ///
    /// Passed by value to out-of-line `*_slow` helpers so callers avoid passing a dummy pointer
    /// register or spilling to SafeStack while keeping the token's lifetime tied to `'a`.
    pub(super) struct BorrowedToken<'a, T> {
        // Safety invariant: Constructed only from `&'a ChainLockTransactionToken<T>`, so an active
        // transaction of type `T` remains registered, alive, and pinned on the current execution
        // context for at least `'a`. Because `token` is private to this module and never exposed
        // by value, callers can only borrow `&ChainLockTransactionToken<T>` within `'a`.
        token: ChainLockTransactionToken<T>,
        _borrow: PhantomData<&'a ChainLockTransactionToken<T>>,
    }

    impl<'a, T> BorrowedToken<'a, T> {
        #[inline(always)]
        pub(super) const fn new(_token: &'a ChainLockTransactionToken<T>) -> Self {
            // Maintains `BorrowedToken`'s field invariant: `_token` proves a transaction of type
            // `T` is active, alive, and pinned for `'a`, and `_borrow` binds `Self` to `'a`.
            Self { token: ChainLockTransactionToken::new(), _borrow: PhantomData }
        }
    }

    impl<T> Deref for BorrowedToken<'_, T> {
        type Target = ChainLockTransactionToken<T>;

        #[inline(always)]
        fn deref(&self) -> &Self::Target {
            &self.token
        }
    }
}

/// Environment-independent chain lock interface and protocol.
#[repr(C)]
pub struct ChainLock<T: Transaction> {
    state: AtomicToken,
    contention_state: T::ContentionState,
    // Wrapped in `PhantomData` so `#[repr(C)]` structs embedding a `ChainLock` (e.g. the kernel's
    // `Thread`) stay FFI-safe when named in `extern` signatures (`improper_ctypes` rejects a bare
    // `PhantomPinned`, but ignores `PhantomData` fields).
    _pin: PhantomData<PhantomPinned>,
}

#[cold]
#[inline(never)]
#[track_caller]
fn panic_cycle_detected() -> ! {
    panic!("ChainLock cycle detected");
}

#[cold]
#[inline(never)]
#[track_caller]
fn panic_release_mismatch(tx_token: Token, lock_token: Token) -> ! {
    panic!(
        "ChainLock::release token mismatch (our token {:#x}, lock token {:#x}).",
        tx_token.value(),
        lock_token.value()
    );
}

#[cold]
#[inline(never)]
#[track_caller]
fn panic_assert_held(lock_token: Token, tx_token: Token) -> ! {
    panic!(
        "Failed to assert ChainLock is held (lock token {:#x}, our token {:#x}).",
        lock_token.value(),
        tx_token.value()
    );
}

#[cold]
#[inline(never)]
#[track_caller]
fn panic_sync_token_invalid(lock_token: Token, tx_token: Token) -> ! {
    panic!(
        "ChainLock::sync_token invalid token transition (lock token {:#x}, our token {:#x}).",
        lock_token.value(),
        tx_token.value()
    );
}

#[cold]
#[inline(never)]
#[track_caller]
fn panic_drop_locked(lock_token: Token) -> ! {
    panic!("Destroying locked ChainLock: token={}", lock_token.value());
}

impl<T: Transaction> ChainLock<T> {
    const UNLOCKED_TOKEN: Token = Token::UNLOCKED;
    const MAX_TOKEN: Token = Token::MAX;

    /// Creates a new unlocked `ChainLock`.
    #[inline(always)]
    pub const fn new() -> Self {
        Self {
            state: AtomicToken::new(Self::UNLOCKED_TOKEN),
            contention_state: T::ContentionState::INIT,
            _pin: PhantomData,
        }
    }

    /// Acquires the lock without backoff, spinning until acquired. This method may be used for the
    /// first chain lock acquired in a transaction as an optimization, since backoff is unnecessary
    /// when no other chain locks are held.
    ///
    /// Asserts if a cycle is detected or if any chain locks are currently held.
    #[inline(always)]
    pub fn acquire_first_in_chain(&self, token: &ChainLockTransactionToken<T>) {
        let transaction = T::active_ref(token);
        transaction.assert_not_finalized();
        transaction.assert_num_locks_held(0);

        let tx_token = transaction.token();
        loop {
            match self.attempt_acquire_common(tx_token) {
                AttemptResult::Acquired => {
                    transaction.on_acquire(token);
                    return;
                }
                AttemptResult::Contended(observed) => {
                    core::hint::cold_path();
                    transaction.on_contention(token);

                    if cfg!(debug_assertions)
                        && Self::classify_observed(observed, tx_token) == Result::Cycle
                    {
                        panic_cycle_detected();
                    }
                    T::yield_cpu();
                }
            }
        }
    }

    /// Acquires the lock, spinning until acquired or returning failure because the caller should
    /// back off due to contention with a higher priority transaction. Returns `true` if the lock
    /// was acquired or `false` if the current transaction should back off. Asserts if a cycle is
    /// detected.
    #[inline(always)]
    #[must_use]
    pub fn acquire_or_backoff(&self, token: &ChainLockTransactionToken<T>) -> bool {
        let transaction = T::active_ref(token);
        transaction.assert_not_finalized();

        let tx_token = transaction.token();
        match self.attempt_acquire_common(tx_token) {
            AttemptResult::Acquired => {
                transaction.on_acquire(token);
                true
            }
            AttemptResult::Contended(observed) => {
                self.acquire_or_backoff_slow(observed, BorrowedToken::new(token))
            }
        }
    }

    /// Out-of-line contention loop for [`Self::acquire_or_backoff`].
    ///
    /// Takes [`BorrowedToken`] by value (zero-sized) rather than `&token` so callers do not pass a
    /// dummy pointer register or allocate a SafeStack slot while keeping the token's lifetime tied
    /// to the caller's borrow.
    #[cold]
    #[inline(never)]
    fn acquire_or_backoff_slow(&self, mut observed: Token, token: BorrowedToken<'_, T>) -> bool {
        let transaction = T::active_ref(&token);
        let tx_token = transaction.token();
        loop {
            transaction.on_contention(&token);

            let lock_result = Self::classify_observed(observed, tx_token);

            // If recording the backoff fails, the transaction owning the lock changed, which could
            // be either higher or lower priority than the current transaction. In that case, retry
            // the acquisition instead of returning false and unwinding the transaction.
            if lock_result == Result::Backoff
                && transaction.record_backoff_or_retry(
                    observed,
                    &self.state,
                    &self.contention_state,
                    &token,
                )
            {
                return false;
            }

            if cfg!(debug_assertions) && lock_result == Result::Cycle {
                panic_cycle_detected();
            }
            T::yield_cpu();

            match self.attempt_acquire_common(tx_token) {
                AttemptResult::Acquired => {
                    transaction.on_acquire(&token);
                    return true;
                }
                AttemptResult::Contended(next) => observed = next,
            }
        }
    }

    /// Acquires the lock, spinning until acquired or returning `Err` with [`Result::Backoff`] or
    /// [`Result::Cycle`]. Returns `Ok(())` if the lock was acquired or `Err(result)` if acquiring
    /// the lock failed.
    #[inline(always)]
    pub fn acquire_or_result(
        &self,
        token: &ChainLockTransactionToken<T>,
    ) -> core::result::Result<(), Result> {
        let transaction = T::active_ref(token);
        transaction.assert_not_finalized();

        let tx_token = transaction.token();
        match self.attempt_acquire_common(tx_token) {
            AttemptResult::Acquired => {
                transaction.on_acquire(token);
                Ok(())
            }
            AttemptResult::Contended(observed) => {
                self.acquire_or_result_slow(observed, BorrowedToken::new(token))
            }
        }
    }

    /// Out-of-line contention loop for [`Self::acquire_or_result`].
    ///
    /// Takes [`BorrowedToken`] by value for the same ABI and lifetime reasons as
    /// [`Self::acquire_or_backoff_slow`].
    #[cold]
    #[inline(never)]
    fn acquire_or_result_slow(
        &self,
        mut observed: Token,
        token: BorrowedToken<'_, T>,
    ) -> core::result::Result<(), Result> {
        let transaction = T::active_ref(&token);
        let tx_token = transaction.token();
        loop {
            transaction.on_contention(&token);

            let mut lock_result = Self::classify_observed(observed, tx_token);

            // If recording the backoff fails, the transaction owning the lock changed, which could
            // be either higher or lower priority than the current transaction. In that case, retry
            // the acquisition instead of failing and returning the result.
            if lock_result == Result::Backoff
                && !transaction.record_backoff_or_retry(
                    observed,
                    &self.state,
                    &self.contention_state,
                    &token,
                )
            {
                lock_result = Result::Retry;
            }

            if lock_result != Result::Retry {
                return Err(lock_result);
            }

            T::yield_cpu();

            match self.attempt_acquire_common(tx_token) {
                AttemptResult::Acquired => {
                    transaction.on_acquire(&token);
                    return Ok(());
                }
                AttemptResult::Contended(next) => observed = next,
            }
        }
    }

    /// Attempts to acquire the lock with default options (`AllowFinalized::No`,
    /// `RecordBackoff::Yes`). Returns `true` if the lock was acquired or `false` if acquiring the
    /// lock failed. Asserts if a cycle is detected.
    #[inline(always)]
    #[must_use]
    pub fn try_acquire(&self, token: &ChainLockTransactionToken<T>) -> bool {
        self.try_acquire_with_options(AllowFinalized::No, RecordBackoff::Yes, token)
    }

    /// Attempts to acquire the lock with the specified `allow_finalized` and `record_backoff`
    /// options. Returns `true` if the lock was acquired or `false` if acquiring the lock failed.
    /// Asserts if a cycle is detected.
    #[inline(always)]
    #[must_use]
    pub fn try_acquire_with_options(
        &self,
        allow_finalized: AllowFinalized,
        record_backoff: RecordBackoff,
        token: &ChainLockTransactionToken<T>,
    ) -> bool {
        let transaction = T::active_ref(token);
        if allow_finalized == AllowFinalized::No {
            transaction.assert_not_finalized();
        }

        let tx_token = transaction.token();
        match self.attempt_acquire_common(tx_token) {
            AttemptResult::Acquired => {
                transaction.on_acquire(token);
                true
            }
            AttemptResult::Contended(observed) => {
                if record_backoff == RecordBackoff::Yes {
                    self.try_acquire_with_options_slow(observed, BorrowedToken::new(token));
                } else {
                    // `on_contention` is a compile-time no-op when contention tracing is disabled,
                    // allowing `RecordBackoff::No` callers to avoid an out-of-line call.
                    core::hint::cold_path();
                    transaction.on_contention(token);
                    if cfg!(debug_assertions)
                        && Self::classify_observed(observed, tx_token) == Result::Cycle
                    {
                        panic_cycle_detected();
                    }
                }
                false
            }
        }
    }

    /// Out-of-line contention handler for [`Self::try_acquire_with_options`] when
    /// `RecordBackoff::Yes`.
    ///
    /// Takes [`BorrowedToken`] by value for the same ABI and lifetime reasons as
    /// [`Self::acquire_or_backoff_slow`].
    #[cold]
    #[inline(never)]
    fn try_acquire_with_options_slow(&self, observed: Token, token: BorrowedToken<'_, T>) {
        let transaction = T::active_ref(&token);
        let tx_token = transaction.token();
        transaction.on_contention(&token);

        let lock_result = Self::classify_observed(observed, tx_token);

        if lock_result == Result::Backoff {
            let _ = transaction.record_backoff_or_retry(
                observed,
                &self.state,
                &self.contention_state,
                &token,
            );
        }

        if cfg!(debug_assertions) && lock_result == Result::Cycle {
            panic_cycle_detected();
        }
    }

    /// Releases the lock.
    #[inline(always)]
    pub fn release(&self, token: &ChainLockTransactionToken<T>) {
        let transaction = T::active_ref(token);
        if cfg!(debug_assertions) {
            let tx_token = transaction.token();
            let lock_token = self.state.load(Ordering::Relaxed);
            if tx_token != lock_token {
                panic_release_mismatch(tx_token, lock_token);
            }
        }

        transaction.on_release(token);

        // The environment-specific contention backoff strategy may require a careful order of
        // operations for notifying backed-off contenders of the release and the actual lock
        // release operation to ensure that BOTH of the following properties hold:
        //
        // 1. Races between backing off and releasing the lock do not result in missed
        //    notifications.
        // 2. The contention state of the lock is not accessed after the lock is released to avoid
        //    use-after-free hazards.
        //
        // The following protocol ensures these properties hold:
        //
        // 1. The lock token is set to the maximum token value to temporarily prevent further
        //    updates to the contention state by new contenders, since the maximum token value is
        //    the lowest possible priority for a chain lock transaction.
        // 2. The lock contention state is sampled to determine which backed-off contenders to
        //    notify after the lock is released.
        // 3. The lock is released, allowing contenders to attempt to acquire the lock.
        // 4. Contenders that backed off prior to the lock release are notified.
        //
        // The environment-specific implementation of `release_and_notify` is responsible for
        // ensuring that steps 2 through 4 are implemented correctly, using the provided closure to
        // implement step 3.
        //
        // TODO(johngro): Look into relaxing the memory ordering being used here.  I
        // _think_ that we can perform this store to the lock's state using relaxed
        // semantics, but I'm not going to take that chance without having first built
        // a model and run it through CDSChecker.
        //
        self.state.store(Self::MAX_TOKEN, Ordering::Release);
        transaction.release_and_notify(
            &self.contention_state,
            || {
                self.state.store(Self::UNLOCKED_TOKEN, Ordering::Release);
            },
            token,
        );
    }

    /// Asserts in debug builds that the lock is held by the current transaction.
    #[inline(always)]
    pub fn assert_held(&self, token: &ChainLockTransactionToken<T>) {
        if cfg!(debug_assertions) {
            let transaction = T::active_ref(token);
            let tx_token = transaction.token();
            let lock_token = self.state.load(Ordering::Relaxed);
            if lock_token != tx_token {
                panic_assert_held(lock_token, tx_token);
            }
        }
    }

    /// Asserts in debug builds that the lock is held by the current transaction and must be
    /// released by the caller's scope.
    #[inline(always)]
    pub fn assert_acquired(&self, token: &ChainLockTransactionToken<T>) {
        self.assert_held(token);
    }

    /// Returns `true` if the lock is held by the current transaction.
    #[inline(always)]
    pub fn is_held(&self, token: &ChainLockTransactionToken<T>) -> bool {
        let transaction = T::active_ref(token);
        self.is_held_by_token(transaction.token())
    }

    /// Returns `true` if the lock's current state matches `tx_token` (`Relaxed` load).
    #[inline(always)]
    pub fn is_held_by_token(&self, tx_token: Token) -> bool {
        self.state.load(Ordering::Relaxed) == tx_token
    }

    /// Returns `true` if the lock is unlocked.
    #[inline(always)]
    pub fn is_unlocked(&self) -> bool {
        self.state.load(Ordering::Relaxed) == Self::UNLOCKED_TOKEN
    }

    /// Syncs the held token value of this lock with the current transaction token. Used for saving
    /// and restoring state in special circumstances that use reserved tokens.
    ///
    /// Asserts in debug builds that the lock is neither unlocked nor mid-release ([`Token::MAX`])
    /// and that the transition pairs a reserved token with a dynamic token, matching
    /// `ChainLockTransaction::replace_token`. Because the active transaction token has already
    /// been replaced when this is called, callers must still verify ownership against the prior
    /// token (via [`Self::assert_held`] or [`Self::assert_acquired`]) before switching transaction
    /// tokens to catch locks held by another transaction of the opposite token class.
    #[inline(always)]
    pub fn sync_token(&self, token: &ChainLockTransactionToken<T>) {
        let transaction = T::active_ref(token);
        let tx_token = transaction.token();
        if cfg!(debug_assertions) {
            let lock_token = self.state.load(Ordering::Relaxed);
            if !lock_token.is_valid()
                || lock_token == Self::MAX_TOKEN
                || lock_token.is_reserved() == tx_token.is_reserved()
            {
                panic_sync_token_invalid(lock_token, tx_token);
            }
        }
        self.state.store(tx_token, Ordering::Release);
    }

    /// Returns the currently stored [`Token`] of this lock with `Relaxed` memory ordering for
    /// testing.
    #[inline(always)]
    pub fn state_for_testing(&self) -> Token {
        self.state.load(Ordering::Relaxed)
    }

    /// Returns a shared reference to this lock's contention state for testing.
    #[inline(always)]
    pub fn contention_state_for_testing(&self) -> &T::ContentionState {
        &self.contention_state
    }

    /// Attempts a single uncontended acquire CAS, deferring priority classification to the
    /// contention path.
    #[inline(always)]
    fn attempt_acquire_common(&self, token: Token) -> AttemptResult {
        match self.state.compare_exchange(
            Self::UNLOCKED_TOKEN,
            token,
            Ordering::Acquire,
            Ordering::Acquire,
        ) {
            Ok(_) => AttemptResult::Acquired,
            Err(observed) => AttemptResult::Contended(observed),
        }
    }

    /// Classifies an observed non-unlocked lock token relative to the caller's transaction token.
    #[inline(always)]
    fn classify_observed(observed: Token, token: Token) -> Result {
        if observed > token {
            Result::Retry
        } else if observed < token {
            Result::Backoff
        } else {
            Result::Cycle
        }
    }
}

impl<T: Transaction> Default for ChainLock<T> {
    #[inline(always)]
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Transaction> Drop for ChainLock<T> {
    #[inline(always)]
    fn drop(&mut self) {
        if cfg!(debug_assertions) {
            let lock_token = self.state.load(Ordering::Relaxed);
            if lock_token != Self::UNLOCKED_TOKEN {
                panic_drop_locked(lock_token);
            }
        }
    }
}

/// Utility to simplify expressions where two chain locks need to be acquired with backoff.
/// Returns `true` if both locks were acquired or `false` if the current transaction needs to
/// back off.
#[inline(always)]
#[must_use]
pub fn acquire_both_or_backoff<T: Transaction>(
    first: &ChainLock<T>,
    second: &ChainLock<T>,
    token: &ChainLockTransactionToken<T>,
) -> bool {
    if first.acquire_or_backoff(token) {
        if second.acquire_or_backoff(token) {
            return true;
        }
        core::hint::cold_path();
        first.release(token);
    }
    false
}

// Verify layout equivalence with C++ `concurrent::ChainLock<Transaction>` for both 32-bit
// (`AtomicU32`, i.e., `ktl::atomic<cpu_mask_t>` in the kernel) and 64-bit (`AtomicU64`) contention
// states.
struct DummyTxU32;
impl Transaction for DummyTxU32 {
    type ContentionState = core::sync::atomic::AtomicU32;
    fn active() -> Option<NonNull<Self>> {
        None
    }
    fn active_ref(_: &ChainLockTransactionToken<Self>) -> &Self {
        unimplemented!()
    }
    fn yield_cpu() {}
    fn token(&self) -> Token {
        Token::UNLOCKED
    }
    fn assert_not_finalized(&self) {}
    fn assert_num_locks_held(&self, _: u32) {}
    fn on_acquire(&self, _: &ChainLockTransactionToken<Self>) {}
    fn on_release(&self, _: &ChainLockTransactionToken<Self>) {}
    fn on_contention(&self, _: &ChainLockTransactionToken<Self>) {}
    fn record_backoff_or_retry(
        &self,
        _: Token,
        _: &AtomicToken,
        _: &Self::ContentionState,
        _: &ChainLockTransactionToken<Self>,
    ) -> bool {
        true
    }
    fn release_and_notify<F: FnOnce()>(
        &self,
        _: &Self::ContentionState,
        do_release: F,
        _: &ChainLockTransactionToken<Self>,
    ) {
        do_release();
    }
}

struct DummyTxU64;
impl Transaction for DummyTxU64 {
    type ContentionState = core::sync::atomic::AtomicU64;
    fn active() -> Option<NonNull<Self>> {
        None
    }
    fn active_ref(_: &ChainLockTransactionToken<Self>) -> &Self {
        unimplemented!()
    }
    fn yield_cpu() {}
    fn token(&self) -> Token {
        Token::UNLOCKED
    }
    fn assert_not_finalized(&self) {}
    fn assert_num_locks_held(&self, _: u32) {}
    fn on_acquire(&self, _: &ChainLockTransactionToken<Self>) {}
    fn on_release(&self, _: &ChainLockTransactionToken<Self>) {}
    fn on_contention(&self, _: &ChainLockTransactionToken<Self>) {}
    fn record_backoff_or_retry(
        &self,
        _: Token,
        _: &AtomicToken,
        _: &Self::ContentionState,
        _: &ChainLockTransactionToken<Self>,
    ) -> bool {
        true
    }
    fn release_and_notify<F: FnOnce()>(
        &self,
        _: &Self::ContentionState,
        do_release: F,
        _: &ChainLockTransactionToken<Self>,
    ) {
        do_release();
    }
}

zr::static_assert!(size_of::<BorrowedToken<'_, DummyTxU32>>() == 0);
zr::static_assert!(align_of::<BorrowedToken<'_, DummyTxU32>>() == 1);

zr::static_assert!(size_of::<ChainLock<DummyTxU32>>() == 16);
zr::static_assert!(align_of::<ChainLock<DummyTxU32>>() == 8);
zr::static_assert!(offset_of!(ChainLock<DummyTxU32>, state) == 0);
zr::static_assert!(offset_of!(ChainLock<DummyTxU32>, contention_state) == 8);

zr::static_assert!(size_of::<ChainLock<DummyTxU64>>() == 16);
zr::static_assert!(align_of::<ChainLock<DummyTxU64>>() == 8);
zr::static_assert!(offset_of!(ChainLock<DummyTxU64>, state) == 0);
zr::static_assert!(offset_of!(ChainLock<DummyTxU64>, contention_state) == 8);

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};
    use core::mem::DropGuard;
    use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::boxed::Box;
    use std::rc::Rc;
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;
    use std::time::Duration;
    use std::vec::Vec;

    use super::*;
    use crate::chainlock_transaction::{
        Action, ChainLockTransaction as BaseChainLockTransaction, DONE, Option as TxOption,
        SelectAccounting, SelectTracing, StateOption, StateSaver, TransactionHooks,
        TransactionResult,
    };

    const DEBUG_ENABLED: bool = true;
    const TRACING_ENABLED: bool = true;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct CallsiteInfo {
        tag: &'static str,
    }

    const fn clt_tag(tag: &'static str) -> CallsiteInfo {
        CallsiteInfo { tag }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum Options {
        #[default]
        None,
        A,
        B,
    }

    const OPTION_NONE: TxOption<Options> = TxOption::new(Options::None);
    const OPTION_A: TxOption<Options> = TxOption::new(Options::A);
    const OPTION_B: TxOption<Options> = TxOption::new(Options::B);

    struct TestHooks;

    type ChainLockTransaction = BaseChainLockTransaction<TestHooks>;
    type ChainLockTransactionToken =
        crate::chainlock_transaction::ChainLockTransactionToken<ChainLockTransaction>;
    type ChainLock = super::ChainLock<ChainLockTransaction>;
    type ChainLockGuard<'a> = crate::chainlock_guard::ChainLockGuard<'a, ChainLockTransaction>;

    static RESERVED_TOKEN_ALLOCATOR: AtomicUsize = AtomicUsize::new(0);

    std::thread_local! {
        static LAST_CONTENTION_START_TICKS: Cell<i64> = const { Cell::new(0) };
        static LAST_CALLSITE_INFO: Cell<CallsiteInfo> = const {
            Cell::new(CallsiteInfo { tag: "" })
        };
        static ACTIVE_OPTION: Cell<Options> = const { Cell::new(Options::None) };
        static ACTIVE_TRANSACTION: Cell<Option<NonNull<ChainLockTransaction>>> = const {
            Cell::new(None)
        };
        static SIMULATED_TICKS: Cell<i64> = const { Cell::new(100) };
        static RECORD_BACKOFF_CALLS: Cell<u32> = const { Cell::new(0) };
        static RECORD_BACKOFF_HOOK: RefCell<Option<Box<dyn FnMut(Token) -> bool>>> = const {
            RefCell::new(None)
        };
        static YIELD_SIGNAL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    }

    // SAFETY: `ACTIVE_TRANSACTION` is stored in thread-local storage (`std::thread_local!`), and
    // `active()` returns the exact pointer most recently stored by `set_active()` on the current
    // thread.
    unsafe impl TransactionHooks for TestHooks {
        type ContentionState = AtomicU64;
        type CallsiteInfo = CallsiteInfo;
        type Accounting = SelectAccounting<DEBUG_ENABLED>;
        type Tracing = SelectTracing<TRACING_ENABLED, Self::CallsiteInfo>;
        type ExtraState = ();

        fn active() -> Option<NonNull<ChainLockTransaction>> {
            ACTIVE_TRANSACTION.with(Cell::get)
        }

        unsafe fn set_active(transaction: Option<NonNull<ChainLockTransaction>>) {
            ACTIVE_TRANSACTION.with(|cell| cell.set(transaction));
        }

        fn yield_cpu() {
            YIELD_SIGNAL.with(|cell| {
                if let Some(flag) = cell.borrow().as_ref() {
                    flag.store(true, Ordering::Release);
                }
            });
            thread::yield_now();
        }

        fn allocate_reserved_token() -> Token {
            let reserved_index = RESERVED_TOKEN_ALLOCATOR.fetch_add(1, Ordering::Relaxed);
            assert!((reserved_index as u64) < ChainLockTransaction::RESERVED_TOKEN_VALUES);
            ChainLockTransaction::reserved_token(reserved_index)
        }

        fn get_current_ticks() -> i64 {
            SIMULATED_TICKS.with(|cell| {
                let ticks = cell.get();
                cell.set(ticks + 1);
                ticks
            })
        }

        fn on_finalized(
            _transaction: &ChainLockTransaction,
            contention_start_ticks: i64,
            callsite_info: Self::CallsiteInfo,
        ) {
            LAST_CONTENTION_START_TICKS.with(|cell| cell.set(contention_start_ticks));
            LAST_CALLSITE_INFO.with(|cell| cell.set(callsite_info));
        }

        fn on_backoff(_transaction: &ChainLockTransaction) {}

        fn record_backoff_or_retry(
            _transaction: &ChainLockTransaction,
            observed_token: Token,
            _lock_state: &AtomicToken,
            _contention_state: &Self::ContentionState,
        ) -> bool {
            RECORD_BACKOFF_CALLS.with(|cell| cell.set(cell.get() + 1));
            RECORD_BACKOFF_HOOK.with(|cell| {
                if let Some(hook) = cell.borrow_mut().as_mut() {
                    return hook(observed_token);
                }
                true
            })
        }

        fn release_and_notify<F: FnOnce()>(
            _transaction: &ChainLockTransaction,
            _contention_state: &Self::ContentionState,
            do_release: F,
        ) {
            do_release();
        }
    }

    impl TestHooks {
        fn active_option() -> Options {
            ACTIVE_OPTION.with(Cell::get)
        }

        fn last_contention_start_ticks() -> i64 {
            LAST_CONTENTION_START_TICKS.with(Cell::get)
        }

        fn last_callsite_info() -> CallsiteInfo {
            LAST_CALLSITE_INFO.with(Cell::get)
        }

        fn record_backoff_calls() -> u32 {
            RECORD_BACKOFF_CALLS.with(Cell::get)
        }

        fn with_record_backoff_hook<F: FnMut(Token) -> bool + 'static>(
            hook: F,
        ) -> DropGuard<(), impl FnOnce(())> {
            RECORD_BACKOFF_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
            DropGuard::new((), |()| {
                RECORD_BACKOFF_HOOK.with(|cell| *cell.borrow_mut() = None);
            })
        }

        fn with_yield_signal(flag: Arc<AtomicBool>) -> DropGuard<(), impl FnOnce(())> {
            YIELD_SIGNAL.with(|cell| *cell.borrow_mut() = Some(flag));
            DropGuard::new((), |()| {
                YIELD_SIGNAL.with(|cell| *cell.borrow_mut() = None);
            })
        }
    }

    struct TestStateSaver {
        reset_on_drop: bool,
    }

    impl Drop for TestStateSaver {
        fn drop(&mut self) {
            if self.reset_on_drop {
                ACTIVE_OPTION.with(|cell| cell.set(Options::None));
            }
        }
    }

    // SAFETY: `TestHooks` backs `active()` with `std::thread_local!`, which has no extra
    // execution-context isolation preconditions on the current thread, and `relax` neither
    // unregisters `transaction` nor moves execution off the current thread.
    unsafe impl StateSaver<ChainLockTransaction> for TestStateSaver {
        fn relax(&mut self, _transaction: &ChainLockTransaction) {
            thread::yield_now();
        }
    }

    // SAFETY: `TestHooks` backs `active()` with `std::thread_local!` and requires no additional
    // execution-context isolation preconditions; `save_state` only updates `ACTIVE_OPTION`.
    unsafe impl StateOption<ChainLockTransaction> for Options {
        type Saver = TestStateSaver;

        fn save_state(&self) -> Self::Saver {
            match self {
                Options::None => TestStateSaver { reset_on_drop: false },
                Options::A => {
                    ACTIVE_OPTION.with(|cell| cell.set(Options::A));
                    TestStateSaver { reset_on_drop: true }
                }
                Options::B => {
                    ACTIVE_OPTION.with(|cell| cell.set(Options::B));
                    TestStateSaver { reset_on_drop: true }
                }
            }
        }
    }

    struct HelperShared<S> {
        lock: Mutex<S>,
        helper_condition: Condvar,
        test_condition: Condvar,
    }

    impl<S: Copy + PartialEq> HelperShared<S> {
        fn set_state_and_notify_helper(&self, state: S) {
            {
                let mut guard = self.lock.lock().unwrap();
                *guard = state;
            }
            self.helper_condition.notify_one();
        }

        fn wait_for_helper_state(&self, state: S) {
            let mut guard = self.lock.lock().unwrap();
            while *guard != state {
                guard = self.test_condition.wait(guard).unwrap();
            }
        }
    }

    struct Helper<S> {
        shared: Arc<HelperShared<S>>,
    }

    impl<S: Copy + PartialEq> Helper<S> {
        fn set_state_and_notify_test(&self, state: S) {
            {
                let mut guard = self.shared.lock.lock().unwrap();
                *guard = state;
            }
            self.shared.test_condition.notify_one();
        }

        fn wait_for_test_state(&self, state: S) {
            let mut guard = self.shared.lock.lock().unwrap();
            while *guard != state {
                guard = self.shared.helper_condition.wait(guard).unwrap();
            }
        }

        fn wait_for_test_states(&self, states: &[S]) -> S {
            let mut guard = self.shared.lock.lock().unwrap();
            while !states.contains(&*guard) {
                guard = self.shared.helper_condition.wait(guard).unwrap();
            }
            *guard
        }
    }

    struct HelperThread<S> {
        shared: Arc<HelperShared<S>>,
        helper_thread: Option<thread::JoinHandle<()>>,
    }

    impl<S: Copy + PartialEq + Send + 'static> HelperThread<S> {
        fn new<F>(initial: S, callable: F) -> Self
        where
            F: FnOnce(Helper<S>) + Send + 'static,
        {
            let shared = Arc::new(HelperShared {
                lock: Mutex::new(initial),
                helper_condition: Condvar::new(),
                test_condition: Condvar::new(),
            });
            let helper = Helper { shared: Arc::clone(&shared) };
            let handle = thread::spawn(move || callable(helper));
            Self { shared, helper_thread: Some(handle) }
        }

        fn set_state_and_notify_helper(&self, state: S) {
            self.shared.set_state_and_notify_helper(state);
        }

        fn wait_for_helper_state(&self, state: S) {
            self.shared.wait_for_helper_state(state);
        }
    }

    impl<S> Drop for HelperThread<S> {
        fn drop(&mut self) {
            if let Some(handle) = self.helper_thread.take() {
                handle.join().unwrap();
            }
        }
    }

    #[test]
    fn transaction_options() {
        assert_eq!(Options::None, TestHooks::active_option());

        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("TransactionOptions"),
            |_token| -> TransactionResult<()> {
                assert_eq!(Options::None, TestHooks::active_option());
                DONE.into()
            },
        );

        assert_eq!(Options::None, TestHooks::active_option());

        ChainLockTransaction::until_done(
            OPTION_A,
            clt_tag("TransactionOptions"),
            |_token| -> TransactionResult<()> {
                assert_eq!(Options::A, TestHooks::active_option());
                DONE.into()
            },
        );

        assert_eq!(Options::None, TestHooks::active_option());

        ChainLockTransaction::until_done(
            OPTION_B,
            clt_tag("TransactionOptions"),
            |_token| -> TransactionResult<()> {
                assert_eq!(Options::B, TestHooks::active_option());
                DONE.into()
            },
        );

        assert_eq!(Options::None, TestHooks::active_option());
    }

    #[test]
    fn transaction_return_value() {
        let mut value = Some(Box::new(42));
        let value_pointer: *const i32 = &**value.as_ref().unwrap();

        let return_value: Box<i32> = ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("TransactionOptions"),
            |_token| -> TransactionResult<Box<i32>> {
                TransactionResult::Value(value.take().unwrap())
            },
        );

        assert_eq!(&*return_value as *const i32, value_pointer);
        assert!(value.is_none());
    }

    #[test]
    fn uncontested_acquire() {
        let lock = ChainLock::new();

        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("UncontestedAcquire"),
            |token| -> TransactionResult<()> {
                assert!(!lock.is_held(token));
                assert!(lock.is_unlocked());

                lock.acquire_first_in_chain(token);

                assert!(lock.is_held(token));
                assert!(!lock.is_unlocked());
                assert_eq!(
                    lock.state_for_testing(),
                    ChainLockTransaction::active_ref(token).token()
                );

                lock.release(token);

                assert!(!lock.is_held(token));
                assert!(lock.is_unlocked());
                DONE.into()
            },
        );
    }

    #[test]
    fn cyclic_acquire() {
        let lock = ChainLock::new();
        let get_lock = || -> &ChainLock { &lock };

        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("CyclicAcquire"),
            |token| -> TransactionResult<()> {
                lock.acquire_first_in_chain(token);

                assert_eq!(Err(Result::Cycle), get_lock().acquire_or_result(token));

                lock.release(token);
                DONE.into()
            },
        );
    }

    #[test]
    fn contention_priority() {
        let locks = Arc::new((ChainLock::new(), ChainLock::new()));

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum State {
            Initial,
            HelperTransactionStarted,
            TestTransactionStarted,
        }

        let helper_locks = Arc::clone(&locks);
        let helper_thread = HelperThread::new(State::Initial, move |helper| {
            let (lock_a, lock_b) = &*helper_locks;
            ChainLockTransaction::until_done(
                OPTION_NONE,
                clt_tag("ContentionPriority helper"),
                |token| -> TransactionResult<()> {
                    let _guard = ChainLockGuard::new(lock_a, token);

                    helper.set_state_and_notify_test(State::HelperTransactionStarted);
                    helper.wait_for_test_state(State::TestTransactionStarted);

                    // Acquiring lock_b should spin until the lower priority transaction backs off.
                    let acquired = lock_b.acquire_or_backoff(token);
                    if acquired {
                        lock_b.release(token);
                    } else {
                        assert!(acquired);
                    }

                    DONE.into()
                },
            );
        });

        // Wait for the helper thread to start a transaction so it has higher priority.
        helper_thread.wait_for_helper_state(State::HelperTransactionStarted);

        let (lock_a, lock_b) = &*locks;
        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("ContentionPriority"),
            |token| -> TransactionResult<()> {
                let _guard = ChainLockGuard::new(lock_b, token);

                helper_thread.set_state_and_notify_helper(State::TestTransactionStarted);

                // The helper transaction should be higher priority than this transaction.
                assert!(lock_b.state_for_testing() > lock_a.state_for_testing());

                // Let the helper thread spin for a while waiting for lock_b to be released.
                thread::sleep(Duration::from_millis(50));

                if !lock_a.acquire_or_backoff(token) {
                    return Action::Backoff.into();
                }
                lock_a.release(token);

                DONE.into()
            },
        );

        // Verify contention tracing recorded the contention on the test thread.
        assert!(TestHooks::last_contention_start_ticks() > 0);
        assert_eq!(TestHooks::last_callsite_info(), clt_tag("ContentionPriority"));
    }

    struct TypeA {
        lock: ChainLock,
        value: i32,
    }

    impl TypeA {
        fn new(value: i32) -> Self {
            Self { lock: ChainLock::new(), value }
        }

        fn get_lock(&self) -> &ChainLock {
            &self.lock
        }

        fn compare(&self, other: &TypeB, token: &ChainLockTransactionToken) -> bool {
            self.get_lock().assert_held(token);
            other.get_lock().assert_held(token);
            self.value == other.value
        }
    }

    struct TypeB {
        lock: ChainLock,
        value: i32,
    }

    impl TypeB {
        fn new(value: i32) -> Self {
            Self { lock: ChainLock::new(), value }
        }

        fn get_lock(&self) -> &ChainLock {
            &self.lock
        }

        fn compare(&self, other: &TypeA, token: &ChainLockTransactionToken) -> bool {
            self.get_lock().assert_held(token);
            other.get_lock().assert_held(token);
            self.value == other.value
        }
    }

    #[test]
    fn cross_referencing_types() {
        let value_a = TypeA::new(0);
        let value_b = TypeB::new(0);

        let do_transaction = |token: &ChainLockTransactionToken| -> TransactionResult<()> {
            let _guard_a = ChainLockGuard::new(value_a.get_lock(), token);
            let mut guard_b = ChainLockGuard::defer(value_b.get_lock(), token);
            if !guard_b.acquire_or_backoff() {
                return Action::Backoff.into();
            }
            assert!(value_a.compare(&value_b, token));
            assert!(value_b.compare(&value_a, token));
            DONE.into()
        };

        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("CrossReferencingTypes"),
            do_transaction,
        );
    }

    #[test]
    fn guard_operations_and_acquire_both() {
        let lock_a = ChainLock::new();
        let lock_b = ChainLock::new();

        ChainLockTransaction::until_done(OPTION_NONE, clt_tag("GuardOps"), |token| {
            assert!(acquire_both_or_backoff(&lock_a, &lock_b, token));
            let guard_a = ChainLockGuard::adopt(&lock_a, token);
            let mut guard_b = ChainLockGuard::adopt(&lock_b, token);
            assert_eq!(ChainLockTransaction::active_ref(token).locks_held(), 2);

            // Transfer guard_a to a new guard via `take` and `from_taken`.
            let mut transferred_a = ChainLockGuard::from_taken(guard_a.take(), &lock_a);
            assert!(transferred_a.is_held());

            // Test `unguard` + manual release on lock_a.
            transferred_a.unguard();
            assert!(!transferred_a.is_held());
            lock_a.release(token);
            assert_eq!(ChainLockTransaction::active_ref(token).locks_held(), 1);

            // Explicitly release guard_b and re-acquire with `try_acquire_with`.
            guard_b.release();
            assert_eq!(ChainLockTransaction::active_ref(token).locks_held(), 0);
            assert!(guard_b.try_acquire_with(|l| l.try_acquire(token)));
            assert_eq!(ChainLockTransaction::active_ref(token).locks_held(), 1);

            DONE
        });
    }

    #[test]
    fn save_and_restore_state_and_restart() {
        let lock = ChainLock::new();
        let mut restarted = false;

        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("SaveRestoreAndRestart"),
            |token| -> TransactionResult<()> {
                if !restarted {
                    lock.acquire_first_in_chain(token);
                    ChainLockTransaction::finalize(token);
                    assert!(ChainLockTransaction::active_ref(token).is_finalized());

                    let original_token = ChainLockTransaction::active_ref(token).token();
                    let saved = ChainLockTransaction::save_state_and_use_reserved_token(token);
                    assert_eq!(saved.token(), original_token);
                    assert!(ChainLockTransaction::active_ref(token).token().is_reserved());

                    // Sync lock to the reserved token, then restore the original token and sync
                    // back.
                    lock.sync_token(token);
                    assert!(lock.state_for_testing().is_reserved());

                    // SAFETY: `saved` was created from the currently active transaction on this
                    // stack.
                    unsafe {
                        ChainLockTransaction::restore_state(saved);
                    }
                    assert_eq!(ChainLockTransaction::active_ref(token).token(), original_token);
                    lock.sync_token(token);
                    assert_eq!(lock.state_for_testing(), original_token);

                    lock.release(token);
                    restarted = true;
                    return Action::Restart.into();
                }

                assert!(!ChainLockTransaction::active_ref(token).is_finalized());
                DONE.into()
            },
        );
        assert!(restarted);
    }

    #[cfg(debug_assertions)]
    fn call_sync_token_with_state(initial: Token, use_reserved_tx: bool, tag: &'static str) {
        let lock = ChainLock::new();
        lock.state.store(initial, Ordering::Relaxed);
        // Reset before `ChainLock::drop` so unwinding from the expected panic does not abort.
        let _reset_lock =
            DropGuard::new(&lock, |l| l.state.store(Token::UNLOCKED, Ordering::Relaxed));
        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag(tag),
            |token| -> TransactionResult<()> {
                let _restore = use_reserved_tx.then(|| {
                    let saved = ChainLockTransaction::save_state_and_use_reserved_token(token);
                    DropGuard::new(saved, |saved| {
                        // SAFETY: `saved` was created from the active transaction pinned on this
                        // stack by `until_done`, and `_restore` drops before `until_done` exits.
                        unsafe { ChainLockTransaction::restore_state(saved) };
                    })
                });
                let tx_token = ChainLockTransaction::active_ref(token).token();
                assert_eq!(tx_token.is_reserved(), use_reserved_tx);
                assert_ne!(tx_token, initial);
                lock.sync_token(token);
                DONE.into()
            },
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "ChainLock::sync_token invalid token transition (lock token 0x0,")]
    fn sync_token_unlocked_panics() {
        // Use a reserved transaction token so `is_reserved()` differs from `Token::UNLOCKED` and
        // this specifically exercises the `!lock_token.is_valid()` check.
        call_sync_token_with_state(Token::UNLOCKED, true, "SyncTokenUnlocked");
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(
        expected = "ChainLock::sync_token invalid token transition (lock token 0xffffffffffffffff,"
    )]
    fn sync_token_max_token_panics() {
        // Use a reserved transaction token so `is_reserved()` differs from `Token::MAX` and this
        // specifically exercises the mid-release sentinel check.
        call_sync_token_with_state(Token::MAX, true, "SyncTokenMax");
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "ChainLock::sync_token invalid token transition")]
    fn sync_token_dynamic_to_dynamic_panics() {
        let foreign_dynamic = ChainLockTransaction::next_token();
        assert!(foreign_dynamic.is_valid() && !foreign_dynamic.is_reserved());
        call_sync_token_with_state(foreign_dynamic, false, "SyncTokenDynamicToDynamic");
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "ChainLock::sync_token invalid token transition")]
    fn sync_token_reserved_to_reserved_panics() {
        let foreign_reserved = TestHooks::allocate_reserved_token();
        assert!(foreign_reserved.is_reserved());
        call_sync_token_with_state(foreign_reserved, true, "SyncTokenReservedToReserved");
    }

    #[test]
    fn try_acquire_contended_record_backoff_options() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum State {
            Initial,
            LockHeld,
            Done,
        }

        let lock = Arc::new(ChainLock::new());
        let helper_lock = Arc::clone(&lock);
        let helper_thread = HelperThread::new(State::Initial, move |helper| {
            ChainLockTransaction::until_done(
                OPTION_NONE,
                clt_tag("TryAcquireContended helper"),
                |token| -> TransactionResult<()> {
                    let _guard = ChainLockGuard::new(&helper_lock, token);
                    helper.set_state_and_notify_test(State::LockHeld);
                    helper.wait_for_test_state(State::Done);
                    DONE.into()
                },
            );
        });

        helper_thread.wait_for_helper_state(State::LockHeld);
        let _notify_done = DropGuard::new(&helper_thread, |helper| {
            helper.set_state_and_notify_helper(State::Done);
        });

        // With `RecordBackoff::No`, contention against a higher-priority holder still fails and
        // records contention tracing, without calling `record_backoff_or_retry`.
        let calls_before_no = TestHooks::record_backoff_calls();
        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("TryAcquireNoRecordBackoff"),
            |token| -> TransactionResult<()> {
                assert!(!lock.try_acquire_with_options(
                    AllowFinalized::No,
                    RecordBackoff::No,
                    token,
                ));
                DONE.into()
            },
        );
        assert_eq!(TestHooks::record_backoff_calls(), calls_before_no);
        assert_eq!(TestHooks::last_callsite_info(), clt_tag("TryAcquireNoRecordBackoff"));

        // With `RecordBackoff::Yes`, contention against a higher-priority holder invokes
        // `record_backoff_or_retry`.
        let calls_before_yes = TestHooks::record_backoff_calls();
        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("TryAcquireRecordBackoff"),
            |token| -> TransactionResult<()> {
                assert!(!lock.try_acquire_with_options(
                    AllowFinalized::No,
                    RecordBackoff::Yes,
                    token,
                ));
                DONE.into()
            },
        );
        assert_eq!(TestHooks::record_backoff_calls(), calls_before_yes + 1);
        assert_eq!(TestHooks::last_callsite_info(), clt_tag("TryAcquireRecordBackoff"));

        // With `RecordBackoff::Yes` against a lower-priority holder (`Result::Retry`), contention
        // tracing is recorded without calling `record_backoff_or_retry`.
        let lower_lock = Arc::new(ChainLock::new());
        let calls_before_retry = TestHooks::record_backoff_calls();
        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("TryAcquireLowerPriorityHolder"),
            |token| -> TransactionResult<()> {
                let helper_lock = Arc::clone(&lower_lock);
                let lower_helper = HelperThread::new(State::Initial, move |helper| {
                    ChainLockTransaction::until_done(
                        OPTION_NONE,
                        clt_tag("TryAcquireLowerPriority helper"),
                        |helper_token| -> TransactionResult<()> {
                            let _guard = ChainLockGuard::new(&helper_lock, helper_token);
                            helper.set_state_and_notify_test(State::LockHeld);
                            helper.wait_for_test_state(State::Done);
                            DONE.into()
                        },
                    );
                });
                lower_helper.wait_for_helper_state(State::LockHeld);
                let _notify_lower_done = DropGuard::new(&lower_helper, |helper| {
                    helper.set_state_and_notify_helper(State::Done);
                });

                assert!(
                    lower_lock.state_for_testing()
                        > ChainLockTransaction::active_ref(token).token()
                );
                assert!(!lower_lock.try_acquire_with_options(
                    AllowFinalized::No,
                    RecordBackoff::Yes,
                    token,
                ));
                DONE.into()
            },
        );
        assert_eq!(TestHooks::record_backoff_calls(), calls_before_retry);
        assert_eq!(TestHooks::last_callsite_info(), clt_tag("TryAcquireLowerPriorityHolder"));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "ChainLock cycle detected")]
    fn try_acquire_no_record_backoff_cycle_panics() {
        let lock = ChainLock::new();
        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("TryAcquireNoRecordBackoffCycle"),
            |token| -> TransactionResult<()> {
                // Use a guard so unwinding releases `lock` cleanly before `ChainLock::drop`.
                let _guard = ChainLockGuard::new(&lock, token);
                let _ = lock.try_acquire_with_options(AllowFinalized::No, RecordBackoff::No, token);
                DONE.into()
            },
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "ChainLock cycle detected")]
    fn try_acquire_record_backoff_cycle_panics() {
        let lock = ChainLock::new();
        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("TryAcquireRecordBackoffCycle"),
            |token| -> TransactionResult<()> {
                // Use a guard so unwinding releases `lock` cleanly before `ChainLock::drop`.
                let _guard = ChainLockGuard::new(&lock, token);
                let _ =
                    lock.try_acquire_with_options(AllowFinalized::No, RecordBackoff::Yes, token);
                DONE.into()
            },
        );
    }

    #[test]
    fn acquire_or_result_contention() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum State {
            Initial,
            HelperTransactionStarted,
            TestTransactionStarted,
        }

        let locks = Arc::new((ChainLock::new(), ChainLock::new()));
        let helper_yielded = Arc::new(AtomicBool::new(false));
        let helper_exited = Arc::new(AtomicBool::new(false));
        let helper_locks = Arc::clone(&locks);
        let helper_yielded_clone = Arc::clone(&helper_yielded);
        let helper_exited_clone = Arc::clone(&helper_exited);
        let helper_thread = HelperThread::new(State::Initial, move |helper| {
            let _on_exit = DropGuard::new(helper_exited_clone, |exited| {
                exited.store(true, Ordering::Release);
            });
            let _yield_guard = TestHooks::with_yield_signal(helper_yielded_clone);
            let (lock_a, lock_b) = &*helper_locks;
            ChainLockTransaction::until_done(
                OPTION_NONE,
                clt_tag("AcquireOrResultContention helper"),
                |token| -> TransactionResult<()> {
                    let _guard_a = ChainLockGuard::new(lock_a, token);
                    helper.set_state_and_notify_test(State::HelperTransactionStarted);
                    helper.wait_for_test_state(State::TestTransactionStarted);

                    // Higher-priority helper spins in `acquire_or_result_slow` until the test
                    // thread backs off and releases `lock_b`.
                    assert_eq!(lock_b.acquire_or_result(token), Ok(()));
                    let _guard_b = ChainLockGuard::adopt(lock_b, token);
                    assert_eq!(ChainLockTransaction::active_ref(token).locks_held(), 2);
                    DONE.into()
                },
            );
            assert_eq!(
                TestHooks::last_callsite_info(),
                clt_tag("AcquireOrResultContention helper")
            );
        });

        helper_thread.wait_for_helper_state(State::HelperTransactionStarted);
        let _notify = DropGuard::new(&helper_thread, |helper| {
            helper.set_state_and_notify_helper(State::TestTransactionStarted);
        });

        let (lock_a, lock_b) = &*locks;
        let mut backed_off = false;
        ChainLockTransaction::until_done(
            OPTION_NONE,
            clt_tag("AcquireOrResultContention"),
            |token| -> TransactionResult<()> {
                let _guard_b = ChainLockGuard::new(lock_b, token);

                // Wait deterministically until the higher-priority helper enters
                // `acquire_or_result_slow` and yields on `lock_b` before backing off.
                if !backed_off {
                    helper_thread.set_state_and_notify_helper(State::TestTransactionStarted);
                    while !helper_yielded.load(Ordering::Acquire)
                        && !helper_exited.load(Ordering::Acquire)
                    {
                        thread::yield_now();
                    }
                    assert!(helper_yielded.load(Ordering::Acquire));
                }

                match lock_a.acquire_or_result(token) {
                    Ok(()) => {
                        let _guard_a = ChainLockGuard::adopt(lock_a, token);
                        assert_eq!(ChainLockTransaction::active_ref(token).locks_held(), 2);
                        DONE.into()
                    }
                    Err(Result::Backoff) => {
                        backed_off = true;
                        Action::Backoff.into()
                    }
                    Err(other) => panic!("unexpected acquire_or_result error: {other:?}"),
                }
            },
        );
        assert!(backed_off);
        assert_eq!(TestHooks::last_callsite_info(), clt_tag("AcquireOrResultContention"));
    }

    #[test]
    fn slow_retry_when_record_backoff_returns_false() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum State {
            Initial,
            Ready,
            Acquire,
            LockHeld,
            Release,
            Released,
        }

        // Exercises both `acquire_or_backoff_slow` and `acquire_or_result_slow` when
        // `record_backoff_or_retry` returns `false`:
        // 1. First call hands the lock off to a second higher-priority holder and returns `false`
        //    -> loop retries, re-CASes, refreshes `observed = next`, and passes the second
        //    holder's token to `record_backoff_or_retry`.
        // 2. Second call signals the second holder to release and returns `false` -> loop retries,
        //    acquires the lock, and calls `on_acquire`.
        for (use_result_api, tag) in [
            (false, clt_tag("SlowRetryAcquireOrBackoff")),
            (true, clt_tag("SlowRetryAcquireOrResult")),
        ] {
            let lock = Arc::new(ChainLock::new());
            let first_lock = Arc::clone(&lock);
            let first_helper = HelperThread::new(State::Initial, move |helper| {
                ChainLockTransaction::until_done(
                    OPTION_NONE,
                    clt_tag("SlowRetry first helper"),
                    |token| -> TransactionResult<()> {
                        let guard = ChainLockGuard::new(&first_lock, token);
                        helper.set_state_and_notify_test(State::LockHeld);
                        helper.wait_for_test_state(State::Release);
                        drop(guard);
                        helper.set_state_and_notify_test(State::Released);
                        DONE.into()
                    },
                );
            });

            first_helper.wait_for_helper_state(State::LockHeld);
            let _release_first_on_drop = DropGuard::new(&first_helper, |helper| {
                helper.set_state_and_notify_helper(State::Release);
            });
            let first_token = lock.state_for_testing();

            // Start the second helper's transaction before the test transaction so both helpers
            // have higher priority (smaller tokens) than the test transaction.
            let second_lock = Arc::clone(&lock);
            let second_helper = HelperThread::new(State::Initial, move |helper| {
                ChainLockTransaction::until_done(
                    OPTION_NONE,
                    clt_tag("SlowRetry second helper"),
                    |token| -> TransactionResult<()> {
                        helper.set_state_and_notify_test(State::Ready);
                        if helper.wait_for_test_states(&[State::Acquire, State::Release])
                            == State::Acquire
                        {
                            let guard = ChainLockGuard::new(&second_lock, token);
                            helper.set_state_and_notify_test(State::LockHeld);
                            helper.wait_for_test_state(State::Release);
                            drop(guard);
                            helper.set_state_and_notify_test(State::Released);
                        }
                        DONE.into()
                    },
                );
            });

            second_helper.wait_for_helper_state(State::Ready);
            let _release_second_on_drop = DropGuard::new(&second_helper, |helper| {
                helper.set_state_and_notify_helper(State::Release);
            });

            let second_token = Rc::new(Cell::new(Token::UNLOCKED));
            let observed_tokens = Rc::new(RefCell::new(Vec::new()));

            let first_shared = Arc::clone(&first_helper.shared);
            let second_shared = Arc::clone(&second_helper.shared);
            let hook_lock = Arc::clone(&lock);
            let hook_second_token = Rc::clone(&second_token);
            let hook_observed_tokens = Rc::clone(&observed_tokens);
            let mut hook_calls = 0u32;
            let _hook_guard = TestHooks::with_record_backoff_hook(move |observed| {
                hook_observed_tokens.borrow_mut().push(observed);
                hook_calls += 1;
                match hook_calls {
                    1 => {
                        // Switch to `second_helper` so the retry CAS observes a new holder token
                        // and the slow loop must refresh `observed = next`.
                        first_shared.set_state_and_notify_helper(State::Release);
                        first_shared.wait_for_helper_state(State::Released);
                        second_shared.set_state_and_notify_helper(State::Acquire);
                        second_shared.wait_for_helper_state(State::LockHeld);
                        hook_second_token.set(hook_lock.state_for_testing());
                        false
                    }
                    2 => {
                        // Release the lock and return `false` so the next CAS acquires the lock.
                        second_shared.set_state_and_notify_helper(State::Release);
                        second_shared.wait_for_helper_state(State::Released);
                        false
                    }
                    _ => panic!(
                        "unexpected record_backoff_or_retry call #{hook_calls}: {observed:?}"
                    ),
                }
            });

            let calls_before = TestHooks::record_backoff_calls();
            ChainLockTransaction::until_done(OPTION_NONE, tag, |token| -> TransactionResult<()> {
                if use_result_api {
                    assert_eq!(lock.acquire_or_result(token), Ok(()));
                } else {
                    assert!(lock.acquire_or_backoff(token));
                }
                let _guard = ChainLockGuard::adopt(&lock, token);
                assert_eq!(ChainLockTransaction::active_ref(token).locks_held(), 1);
                DONE.into()
            });

            let second_token = second_token.get();
            assert!(first_token.is_valid());
            assert!(first_token < second_token);
            assert_eq!(*observed_tokens.borrow(), [first_token, second_token]);
            assert_eq!(TestHooks::record_backoff_calls(), calls_before + 2);
            assert_eq!(TestHooks::last_callsite_info(), tag);
        }
    }
}
