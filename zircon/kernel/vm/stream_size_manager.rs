// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::kernel::event::AutounsignalEvent;
use crate::ksync_kernel::TrackedMutex;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};
use fbl::{
    DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode, Recyclable, RefPtr,
    ref_counted,
};
use ksync::{KMutex, KMutexGuard, LockToken, PhantomMutex, guarded};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;

/// Tag for the write queue in `StreamSizeManager`.
struct WriteQueueTag;

/// Tag for the read queue in `StreamSizeManager`.
struct ReadQueueTag;

/// The type of operation being managed by `StreamSizeManager`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationType {
    Write = 0,
    Read = 1,
    SetSize = 2,
    Append = 3,
}

/// `Operation` is a structure to ensure operations related to stream size are committed in order.
/// `Operation` is intended to be used as a stack-allocated structure.
///
/// Currently, an operation maps 1:1 with the thread it is executing on and thus, can be
/// considered owned by that thread.
///
/// Notes:
///  * The initialization, destruction, and immutable properties of this type are only
///    thread-compatible.
///  * The type must either be committed or cancelled before destruction. Otherwise, the destructor
///    will panic.
#[guarded]
#[repr(C)]
#[derive(DoublyLinkedListContainable)]
#[pin_data(PinnedDrop)]
pub struct Operation {
    #[pin]
    #[dll_node(tag = WriteQueueTag)]
    write_node: DoublyLinkedListNode<Operation>,

    #[pin]
    #[dll_node(tag = ReadQueueTag)]
    read_node: DoublyLinkedListNode<Operation>,

    #[pin]
    ready_event: AutounsignalEvent,

    #[mutex(StreamSizeManagerLockClass)]
    phantom_lock: KMutex<PhantomMutex>,

    parent: *const StreamSizeManager,

    #[guarded_by(phantom_lock)]
    valid: bool,

    #[guarded_by(phantom_lock)]
    op_type: OperationType,

    /// Holds the target size. For appends, this will only be valid once the operation is at the
    /// head of the queue.
    #[guarded_by(phantom_lock)]
    size: u64,

    /// Tracks any stream size updated this operation performed. This is used to ensure that an
    /// operation is not cancelled or shrunk beyond any published stream size updates.
    #[cfg(debug_assertions)]
    committed_stream_size: AtomicU64,
}

impl Operation {
    /// Constructs a `PinInit` initializer for `Operation`.
    pub fn init<'a>(
        parent: &'a StreamSizeManager,
    ) -> impl PinInit<Self, core::convert::Infallible> + 'a {
        pin_init!(Self {
            write_node: DoublyLinkedListNode::new(),
            read_node: DoublyLinkedListNode::new(),
            ready_event <- AutounsignalEvent::init_unsignaled(),
            phantom_lock: KMutex::new(PhantomMutex),
            parent: parent as *const StreamSizeManager,
            valid: false.into(),
            op_type: OperationType::Read.into(),
            size: 0.into(),
            #[cfg(debug_assertions)]
            committed_stream_size: AtomicU64::new(0),
        })
    }

    /// Returns a reference to the parent stream size manager's mutex lock.
    #[inline]
    pub fn lock(&self) -> &KMutex<StreamSizeManagerLockClass, TrackedMutex> {
        // SAFETY: `self.parent` points to a live, pinned `StreamSizeManager` that outlives this
        // operation because the operation holds a reference/borrow to its parent.
        unsafe { (*self.parent).lock() }
    }

    /// Returns a reference to the parent `StreamSizeManager` while holding the manager's lock.
    #[inline]
    fn parent_locked<'a>(
        &self,
        _token: &LockToken<'a, StreamSizeManagerLockClass>,
    ) -> &'a StreamSizeManager {
        // SAFETY: `self.parent` points to a live `StreamSizeManager` initialized during
        // `Operation::init`. The caller holds the manager's lock as proven by the lock token with
        // lifetime `'a`.
        unsafe { &*self.parent }
    }

    /// Indicates whether the operation is valid.
    #[inline]
    pub fn is_valid_locked(&self, token: &LockToken<'_, StreamSizeManagerLockClass>) -> bool {
        // SAFETY: The caller holds the parent `StreamSizeManager`'s lock represented by `token`.
        unsafe { *self.guard_phantom_lock(token).valid() }
    }

    /// Resets validity of the operation. This operation is private as it is assumed to only be
    /// called when it is correct to do so by the StreamSizeManager.
    #[inline]
    fn reset(&self, token: &mut LockToken<'_, StreamSizeManagerLockClass>) {
        // SAFETY: The caller holds the parent `StreamSizeManager`'s lock represented by `token`.
        unsafe {
            *self.guard_phantom_lock_mut(token).valid_mut() = false;
        }
    }

    fn initialize(
        &self,
        parent: *const StreamSizeManager,
        size: u64,
        op_type: OperationType,
        token: &mut LockToken<'_, StreamSizeManagerLockClass>,
    ) {
        // SAFETY: The caller holds the parent `StreamSizeManager`'s lock represented by `token`.
        debug_assert!(!unsafe { *self.guard_phantom_lock(token).valid() });
        debug_assert!(core::ptr::eq(self.parent, parent));

        // SAFETY: The caller holds the parent `StreamSizeManager`'s lock represented by `token`.
        let mut guard = unsafe { self.guard_phantom_lock_mut(token) };
        *guard.valid_mut() = true;
        *guard.size_mut() = size;
        *guard.op_type_mut() = op_type;
    }

    /// Gets the operation's type while holding the parent lock.
    #[inline]
    pub fn get_type_locked(
        &self,
        token: &LockToken<'_, StreamSizeManagerLockClass>,
    ) -> OperationType {
        // SAFETY: The caller holds the parent `StreamSizeManager`'s lock represented by `token`.
        unsafe { *self.guard_phantom_lock(token).op_type() }
    }

    /// Gets the stream size that the operation will expand to once it is completed.
    ///
    /// Note:
    ///  * This may only be called on a valid operation.
    ///  * This must only be called when holding the parent `StreamSizeManager` lock.
    pub fn get_size_locked(&self, token: &LockToken<'_, StreamSizeManagerLockClass>) -> u64 {
        // SAFETY: The caller holds the parent `StreamSizeManager`'s lock represented by `token`.
        let guard = unsafe { self.guard_phantom_lock(token) };
        debug_assert!(*guard.valid());
        // Reading the size for `Append` operations should only occur after it's been initialized.
        debug_assert!(*guard.op_type() != OperationType::Append || *guard.size() > 0);

        *guard.size()
    }

    /// Shrinks the size of the operation.
    ///
    /// Only size shrinks are allowed, since the concurrency of other operations are gated on the
    /// largest potential size of operations in front of it.
    ///
    /// Note:
    ///  * This may only be called on a valid operation.
    ///  * This must only be called when holding the parent `StreamSizeManager` lock.
    ///  * The `new_size` passed in must be greater than 0.
    ///  * The `new_size` passed in must be less than or equal to the current size.
    ///  * This must only be called for `OperationType::Append` and `OperationType::Write` ops.
    pub fn shrink_size_locked(
        &self,
        token: &mut LockToken<'_, StreamSizeManagerLockClass>,
        new_size: u64,
    ) {
        // SAFETY: The caller holds the parent `StreamSizeManager`'s lock represented by `token`.
        let mut guard = unsafe { self.guard_phantom_lock_mut(token) };
        debug_assert!(*guard.valid());
        // If `new_size` is 0, the operation should be cancelled instead.
        debug_assert!(new_size > 0);
        // This function may only be called on expanding stream write operations.
        assert!(
            *guard.op_type() == OperationType::Append || *guard.op_type() == OperationType::Write
        );
        assert!(new_size <= *guard.size());
        #[cfg(debug_assertions)]
        debug_assert!(new_size >= self.committed_stream_size.load(Ordering::Relaxed));

        *guard.size_mut() = new_size;
    }

    /// Commits the operation's effects on the stream size and dequeues it.
    ///
    /// Only `OperationType::SetSize` updates `stream_size` here. Expanding `Write` and `Append`
    /// operations must already have published size growth up to the operation's final size via
    /// [`Operation::update_stream_size_from_progress`] (shrinking `self` via
    /// [`Operation::shrink_size_locked`] if fewer bytes were transferred) before committing.
    ///
    /// Note:
    ///  * This may only be called on a valid operation.
    ///  * This must only be called when holding the parent `StreamSizeManager` lock.
    pub fn commit_locked(&self, token: &mut LockToken<'_, StreamSizeManagerLockClass>) {
        debug_assert!(self.is_valid_locked(token));
        self.parent_locked(token).commit_and_dequeue_operation_locked(self, token);
    }

    /// Cancels the operation and does not commit any changes to the stream size.
    ///
    /// Note:
    ///  * This may only be called on a valid operation.
    ///  * This must only be called when holding the parent `StreamSizeManager` lock.
    pub fn cancel_locked(&self, token: &mut LockToken<'_, StreamSizeManagerLockClass>) {
        debug_assert!(self.is_valid_locked(token));
        #[cfg(debug_assertions)]
        debug_assert!(self.committed_stream_size.load(Ordering::Relaxed) == 0);
        self.parent_locked(token).dequeue_operation_locked(self, token);
    }

    #[cfg(debug_assertions)]
    fn debug_assert_valid_progress(&self, new_stream_size: u64) {
        // In the original C++ implementation, `Operation`'s fields (`valid_`, `type_`, `size_`)
        // were plain member variables without `TA_GUARDED` annotations, while thread-safety
        // annotations (`TA_REQ(lock())`) were placed only on mutating or querying methods.
        // `UpdateStreamSizeFromProgress` was intentionally unannotated because it executes on the
        // thread performing the streaming write without holding the `StreamSizeManager` lock.
        // Because `Operation` is stack-allocated on and owned 1:1 by the executing thread, that
        // thread could safely inspect its own `valid_`, `type_`, and `size_` without a lock.
        //
        // In Rust, these fields are wrapped in `KCell` guarded by `phantom_lock` so that other
        // threads traversing queues in `StreamSizeManager` can only inspect them while holding the
        // lock. On the operation's owning thread, no concurrent writes to `valid`, `op_type`, or
        // `size` can occur during streaming I/O. Therefore, we can construct a temporary
        // `LockToken` using `unsafe { LockToken::new() }` solely to inspect these fields for debug
        // assertions.
        //
        // SAFETY: `update_stream_size_from_progress` is only called by the thread that owns this
        // stack-allocated `Operation`. No other thread modifies `valid`, `op_type`, or `size`, and
        // the constructed `LockToken` does not escape this function scope.
        let token = unsafe { LockToken::<StreamSizeManagerLockClass>::new() };
        let guard = unsafe { self.guard_phantom_lock(&token) };
        debug_assert!(*guard.valid());
        let op_type = *guard.op_type();
        debug_assert!(op_type == OperationType::Write || op_type == OperationType::Append);
        debug_assert!(new_stream_size <= *guard.size());
    }

    /// Updates the stream size when progress is made from an expanding `Write` or `Append`
    /// operation. Callers of expanding `Write` and `Append` operations must publish all stream size
    /// growth via this method (shrinking the operation via [`Operation::shrink_size_locked`] if
    /// fewer bytes are transferred) before calling [`Operation::commit_locked`], which does not
    /// modify `stream_size` for `Write` or `Append`. Once this has been called it is invalid to
    /// call `cancel_locked` or to call `shrink_size_locked` with a size less than the stream size
    /// provided here.
    ///
    /// Note:
    ///  * This may only be called on a valid `Append` or `Write` operation.
    ///  * The stream size must be larger than the current stream size.
    pub fn update_stream_size_from_progress(&self, new_stream_size: u64) {
        // SAFETY: `self.parent` points to a live `StreamSizeManager` instance. Atomic updates
        // to `stream_size` handle internal thread synchronization.
        let parent = unsafe { &*self.parent };
        #[cfg(debug_assertions)]
        self.debug_assert_valid_progress(new_stream_size);
        debug_assert!(new_stream_size > parent.get_stream_size());
        #[cfg(debug_assertions)]
        self.committed_stream_size.store(new_stream_size, Ordering::Relaxed);
        parent.set_stream_size(new_stream_size);
    }
}

#[pinned_drop]
impl PinnedDrop for Operation {
    fn drop(self: Pin<&mut Self>) {
        let me = unsafe { self.get_unchecked_mut() };
        debug_assert!(
            !*me.valid.get_inner_mut(),
            "Operation destructed without cancelling or committing!"
        );
    }
}

/// `StreamSizeManager` is a struct that helps coordinate multiple, potentially concurrent changes
/// to a VMO's stream size without needing to serialize the I/O of those operations. This is done by
/// maintaining queues of outstanding operations, allowing concurrent execution of the operations,
/// and then committing the stream size effects of those operations in a particular order. This idea
/// is similar to the re-order buffer in Tomasulo's algorithm.
///
/// There are 2 ordering queues: the read queue and the write queue. Both queues hold their
/// respective namesake operations as well as shrink operations.
///
/// Read operations are permitted to read up to the smallest outstanding stream size, which can be
/// found as the minimum of the current stream size and all shrink operations. Upon completion,
/// reads will always commit without blocking behind other operations.
///
/// Write operations may extend stream size. Upon completion, a write will block until it is the
/// head of the write queue if the smallest outstanding stream size is less than its target size.
///
/// Set size operations are treated differently, depending on whether the operation will expand or
/// shrink the stream size. When expanding, set size ops are treated as write operations of the same
/// target size (see above). When shrinking, set size ops are treated as shrink operations and will
/// block until it is the head if any read or write operations that operate beyond the target size
/// are queued in front of the set size.
#[guarded]
#[ref_counted]
#[derive(Recyclable)]
#[pin_data]
#[repr(C)]
pub struct StreamSizeManager {
    #[pin]
    #[mutex]
    lock: KMutex<TrackedMutex>,

    // These queues are usually very shallow, unless stream clients call many operations
    // concurrently.
    #[pin]
    #[guarded_by(lock)]
    write_q: DoublyLinkedList<*mut Operation, WriteQueueTag>,

    #[pin]
    #[guarded_by(lock)]
    read_q: DoublyLinkedList<*mut Operation, ReadQueueTag>,

    // `stream_size` is not guarded by a lock because the queues above maintain that only one
    // operation can ever be mutating `stream_size` at any given point.
    //
    // Accessing this value should be done via `get_stream_size` and `set_stream_size`.
    stream_size: AtomicU64,
}

// SAFETY: `StreamSizeManager`'s intrusive `write_q` and `read_q` lists are guarded by `lock`,
// its reference count and `stream_size` are atomic, and queued `Operation` pointers are only
// dereferenced under `lock` and unlinked before destruction.
unsafe impl Send for StreamSizeManager {}
// SAFETY: Concurrent access through `&StreamSizeManager` synchronizes `write_q` and `read_q` via
// `lock`, `stream_size` via `AtomicU64`, and the reference count via `RefCounted`.
unsafe impl Sync for StreamSizeManager {}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<StreamSizeManager>;
    let _ = assert_send_sync::<RefPtr<StreamSizeManager>>;
};

impl StreamSizeManager {
    /// Create a `StreamSizeManager` with its initial stream size set to `stream_size`.
    pub fn create(stream_size: u64) -> Result<RefPtr<Self>, Status> {
        fbl::pin_make_ref_counted!(Self {
            lock <- KMutex::init(),
            write_q <- ksync::KCell::pin_init(DoublyLinkedList::new()),
            read_q <- ksync::KCell::pin_init(DoublyLinkedList::new()),
            stream_size: AtomicU64::new(stream_size),
        })
        .map_err(|_: kalloc::AllocError| Status::NO_MEMORY)
    }

    /// Returns a reference to the stream size manager's mutex lock.
    #[inline]
    pub fn lock(&self) -> &KMutex<StreamSizeManagerLockClass, TrackedMutex> {
        &self.lock
    }

    /// Returns the current stream size.
    pub fn get_stream_size(&self) -> u64 {
        // Loads from the operation the stream size must be ordered with the acquire ordering to
        // ensure that all memory operations from the VMO (i.e. reads) after the load are not
        // reordered before reading the stream size. Otherwise, reads from the VMO before acquiring
        // stream size may not see data that was written to the VMO just before stream size was
        // updated (via `SetStreamSize`).
        self.stream_size.load(Ordering::Acquire)
    }

    /// Updates the stream size to a new value.
    ///
    /// Note that this function should only be called by internal functions, as stream size should
    /// only be modified by one operation at a time. This is enforced by the queues.
    fn set_stream_size(&self, new_stream_size: u64) {
        // Stores to the stream size must be ordered with release ordering to ensure that all memory
        // operations (i.e. writes) to the VMO are visible *before* updating stream size. Readers
        // must see valid data in the VMO if the region being read is within stream size. See
        // `GetStreamSize` as well.
        self.stream_size.store(new_stream_size, Ordering::Release);
    }

    fn push_write_queue_locked(
        &self,
        token: &mut LockToken<'_, StreamSizeManagerLockClass>,
        op: &Operation,
    ) {
        // SAFETY: The caller holds `self.lock` represented by `token`.
        let mut guard = unsafe { self.guard_lock_mut(token) };
        // SAFETY: `op` is pinned for the duration of the operation and inserted into `write_q`.
        unsafe {
            guard.write_q_mut().push_back_raw(core::ptr::from_ref(op).cast_mut());
        }
    }

    fn push_read_queue_locked(
        &self,
        token: &mut LockToken<'_, StreamSizeManagerLockClass>,
        op: &Operation,
    ) {
        // SAFETY: The caller holds `self.lock` represented by `token`.
        let mut guard = unsafe { self.guard_lock_mut(token) };
        // SAFETY: `op` is pinned for the duration of the operation and inserted into `read_q`.
        unsafe {
            guard.read_q_mut().push_back_raw(core::ptr::from_ref(op).cast_mut());
        }
    }

    fn dequeue_write_queue_locked(
        &self,
        token: &mut LockToken<'_, StreamSizeManagerLockClass>,
        op: &Operation,
    ) {
        // SAFETY: The caller holds `self.lock` represented by `token`.
        let mut guard = unsafe { self.guard_lock_mut(token) };
        Self::dequeue_from_list::<WriteQueueTag>(guard.write_q_mut(), op);
    }

    fn dequeue_read_queue_locked(
        &self,
        token: &mut LockToken<'_, StreamSizeManagerLockClass>,
        op: &Operation,
    ) {
        // SAFETY: The caller holds `self.lock` represented by `token`.
        let mut guard = unsafe { self.guard_lock_mut(token) };
        Self::dequeue_from_list::<ReadQueueTag>(guard.read_q_mut(), op);
    }

    /// Marks and registers the beginning of a read operation.
    ///
    /// Returns the maximum size of the stream that should be read.
    pub fn begin_read_locked(
        &self,
        token: &mut LockToken<'_, StreamSizeManagerLockClass>,
        target_size: u64,
        op: &Operation,
    ) -> u64 {
        // Allow reads up to the smallest outstanding size.
        // Other concurrent, in-flight operations may or may not complete before this read, so it
        // is okay to be more conservative here and only read up to the guaranteed valid region.
        let mut stream_size_limit = self.get_stream_size();
        {
            // SAFETY: The caller holds `self.lock` represented by `token`.
            let guard = unsafe { self.guard_lock(token) };
            for item in guard.read_q().iter() {
                if item.get_type_locked(token) == OperationType::SetSize {
                    stream_size_limit =
                        core::cmp::min(item.get_size_locked(token), stream_size_limit);
                }
            }
        }
        stream_size_limit = core::cmp::min(target_size, stream_size_limit);

        op.initialize(self, stream_size_limit, OperationType::Read, token);
        self.push_read_queue_locked(token, op);

        stream_size_limit
    }

    /// Marks and registers the beginning of a write operation.
    ///
    /// If the write results in an expansion of the stream size, returns the previous stream size
    /// from which the write expands. The gap from the previous stream size to where the write
    /// begins likely needs to be zeroed out.
    ///
    /// Notes:
    ///  * This function may block until other conflicting operations complete.
    ///  * This function may drop and reacquire the lock guarded by `guard`.
    pub fn begin_write_locked(
        &self,
        guard: &mut Pin<&mut KMutexGuard<'_, StreamSizeManagerLockClass, TrackedMutex>>,
        target_size: u64,
        op: &Operation,
    ) -> Option<u64> {
        let mut prev_stream_size = None;

        op.initialize(self, target_size, OperationType::Write, guard.as_mut().token_mut());
        self.push_write_queue_locked(guard.as_mut().token_mut(), op);

        // Check if there are any set size operations in front of this that sets the stream size
        // smaller than `target_size`. `op` was just pushed to the back of the write queue while
        // holding the lock, so skipping the tail visits every operation in front of it.
        let mut block_due_to_set = false;
        for item in self.guard_lock_from_guard(guard).write_q().reverse_iter().skip(1) {
            if item.get_type_locked(guard.token()) == OperationType::SetSize
                && item.get_size_locked(guard.token()) < target_size
            {
                block_due_to_set = true;
                break;
            }
        }

        // If this write can potentially create a scenario where it expands stream, block until it
        // is the head of the queue.
        if block_due_to_set || target_size > self.get_stream_size() {
            self.block_until_head_locked(guard, op);

            // Must re-read the stream size here, since `block_until_head_locked` would have dropped
            // the lock, and stream size may have been modified by the operations in front of this
            // one.
            let cur_stream_size = self.get_stream_size();
            if target_size > cur_stream_size {
                prev_stream_size = Some(cur_stream_size);
            }
        }

        prev_stream_size
    }

    /// Marks and registers the beginning of an append operation.
    ///
    /// Notes:
    ///  * This function may block until other conflicting operations complete.
    ///  * This function may drop and reacquire the lock guarded by `guard`.
    ///  * `append_size` must be greater than 0.
    pub fn begin_append_locked(
        &self,
        guard: &mut Pin<&mut KMutexGuard<'_, StreamSizeManagerLockClass, TrackedMutex>>,
        append_size: usize,
        op: &Operation,
    ) -> Result<(), Status> {
        debug_assert!(append_size > 0);

        // Temporarily initialize an `Append` operation with zero size until the size is known.
        op.initialize(self, 0, OperationType::Append, guard.as_mut().token_mut());
        self.push_write_queue_locked(guard.as_mut().token_mut(), op);

        // Block until head if there are any of the following operations preceding this one:
        //   * Appends or writes that exceed the current stream size.
        //   * Set size
        //
        // Effectively, this checks for any stream size modifying operations.
        let mut should_block = false;

        // It's okay to read the stream size once here, since the lock is held. This means that
        // stream size can only be increased if the front-most stream size modifying operation is
        // an expanding write or append. Not re-reading stream size and seeing a potentially smaller
        // stream size here is valid, since it will only pessimize (i.e. blocking until head) this
        // operation for a very small number of cases within an extremely narrow timing window.
        // There are no correctness issues with pessimization. Since the pessimizing case is so
        // rare, prefer reading once over continuously re-reading the atomic in a loop.
        let mut cur_stream_size = self.get_stream_size();

        // `op` was just pushed to the back of the write queue while holding the lock, so skipping
        // the tail visits every operation in front of it.
        for item in self.guard_lock_from_guard(guard).write_q().reverse_iter().skip(1) {
            let item_op_type = item.get_type_locked(guard.token());
            if item_op_type == OperationType::SetSize
                || item_op_type == OperationType::Append
                || (item_op_type == OperationType::Write
                    && item.get_size_locked(guard.token()) > cur_stream_size)
            {
                should_block = true;
                break;
            }
        }

        if should_block {
            self.block_until_head_locked(guard, op);

            // Must re-read the stream size here, since `block_until_head_locked` would have dropped
            // the lock, and stream size may have been modified by the operations in front of this
            // one.
            cur_stream_size = self.get_stream_size();
        }

        // Using the previously read stream size. In the case where this operation blocked until
        // it was the head, stream size was re-read with the lock held and with this operation at
        // the head of the queue (no other stream size mutating operations can proceed before this).
        // In all other cases, the previous loop verified that no stream size mutating operations
        // are in front of this operation.
        let Some(new_size) = cur_stream_size.checked_add(append_size as u64) else {
            // Dequeue operation since this change should not be committed.
            self.dequeue_operation_locked(op, guard.as_mut().token_mut());
            return Err(Status::OUT_OF_RANGE);
        };
        // SAFETY: `guard` holds the parent `StreamSizeManager`'s lock.
        unsafe {
            *op.guard_phantom_lock_mut(guard.as_mut().token_mut()).size_mut() = new_size;
        }

        Ok(())
    }

    /// Marks and registers the beginning of an operation to set the stream size to a target size.
    ///
    /// Note that this function may drop and reacquire the lock guarded by `guard`.
    pub fn begin_set_stream_size_locked(
        &self,
        guard: &mut Pin<&mut KMutexGuard<'_, StreamSizeManagerLockClass, TrackedMutex>>,
        target_size: u64,
        op: &Operation,
    ) {
        op.initialize(self, target_size, OperationType::SetSize, guard.as_mut().token_mut());
        self.push_write_queue_locked(guard.as_mut().token_mut(), op);
        self.push_read_queue_locked(guard.as_mut().token_mut(), op);

        // Block until head if there are any of the following operations preceding this one:
        //   * Appends or writes that exceed either the current stream size or the target size.
        //      - If it exceeds the current stream size, the overlap is in the region in which the
        //        set size will zero content and the write will commit data.
        //      - If it exceeds the target size, the overlap is in the region in which the set size
        //        will invalidate pages/data and the write will commit data.
        //   * Reads that are reading at or beyond target size.
        //   * Set size
        let mut should_block = false;

        // It's okay to read the stream size once here, since the lock is held. This means that
        // stream size can only be increased if the front-most stream size modifying operation is
        // an expanding write or append. Not re-reading stream size and seeing a potentially smaller
        // stream size here is valid, since it will only pessimize (i.e. blocking until head) this
        // operation for a very small number of cases within an extremely narrow timing window.
        // There are no correctness issues with pessimization. Since the pessimizing case is so
        // rare, prefer reading once over continuously re-reading the atomic in a loop.
        let cur_stream_size = self.get_stream_size();

        // `op` was just pushed to the back of both queues while holding the lock, so skipping the
        // tail visits every operation in front of it.
        for item in self.guard_lock_from_guard(guard).write_q().reverse_iter().skip(1) {
            let item_op_type = item.get_type_locked(guard.token());
            if item_op_type == OperationType::SetSize
                || item_op_type == OperationType::Append
                || (item_op_type == OperationType::Write
                    && item.get_size_locked(guard.token())
                        > core::cmp::min(cur_stream_size, target_size))
            {
                should_block = true;
                break;
            }
        }

        if !should_block {
            for item in self.guard_lock_from_guard(guard).read_q().reverse_iter().skip(1) {
                if item.get_type_locked(guard.token()) == OperationType::Read
                    && item.get_size_locked(guard.token()) > target_size
                {
                    should_block = true;
                    break;
                }
            }
        }

        if should_block {
            self.block_until_head_locked(guard, op);
        }
    }

    /// Blocks until the provided operation is at the head of the queue.
    ///
    /// Note that this function will drop the lock guarded by `guard` while blocking and
    /// reacquires the lock after.
    fn block_until_head_locked(
        &self,
        guard: &mut Pin<&mut KMutexGuard<'_, StreamSizeManagerLockClass, TrackedMutex>>,
        op: &Operation,
    ) {
        debug_assert!(core::ptr::eq(op.parent, self));

        if op.write_node.in_container() {
            while op.is_valid_locked(guard.token()) {
                let guard_lock = self.guard_lock_from_guard(guard);
                let is_front =
                    guard_lock.write_q().front().map(|f| core::ptr::eq(f, op)).unwrap_or(false);
                if is_front {
                    break;
                }
                guard.as_mut().call_unlocked(|| {
                    let _ = op.ready_event.wait_infinite();
                });
            }
        }

        if op.read_node.in_container() {
            while op.is_valid_locked(guard.token()) {
                let guard_lock = self.guard_lock_from_guard(guard);
                let is_front =
                    guard_lock.read_q().front().map(|f| core::ptr::eq(f, op)).unwrap_or(false);
                if is_front {
                    break;
                }
                guard.as_mut().call_unlocked(|| {
                    let _ = op.ready_event.wait_infinite();
                });
            }
        }
    }

    fn commit_and_dequeue_operation_locked(
        &self,
        op: &Operation,
        token: &mut LockToken<'_, StreamSizeManagerLockClass>,
    ) {
        if !op.is_valid_locked(token) {
            debug_assert!(!op.write_node.in_container());
            debug_assert!(!op.read_node.in_container());
            return;
        }

        match op.get_type_locked(token) {
            op_type @ (OperationType::Write | OperationType::Append) => {
                #[cfg(not(debug_assertions))]
                let _ = op_type;

                // Expanding `Write` and `Append` operations advance `stream_size` incrementally via
                // `Operation::update_stream_size_from_progress` as bytes are transferred into the
                // VMO (and shrink `op` if fewer bytes are transferred), while non-expanding `Write`
                // operations do not modify `stream_size`.
                #[cfg(debug_assertions)]
                {
                    let op_size = op.get_size_locked(token);
                    debug_assert!(self.get_stream_size() >= op_size);

                    // `Relaxed` suffices because `committed_stream_size` is only written and read
                    // by the operation's owning thread.
                    let committed = op.committed_stream_size.load(Ordering::Relaxed);
                    if op_type == OperationType::Append {
                        debug_assert!(committed == op_size);
                    } else {
                        debug_assert!(committed == 0 || committed == op_size);
                    }
                }
            }
            OperationType::SetSize => {
                self.set_stream_size(op.get_size_locked(token));
            }
            OperationType::Read => {
                // No-op
            }
        }

        self.dequeue_operation_locked(op, token);
        debug_assert!(!op.write_node.in_container());
        debug_assert!(!op.read_node.in_container());
    }

    /// Dequeues an `Operation`. This must only be called internally, once an `Operation` is
    /// committed or cancelled.
    fn dequeue_operation_locked(
        &self,
        op: &Operation,
        token: &mut LockToken<'_, StreamSizeManagerLockClass>,
    ) {
        debug_assert!(op.is_valid_locked(token));
        debug_assert!(core::ptr::eq(op.parent, self));

        match op.get_type_locked(token) {
            OperationType::Write | OperationType::Append => {
                debug_assert!(op.write_node.in_container());
                self.dequeue_write_queue_locked(token, op);
            }
            OperationType::Read => {
                debug_assert!(op.read_node.in_container());
                self.dequeue_read_queue_locked(token, op);
            }
            OperationType::SetSize => {
                debug_assert!(op.read_node.in_container());
                debug_assert!(op.write_node.in_container());
                self.dequeue_write_queue_locked(token, op);
                self.dequeue_read_queue_locked(token, op);
            }
        }

        // Just in case, signal the ready event of `op` in case another thread is blocking on it.
        //
        // Note that this should never usually occur, since only the owning thread of the operation
        // should be blocking or dequeueing.
        op.ready_event.signal();
        op.reset(token);
        debug_assert!(!op.write_node.in_container());
        debug_assert!(!op.read_node.in_container());
    }

    fn dequeue_from_list<Tag>(
        mut list: Pin<&mut DoublyLinkedList<*mut Operation, Tag>>,
        op: &Operation,
    ) where
        Operation: DoublyLinkedListContainable<Operation, Tag>,
    {
        let is_head = list.front().map(|f| core::ptr::eq(f, op)).unwrap_or(false);

        // SAFETY: `op` is guaranteed to be contained within `list`.
        unsafe {
            let _ = list.as_mut().erase(op);
        }

        // If the current operation was at the head of the list, signal to the next operation
        // that it should wake to complete its task after this one finishes dequeueing.
        if is_head && let Some(next_op) = list.front() {
            next_op.ready_event.signal();
        }
    }
}

// C FFI exports for C++ callers

/// Recycles a `StreamSizeManager` raw pointer when its reference count drops to zero.
///
/// # Safety
///
/// `stream_size_manager` must be a non-null, valid pointer to a `StreamSizeManager` previously
/// created by Rust.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_stream_size_manager_recycle(
    stream_size_manager: *mut StreamSizeManager,
) {
    // SAFETY: Caller guarantees `stream_size_manager` is a valid pointer whose refcount reached
    // zero.
    unsafe {
        StreamSizeManager::recycle(NonNull::new_unchecked(stream_size_manager));
    }
}

#[cfg(ktest)]
/// Unit tests for `StreamSizeManager`.
#[unittest::suite(name = "stream_size_manager")]
mod tests {
    use super::{Operation, StreamSizeManager};
    use crate::kernel::loop_limiter::LoopLimiter;
    use crate::kernel::thread::{
        DEFAULT_PRIORITY, create_with_priority, sleep_relative, r#yield as thread_yield,
    };
    use crate::platform_rs::timer::{DurationMono, InstantMono};
    use core::ffi::{c_int, c_void};
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use fbl::RefPtr;
    use unittest::{assert_ok, expect_eq, expect_false, expect_true, unwrap_ok};

    /// Tests creating a StreamSizeManager and querying its initial size.
    #[test]
    fn create_and_get_size() {
        let ssm = unwrap_ok!(StreamSizeManager::create(1024));
        expect_eq!(ssm.get_stream_size(), 1024);
    }

    /// Tests begin_read_locked and committing a read operation.
    #[test]
    fn read_operation() {
        let ssm = unwrap_ok!(StreamSizeManager::create(2048));
        pin_init::stack_pin_init!(let op = Operation::init(&ssm));

        ksync::lock!(let mut guard = ssm.lock().lock());
        let limit = ssm.begin_read_locked(guard.as_mut().token_mut(), 4096, &op);
        expect_eq!(limit, 2048);
        expect_true!(op.is_valid_locked(guard.token()));
        expect_eq!(op.get_size_locked(guard.token()), 2048);

        op.commit_locked(guard.as_mut().token_mut());
        expect_false!(op.is_valid_locked(guard.token()));
        expect_eq!(ssm.get_stream_size(), 2048);
    }

    /// Tests begin_write_locked, shrinking the operation size, and committing.
    #[test]
    fn write_and_shrink_operation() {
        let ssm = unwrap_ok!(StreamSizeManager::create(100));
        pin_init::stack_pin_init!(let op = Operation::init(&ssm));

        ksync::lock!(let mut guard = ssm.lock().lock());
        let prev = ssm.begin_write_locked(&mut guard, 500, &op);
        expect_true!(prev == Some(100));
        expect_true!(op.is_valid_locked(guard.token()));
        expect_eq!(op.get_size_locked(guard.token()), 500);

        op.update_stream_size_from_progress(300);
        op.shrink_size_locked(guard.as_mut().token_mut(), 300);
        expect_eq!(op.get_size_locked(guard.token()), 300);

        op.commit_locked(guard.as_mut().token_mut());
        expect_false!(op.is_valid_locked(guard.token()));
        expect_eq!(ssm.get_stream_size(), 300);
    }

    /// Tests shrinking an expanding write operation to `<= initial_size` without progress updates.
    #[test]
    fn write_and_shrink_to_initial_size_without_progress() {
        let ssm = unwrap_ok!(StreamSizeManager::create(100));
        pin_init::stack_pin_init!(let op = Operation::init(&ssm));

        ksync::lock!(let mut guard = ssm.lock().lock());
        let prev = ssm.begin_write_locked(&mut guard, 500, &op);
        expect_true!(prev == Some(100));

        op.shrink_size_locked(guard.as_mut().token_mut(), 80);
        expect_eq!(op.get_size_locked(guard.token()), 80);

        op.commit_locked(guard.as_mut().token_mut());
        expect_false!(op.is_valid_locked(guard.token()));
        expect_eq!(ssm.get_stream_size(), 100);
    }

    /// Tests cancelling a write operation.
    #[test]
    fn write_cancel_operation() {
        let ssm = unwrap_ok!(StreamSizeManager::create(100));
        pin_init::stack_pin_init!(let op = Operation::init(&ssm));

        ksync::lock!(let mut guard = ssm.lock().lock());
        let _prev = ssm.begin_write_locked(&mut guard, 500, &op);
        expect_true!(op.is_valid_locked(guard.token()));

        op.cancel_locked(guard.as_mut().token_mut());
        expect_false!(op.is_valid_locked(guard.token()));
        expect_eq!(ssm.get_stream_size(), 100);
    }

    /// Tests begin_append_locked and committing an append operation.
    #[test]
    fn append_operation() {
        let ssm = unwrap_ok!(StreamSizeManager::create(100));
        pin_init::stack_pin_init!(let op = Operation::init(&ssm));

        ksync::lock!(let mut guard = ssm.lock().lock());
        assert_ok!(ssm.begin_append_locked(&mut guard, 50, &op));
        expect_true!(op.is_valid_locked(guard.token()));
        expect_eq!(op.get_size_locked(guard.token()), 150);

        op.update_stream_size_from_progress(150);
        op.commit_locked(guard.as_mut().token_mut());
        expect_false!(op.is_valid_locked(guard.token()));
        expect_eq!(ssm.get_stream_size(), 150);
    }

    /// Tests begin_set_stream_size_locked and committing a set size operation.
    #[test]
    fn set_stream_size_operation() {
        let ssm = unwrap_ok!(StreamSizeManager::create(100));
        pin_init::stack_pin_init!(let op = Operation::init(&ssm));

        ksync::lock!(let mut guard = ssm.lock().lock());
        ssm.begin_set_stream_size_locked(&mut guard, 50, &op);
        expect_true!(op.is_valid_locked(guard.token()));
        expect_eq!(op.get_size_locked(guard.token()), 50);

        op.commit_locked(guard.as_mut().token_mut());
        expect_false!(op.is_valid_locked(guard.token()));
        expect_eq!(ssm.get_stream_size(), 50);
    }

    /// Tests updating stream size as progress is made during a write operation.
    #[test]
    fn update_progress() {
        let ssm = unwrap_ok!(StreamSizeManager::create(100));
        pin_init::stack_pin_init!(let op = Operation::init(&ssm));

        ksync::lock!(let mut guard = ssm.lock().lock());
        let _prev = ssm.begin_write_locked(&mut guard, 500, &op);

        op.update_stream_size_from_progress(250);
        expect_eq!(ssm.get_stream_size(), 250);

        op.update_stream_size_from_progress(500);
        expect_eq!(ssm.get_stream_size(), 500);

        op.commit_locked(guard.as_mut().token_mut());
        expect_eq!(ssm.get_stream_size(), 500);
    }

    /// Tests concurrent progress updates racing against non-expanding write commits.
    #[test]
    fn concurrent_progress_and_non_expanding_write_commits() {
        const INITIAL_SIZE: u64 = 100;
        const MAX_TARGET_SIZE: u64 = u64::MAX / 2;
        const NUM_WRITERS: usize = 2;

        struct SharedState {
            ssm: RefPtr<StreamSizeManager>,
            commits: AtomicU64,
            done: AtomicBool,
            regressed: AtomicBool,
        }

        extern "C" fn non_expanding_writer(arg: *mut c_void) -> c_int {
            // SAFETY: `arg` points to `state` on the test thread's stack, which outlives this
            // worker thread because the test asserts `worker.join(InstantMono::INFINITE).is_ok()`
            // before `state` goes out of scope.
            let state = unsafe { &*arg.cast::<SharedState>() };

            while !state.done.load(Ordering::Relaxed) && !state.regressed.load(Ordering::Relaxed) {
                pin_init::stack_pin_init!(let op = Operation::init(&state.ssm));
                ksync::lock!(let mut guard = state.ssm.lock().lock());
                if state.ssm.begin_write_locked(&mut guard, 50, &op).is_some() {
                    state.regressed.store(true, Ordering::Relaxed);
                }
                op.commit_locked(guard.as_mut().token_mut());
                state.commits.fetch_add(1, Ordering::Relaxed);
            }
            0
        }

        let ssm = unwrap_ok!(StreamSizeManager::create(INITIAL_SIZE));
        pin_init::stack_pin_init!(let op_expand = Operation::init(&ssm));
        {
            ksync::lock!(let mut guard = ssm.lock().lock());
            expect_true!(
                ssm.begin_write_locked(&mut guard, MAX_TARGET_SIZE, &op_expand)
                    == Some(INITIAL_SIZE)
            );
        }

        let state = SharedState {
            ssm: ssm.clone(),
            commits: AtomicU64::new(0),
            done: AtomicBool::new(false),
            regressed: AtomicBool::new(false),
        };

        let workers: [_; NUM_WRITERS] = core::array::from_fn(|_| {
            // SAFETY: `non_expanding_writer` is a valid C entry point, and `state` outlives each
            // worker thread because all workers are joined below (with `assert!`) before `state` is
            // dropped.
            let worker = unsafe {
                create_with_priority(
                    c"ssm-non-expanding-writer".as_ptr(),
                    non_expanding_writer,
                    core::ptr::from_ref(&state).cast_mut().cast(),
                    DEFAULT_PRIORITY,
                )
            }
            .unwrap();

            // SAFETY: `worker` was just created and has not been resumed or joined yet.
            unsafe {
                worker.resume();
            }
            worker
        });

        // Wait until at least one worker commit has executed before starting the bounded race
        // window so scheduling delay (or a single-CPU target) cannot skip the race.
        while state.commits.load(Ordering::Relaxed) == 0 {
            thread_yield();
        }

        let mut progress = INITIAL_SIZE;
        let mut limiter = LoopLimiter::<1024>::with_duration(DurationMono::from_millis(50));
        while !limiter.exceeded() && progress < MAX_TARGET_SIZE {
            progress += 1;
            op_expand.update_stream_size_from_progress(progress);
            libarch::r#yield();
            if ssm.get_stream_size() != progress {
                state.regressed.store(true, Ordering::Relaxed);
                break;
            }
        }

        state.done.store(true, Ordering::Relaxed);

        for worker in workers {
            // SAFETY:
            // * `worker` was created above without detaching, forgetting, or prior join, and only
            //   this loop joins it.
            // * The current test thread is not `worker`, holds no `&Thread` reference to `worker`,
            //   and does not use `worker` after `join` returns `Ok`.
            // * Blocking is permitted here: no `worker` lock, `Thread::get_list_lock()`, spinlock,
            //   or active `ChainLockTransaction` is held.
            let join_status = unsafe { worker.join(InstantMono::INFINITE) };
            assert!(join_status.is_ok(), "failed to join worker thread: {join_status:?}");
        }

        {
            ksync::lock!(let mut guard = ssm.lock().lock());
            if ssm.get_stream_size() < progress {
                op_expand.update_stream_size_from_progress(progress);
            }
            if progress < MAX_TARGET_SIZE {
                op_expand.shrink_size_locked(guard.as_mut().token_mut(), progress);
            }
            op_expand.commit_locked(guard.as_mut().token_mut());
        }

        expect_false!(state.regressed.load(Ordering::Relaxed));
        expect_true!(state.commits.load(Ordering::Relaxed) > 0);
        expect_eq!(ssm.get_stream_size(), progress);
    }

    /// Polls `cond` until it returns `true` or `timeout` elapses, sleeping 1ms between checks.
    fn poll_until(timeout: DurationMono, mut cond: impl FnMut() -> bool) -> bool {
        let mut limiter = LoopLimiter::<1>::with_duration(timeout);
        loop {
            if cond() {
                return true;
            }
            if limiter.exceeded() {
                return false;
            }
            let _ = sleep_relative(DurationMono::from_millis(1));
        }
    }

    /// Verifies that a shrinking `SetSize` queued behind both an active read and an active write
    /// re-blocks cleanly without leaving `ready_event` latched signaled after the first queue
    /// drains.
    fn test_set_stream_size_blocks_after_first_queue_drains(drain_write_first: bool) -> bool {
        let run = unittest::subtest!(|| {
            const INITIAL_SIZE: u64 = 4096;

            struct SharedState {
                ssm: RefPtr<StreamSizeManager>,
                completed: AtomicBool,
            }

            extern "C" fn set_size_worker(arg: *mut c_void) -> c_int {
                // SAFETY: `arg` points to `state` on the test thread's stack, which outlives this
                // worker because the test joins this thread before `state` goes out of scope.
                let state = unsafe { &*arg.cast::<SharedState>() };

                pin_init::stack_pin_init!(let op_set = Operation::init(&state.ssm));
                ksync::lock!(let mut guard = state.ssm.lock().lock());
                state.ssm.begin_set_stream_size_locked(&mut guard, 0, &op_set);
                op_set.commit_locked(guard.as_mut().token_mut());
                state.completed.store(true, Ordering::Release);
                0
            }

            let ssm = unwrap_ok!(StreamSizeManager::create(INITIAL_SIZE));
            let state = SharedState { ssm: ssm.clone(), completed: AtomicBool::new(false) };

            // SAFETY: `set_size_worker` is a valid C entry point, and `state` outlives `worker`
            // because `worker` is unconditionally joined below before `state` is dropped.
            let worker = unwrap_ok!(unsafe {
                create_with_priority(
                    c"ssm-set-size-worker".as_ptr(),
                    set_size_worker,
                    core::ptr::from_ref(&state).cast_mut().cast(),
                    DEFAULT_PRIORITY,
                )
            });

            pin_init::stack_pin_init!(let op_read = Operation::init(&ssm));
            pin_init::stack_pin_init!(let op_write = Operation::init(&ssm));

            {
                ksync::lock!(let mut guard = ssm.lock().lock());
                let limit =
                    ssm.begin_read_locked(guard.as_mut().token_mut(), INITIAL_SIZE, &op_read);
                expect_eq!(limit, INITIAL_SIZE);
                let prev = ssm.begin_write_locked(&mut guard, INITIAL_SIZE, &op_write);
                expect_true!(prev.is_none());
            }

            // SAFETY: `worker` was just created and has not been resumed or joined yet.
            unsafe {
                worker.resume();
            }

            // Wait until `worker` has queued `op_set` behind `op_read` and `op_write` and blocked.
            let queued = poll_until(DurationMono::from_seconds(5), || {
                ksync::lock!(let guard = ssm.lock().lock());
                let ssm_guard = ssm.guard_lock_from_guard(&guard);
                ssm_guard.read_q().back().is_some_and(|op| !core::ptr::eq(op, &*op_read))
            });
            expect_true!(queued);

            let initially_blocked = poll_until(DurationMono::from_seconds(5), || {
                // SAFETY: `worker` is live and unjoined (joined unconditionally below), and
                // neither `worker`'s lock nor any `ChainLockTransaction` is held here.
                unsafe { worker.is_blocked() }
            });
            expect_true!(initially_blocked);
            expect_false!(state.completed.load(Ordering::Acquire));

            // Drain the first queue while keeping the other queue blocked. This signals
            // `op_set.ready_event`; with an `AutounsignalEvent`, `worker` wakes, checks the
            // remaining queue, and sleeps again with `ready_event` unsignaled instead of
            // busy-spinning.
            {
                ksync::lock!(let mut guard = ssm.lock().lock());
                if drain_write_first {
                    op_write.commit_locked(guard.as_mut().token_mut());
                } else {
                    op_read.commit_locked(guard.as_mut().token_mut());
                }
            }

            let reblocked_unsignaled = poll_until(DurationMono::from_seconds(1), || {
                // SAFETY: `worker` is live and unjoined (joined unconditionally below), and
                // neither `worker`'s lock nor any `ChainLockTransaction` is held here.
                if !unsafe { worker.is_blocked() } {
                    return false;
                }
                let is_signaled = {
                    ksync::lock!(let guard = ssm.lock().lock());
                    let ssm_guard = ssm.guard_lock_from_guard(&guard);
                    let op_set = if drain_write_first {
                        ssm_guard.read_q().back().filter(|&op| !core::ptr::eq(op, &*op_read))
                    } else {
                        ssm_guard.write_q().back().filter(|&op| !core::ptr::eq(op, &*op_write))
                    };
                    op_set.is_none_or(|op| op.ready_event.is_signaled())
                };
                // Re-check `is_blocked` after dropping `ssm.lock()` so a transient mutex wait is
                // not mistaken for sleeping on `ready_event`.
                // SAFETY: `worker` is live and unjoined (joined unconditionally below), and
                // neither `worker`'s lock nor any `ChainLockTransaction` is held here.
                !is_signaled && unsafe { worker.is_blocked() }
            });
            expect_true!(reblocked_unsignaled);
            expect_false!(state.completed.load(Ordering::Acquire));

            // Drain the remaining blocker so `worker` can finish and be joined cleanly.
            {
                ksync::lock!(let mut guard = ssm.lock().lock());
                if drain_write_first {
                    op_read.commit_locked(guard.as_mut().token_mut());
                } else {
                    op_write.commit_locked(guard.as_mut().token_mut());
                }
            }

            // SAFETY:
            // * `worker` was created above without detaching, forgetting, or prior join, and is
            //   joined only once here.
            // * The current test thread is not `worker`, holds no `&Thread` reference to `worker`,
            //   and does not use `worker` after `join` returns `Ok`.
            // * Blocking is permitted here: no `worker` lock, `Thread::get_list_lock()`, spinlock,
            //   or active `ChainLockTransaction` is held.
            let join_status = unsafe { worker.join(InstantMono::INFINITE) };
            assert!(join_status.is_ok(), "failed to join worker thread: {join_status:?}");
            expect_true!(state.completed.load(Ordering::Acquire));
            expect_eq!(ssm.get_stream_size(), 0);
        });
        run()
    }

    /// Tests that `SetSize` re-blocks cleanly on `read_q` after `write_q` finishes first.
    #[test]
    fn set_stream_size_blocks_after_write_queue_drains() {
        expect_true!(test_set_stream_size_blocks_after_first_queue_drains(true));
    }

    /// Tests that `SetSize` re-blocks cleanly on `write_q` after `read_q` finishes first.
    #[test]
    fn set_stream_size_blocks_after_read_queue_drains() {
        expect_true!(test_set_stream_size_blocks_after_first_queue_drains(false));
    }
}
