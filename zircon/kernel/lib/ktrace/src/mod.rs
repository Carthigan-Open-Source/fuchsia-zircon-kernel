// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num, max_num_cpus};
use crate::kernel::deferred_deleter::{DeferredDeleteGuard, DeferredDeleteScope};
use crate::kernel::mp::{self, MpIpiTarget, cpu_num_to_mask, sync_exec};
use crate::kernel::thread::{FxtRef, ThreadPtr, current_get};
use crate::kernel::types::BOOT_CPU_ID;
pub use crate::kernel::types::Koid;
use crate::percpu_writer::{Buffer, Reservation};
pub use crate::platform_rs::timer::InstantBootTicks;
use crate::platform_rs::timer::{ticks_per_second, timer_current_boot_ticks};
use crate::user_copy::UserOutPtr;
use boot_options::BootOptions;
use core::convert::Infallible;
use core::ffi::CStr;
use core::mem::{ManuallyDrop, MaybeUninit};
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use core::{fmt, ptr, slice};
use debug::dprintf;
use fbl::NameArray;
#[doc(hidden)]
pub use fxt_layout::EventType;
use fxt_layout::{
    ArgumentHeader, ArgumentType, ContextSwitchRecordHeader, EventRecordHeader,
    KernelObjectRecordHeader, MAGIC_RECORD_HEADER, RecordHeader, RecordType, StringRecordHeader,
    StringRefHeader, ThreadWakeupRecordHeader,
};
#[cfg(ktest)]
pub use fxt_layout::{
    ArgumentHeader as TestArgumentHeader, ArgumentType as TestArgumentType,
    EventRecordHeader as TestEventRecordHeader, RecordHeader as TestRecordHeader,
    RecordType as TestRecordType,
};
use kalloc::Box;
// Also reaches the tests through their `use super::super::*`.
use kalloc::prelude::*;
pub use kstring::interned_string::InternedString;
pub use kstring::{declare_interned_string, intern_string};
use lazy_init::LazyInit;
use pin_init::{PinInit, pin_init};
#[cfg(ktest)]
pub use zircon_internal::ktrace::KTRACE_GRP_POWER as TEST_KTRACE_GRP_POWER;
use zircon_internal::ktrace::*;
use zx_status::Status;
use zx_types::ZX_OBJ_TYPE_THREAD;

mod macros;
pub(crate) use macros::*;

#[cfg(ktest)]
mod tests;

/// Special KOID signifying the lack of an associated process or job.
const NO_PROCESS_KOID: u64 = 0;

/// Maximum number of FXT arguments per record (`4`-bit `arg_count` field).
const MAX_ARGS: usize = 15;

/// Maximum FXT standard record size in 64-bit words (`12`-bit `record_size` field).
const MAX_RECORD_WORDS: usize = 0xfff;

/// Maximum FXT inline string byte length (`15`-bit length field).
const MAX_INLINE_STRING_LEN: usize = 0x7fff;

/// Maximum FXT blob argument byte length (`12`-bit `size_words` field minus 1 header word).
const MAX_BLOB_LEN: usize = (MAX_RECORD_WORDS - 1) * 8;

/// Strips TBI top-byte tags from user-accessible `aarch64` addresses before passing them to
/// `soft_fault_in_range` / `VmAspace`, while leaving kernel addresses untouched so invalid
/// kernel-address pointers still fast-fail.
#[inline]
fn untagged_user_vaddr(ptr: UserOutPtr<u8>) -> usize {
    let va = ptr.as_ptr().addr();
    #[cfg(target_arch = "aarch64")]
    if crate::arch_rs::vm::is_user_accessible(va) {
        return crate::arch_rs::vm::detag_ptr(va);
    }
    va
}

/// Converts the `ktrace.bufsize` boot option (in MiB) to total byte capacity, returning
/// `Err(u32::MAX)` if `bufsize_mib * 1 MiB` overflows `u32`.
#[inline]
const fn bufsize_mib_to_bytes(bufsize_mib: u32) -> Result<u32, u32> {
    match bufsize_mib.checked_mul(1 << 20) {
        Some(bytes) => Ok(bytes),
        None => Err(u32::MAX),
    }
}

/// Metadata for a statically defined `kernel:*` trace category.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct Category {
    name: &'static str,
    mask: u32,
    id: CategoryId,
}

impl Category {
    /// Returns the interned FXT string entry for this category's name.
    #[inline]
    fn label(&self) -> &'static InternedString {
        CATEGORY_LABELS[self.id as usize]
    }
}

macro_rules! declare_categories {
    ($(($ident:ident, $name:literal, $mask:expr)),+ $(,)?) => {
        #[allow(non_camel_case_types)]
        #[derive(Debug, Clone, Copy)]
        #[repr(u8)]
        enum CategoryId {
            $($ident,)+
        }

        $(
            #[doc = concat!("Trace category descriptor for `", $name, "`.")]
            const $ident: Category = Category {
                name: $name,
                mask: $mask,
                id: CategoryId::$ident,
            };
        )+

        mod category_bytes {
            $(pub const $ident: &[u8] = $name.as_bytes();)+
        }

        impl Category {
            /// Resolves a `"kernel:*"` string literal to its static [`Category`] at compile time.
            #[doc(hidden)]
            pub const fn lookup_const(name: &str) -> &'static Self {
                match name.as_bytes() {
                    $(category_bytes::$ident => &$ident,)+
                    _ => panic!("Unknown ktrace category"),
                }
            }
        }

        const CATEGORIES: [Category; KTRACE_GRP_NEXT_UNUSED_BIT as usize] = [$($ident),+];
        static CATEGORY_LABELS: [&InternedString; KTRACE_GRP_NEXT_UNUSED_BIT as usize] =
            [$(intern_string!($name)),+];
    };
}

// Canonical definitions of all 15 `kernel:*` trace categories.
declare_categories!(
    (CAT_META, "kernel:meta", KTRACE_GRP_META),
    (CAT_MEMORY, "kernel:memory", KTRACE_GRP_MEMORY),
    (CAT_SCHEDULER, "kernel:sched", KTRACE_GRP_SCHEDULER),
    (CAT_CONTENTION, "kernel:contention", KTRACE_GRP_CONTENTION),
    (CAT_IPC, "kernel:ipc", KTRACE_GRP_IPC),
    (CAT_IRQ, "kernel:irq", KTRACE_GRP_IRQ),
    (CAT_PROBE, "kernel:probe", KTRACE_GRP_PROBE),
    (CAT_ARCH, "kernel:arch", KTRACE_GRP_ARCH),
    (CAT_SYSCALL, "kernel:syscall", KTRACE_GRP_SYSCALL),
    (CAT_VM, "kernel:vm", KTRACE_GRP_VM),
    (CAT_RESTRICTED, "kernel:restricted", KTRACE_GRP_RESTRICTED),
    (CAT_POWER, "kernel:power", KTRACE_GRP_POWER),
    (CAT_OOM, "kernel:oom", KTRACE_GRP_OOM),
    (CAT_SCHEDULER_DEMAND, "kernel:sched-demand", KTRACE_GRP_SCHEDULER_DEMAND),
    (
        CAT_SCHEDULER_DEMAND_DEADLINE,
        "kernel:sched-demand-deadline",
        KTRACE_GRP_SCHEDULER_DEMAND_DEADLINE
    ),
);

// Interned argument names used by CPU kernel-object metadata records.
static PROCESS_STR: &InternedString = intern_string!("process");
static JOB_STR: &InternedString = intern_string!("job");

/// Write-once heap slice with lock-free `Acquire` reads (`get`) for IRQ-disabled hot paths.
struct OnceSlice<T> {
    // Safety invariant:
    // - While `ptr` is null: if `claimed` is `false`, neither `ptr` nor `len` has been written;
    //   if `claimed` is `true`, the unique caller that transitioned `claimed` from `false` to
    //   `true` has exclusive permission to write `len` (`Relaxed`) and then publish a non-null
    //   `ptr` (`Release`) obtained from `Box::into_raw(boxed).cast::<T>()` (`DefaultAllocator`)
    //   with exact slice length `len` (`len * size_of::<T>() <= isize::MAX`).
    // - Once `ptr` transitions to non-null, neither `ptr` nor `len` is ever modified again, and
    //   the owned allocation remains live and unmutated (outside `UnsafeCell`s within `T`) until
    //   `Drop::drop` reclaims it with exclusive `&mut self`.
    ptr: AtomicPtr<T>,
    len: AtomicUsize,
    claimed: AtomicBool,
}

// SAFETY: `OnceSlice<T>` exclusively owns its heap-allocated `[T]` slice (allocated with
// `DefaultAllocator: Send`), so transferring `OnceSlice<T>` across threads transfers ownership of
// its `T` elements and is sound when `T: Send`.
unsafe impl<T: Send> Send for OnceSlice<T> {}

// SAFETY: Shared `&OnceSlice<T>` references allow lock-free `&[T]` reads via `get` (synchronized
// by `Release`/`Acquire` on `self.ptr`, requiring `T: Sync`) and one-time publication of a
// `Box<[T]>` via `set_once` for eventual destruction in `Drop::drop` on whichever thread drops
// `OnceSlice<T>` (requiring `T: Send`).
unsafe impl<T: Send + Sync> Sync for OnceSlice<T> {}

impl<T> OnceSlice<T> {
    const fn new() -> Self {
        Self {
            ptr: AtomicPtr::new(ptr::null_mut()),
            len: AtomicUsize::new(0),
            claimed: AtomicBool::new(false),
        }
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline]
    fn get(&self) -> Option<&[T]> {
        let ptr = self.ptr.load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        let len = self.len.load(Ordering::Relaxed);
        // SAFETY: `ptr` is non-null; by `OnceSlice`'s safety invariant, the `Acquire` load of
        // `self.ptr` synchronizes-with the single `Release` store in `set_once`, establishing that
        // `ptr` is properly aligned and points to `len` consecutive initialized `T` values within
        // one live `Box<[T]>` allocation (`len * size_of::<T>() <= isize::MAX`), and neither `len`
        // nor the `[T]` elements (outside internal `UnsafeCell`s) are mutated or freed while
        // `&self` is live.
        Some(unsafe { slice::from_raw_parts(ptr.cast_const(), len) })
    }

    fn set_once(&self, boxed: Box<[T]>) -> Result<(), Box<[T]>> {
        // `Relaxed` suffices: modification-order coherence on `claimed` selects a unique winner,
        // and `self.ptr` (`Release`/`Acquire`) synchronizes publication of `len` and `[T]`.
        if self.claimed.swap(true, Ordering::Relaxed) {
            return Err(boxed);
        }
        let len = boxed.len();
        let raw_ptr = Box::into_raw(boxed).cast::<T>();
        debug_assert!(!raw_ptr.is_null());
        // Maintains `OnceSlice`'s safety invariant: we won the unique `false -> true` transition
        // on `self.claimed`, write `len` before publishing non-null `raw_ptr` with `Release`, and
        // never modify `len` or `ptr` afterwards.
        self.len.store(len, Ordering::Relaxed);
        self.ptr.store(raw_ptr, Ordering::Release);
        Ok(())
    }
}

impl<T> Drop for OnceSlice<T> {
    fn drop(&mut self) {
        let ptr = *self.ptr.get_mut();
        if !ptr.is_null() {
            let len = *self.len.get_mut();
            let raw_slice = ptr::slice_from_raw_parts_mut(ptr, len);
            // SAFETY: `ptr` is non-null, so by `OnceSlice`'s safety invariant it was produced by
            // `Box::into_raw(boxed).cast::<T>()` with length `len` and `DefaultAllocator`,
            // preserving mutable provenance over the entire slice allocation. `&mut self`
            // guarantees no `&[T]` borrows from `get` remain live, and `Drop::drop` reclaims the
            // allocation only once.
            unsafe {
                drop(Box::from_raw(raw_slice));
            }
        }
    }
}

#[ksync::guarded]
struct KTraceControl {
    #[mutex]
    lock: ksync::KMutex<crate::ksync_kernel::TrackedMutex>,
    /// Power-of-two size in bytes of each per-CPU buffer (set once during `init`).
    #[guarded_by(lock)]
    buffer_size: u32,
    /// Base KOID for CPU trace contexts (`[cpu_koid_base, cpu_koid_base + max_cpus)`).
    #[guarded_by(lock)]
    cpu_koid_base: u64,
}

impl KTraceControl {
    fn init() -> impl PinInit<Self, Infallible> {
        pin_init!(Self {
            lock <- ksync::KMutex::init(),
            buffer_size: 0u32.into(),
            cpu_koid_base: 0u64.into(),
        })
    }
}

static GLOBAL_KTRACE_CONTROL: LazyInit<KTraceControl> = LazyInit::uninit();

#[cfg(ktest)]
struct TestInstance {
    control: Pin<Box<KTraceControl>>,
    report_metadata_count: AtomicU32,
}

/// Global kernel tracing singleton.
///
/// Hot-path fields (`categories_bitmask`, `writes_enabled`, `buffers`) are `const`-initialized in
/// static memory so tracepoints may safely query `GLOBAL_KTRACE` at any point during early boot.
static GLOBAL_KTRACE: KTrace = KTrace::new_global();

/// Address of the [`Thread`](crate::kernel::thread::Thread) currently running a scoped `ktest`
/// `KTrace` override, or `0` when no test override is active.
#[cfg(ktest)]
static TEST_OVERRIDE_THREAD_ADDR: AtomicUsize = AtomicUsize::new(0);

/// Pointer to the active test `KTrace` instance owned by the thread at
/// [`TEST_OVERRIDE_THREAD_ADDR`], or null while setting up / tearing down.
#[cfg(ktest)]
static TEST_OVERRIDE_KTRACE: zr::AtomicConstPtr<KTrace> = zr::AtomicConstPtr::new(ptr::null());

#[inline]
const fn cpu_koid_from_base(cpu_koid_base: u64, cpu_num: u32) -> u64 {
    cpu_koid_base.wrapping_add(cpu_num as u64)
}

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Context {
    Thread = 0,
    Cpu = 1,
}

/// Typed event payload descriptor for timestamped FXT event emission.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub enum EventKind {
    DurationBegin,
    DurationEnd,
    DurationComplete { end_time: InstantBootTicks },
    DurationCompleteNow,
    Counter { id: u64 },
    FlowBegin { id: u64 },
    FlowStep { id: u64 },
    FlowEnd { id: u64 },
}

impl EventKind {
    #[inline]
    fn into_wire(self) -> (EventType, Option<u64>) {
        match self {
            Self::DurationBegin => (EventType::DurationBegin, None),
            Self::DurationEnd => (EventType::DurationEnd, None),
            Self::DurationComplete { end_time } => {
                (EventType::DurationComplete, Some(end_time.0 as u64))
            }
            Self::DurationCompleteNow => {
                (EventType::DurationComplete, Some(KTrace::timestamp().0 as u64))
            }
            Self::Counter { id } => (EventType::Counter, Some(id)),
            Self::FlowBegin { id } => (EventType::FlowBegin, Some(id)),
            Self::FlowStep { id } => (EventType::FlowStep, Some(id)),
            Self::FlowEnd { id } => (EventType::FlowEnd, Some(id)),
        }
    }
}

/// The value of a trace argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgValue<'a> {
    Bool(bool),
    Int32(i32),
    Uint32(u32),
    Int64(i64),
    Uint64(u64),
    String(&'a str),
    StringId(u16),
    Pointer(usize),
    Koid(u64),
    Blob(&'a [u8]),
}

macro_rules! impl_arg_from {
    ($($ty:ty => $variant:ident),+ $(,)?) => {
        $(impl From<$ty> for ArgValue<'_> {
            #[inline]
            fn from(v: $ty) -> Self {
                Self::$variant(v)
            }
        })+
    };
}
impl_arg_from!(bool => Bool, i32 => Int32, u32 => Uint32, i64 => Int64, u64 => Uint64);
impl<'a> From<&'a str> for ArgValue<'a> {
    fn from(v: &'a str) -> Self {
        Self::String(v)
    }
}
impl<'a, const N: usize> From<&'a NameArray<N>> for ArgValue<'a> {
    /// Encodes the name as an inline string. An invalid name is truncated to its valid UTF-8
    /// prefix, since trace readers reject invalid UTF-8 in string arguments.
    fn from(v: &'a NameArray<N>) -> Self {
        Self::String(v.as_bytes().utf8_chunks().next().map_or("", |c| c.valid()))
    }
}
impl<'a> From<&'a [u8]> for ArgValue<'a> {
    fn from(v: &'a [u8]) -> Self {
        Self::Blob(v)
    }
}
impl From<&'static InternedString> for ArgValue<'_> {
    #[inline]
    fn from(v: &'static InternedString) -> Self {
        Self::StringId(v.id())
    }
}
impl From<Koid> for ArgValue<'_> {
    fn from(v: Koid) -> Self {
        Self::Koid(v.0)
    }
}

enum ArgPayload<'a> {
    Inline,
    Word(u64),
    Bytes(&'a [u8]),
}

impl ArgPayload<'_> {
    #[inline]
    const fn size_words(&self) -> usize {
        match self {
            Self::Inline => 0,
            Self::Word(_) => 1,
            Self::Bytes(b) => b.len().div_ceil(8),
        }
    }
}

impl<'a> ArgValue<'a> {
    #[inline]
    fn encode(&self) -> (ArgumentType, u32, ArgPayload<'a>) {
        match *self {
            Self::Bool(v) => (ArgumentType::Bool, u32::from(v), ArgPayload::Inline),
            Self::Int32(v) => (ArgumentType::Int32, v as u32, ArgPayload::Inline),
            Self::Uint32(v) => (ArgumentType::Uint32, v, ArgPayload::Inline),
            Self::Int64(v) => (ArgumentType::Int64, 0, ArgPayload::Word(v as u64)),
            Self::Uint64(v) => (ArgumentType::Uint64, 0, ArgPayload::Word(v)),
            Self::Pointer(v) => (ArgumentType::Pointer, 0, ArgPayload::Word(v as u64)),
            Self::Koid(v) => (ArgumentType::Koid, 0, ArgPayload::Word(v)),
            Self::StringId(id) => (
                ArgumentType::String,
                u32::from(StringRefHeader::indexed(id).bits()),
                ArgPayload::Inline,
            ),
            Self::String(s) => {
                let bytes = &s.as_bytes()[..s.len().min(MAX_INLINE_STRING_LEN)];
                (
                    ArgumentType::String,
                    u32::from(StringRefHeader::inline(bytes.len() as u16).bits()),
                    ArgPayload::Bytes(bytes),
                )
            }
            Self::Blob(b) => {
                let bytes = &b[..b.len().min(MAX_BLOB_LEN)];
                (ArgumentType::Blob, bytes.len() as u32, ArgPayload::Bytes(bytes))
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum StringRefInner<'a> {
    Interned(&'static InternedString),
    Inline(&'a [u8]),
}

/// Represents an FXT string reference backed either by an interned string table entry or a
/// pre-truncated NUL-free inline byte slice.
#[derive(Debug, Clone, Copy)]
pub struct StringRef<'a>(StringRefInner<'a>);

impl From<&'static InternedString> for StringRef<'_> {
    #[inline]
    fn from(s: &'static InternedString) -> Self {
        Self(StringRefInner::Interned(s))
    }
}

impl<'a> From<&'a [u8]> for StringRef<'a> {
    #[inline]
    fn from(s: &'a [u8]) -> Self {
        Self::from_bytes(s)
    }
}

impl<'a> From<&'a str> for StringRef<'a> {
    #[inline]
    fn from(s: &'a str) -> Self {
        Self::from_bytes(s.as_bytes())
    }
}

impl<'a> From<&'a CStr> for StringRef<'a> {
    #[inline]
    fn from(s: &'a CStr) -> Self {
        let bytes = s.to_bytes();
        Self(StringRefInner::Inline(&bytes[..bytes.len().min(MAX_INLINE_STRING_LEN)]))
    }
}

impl<'a> StringRef<'a> {
    /// Creates an inline `StringRef` from `bytes`, truncating at the first NUL byte and capping at
    /// the FXT inline string maximum length (`0x7fff`).
    #[inline]
    pub fn from_bytes(bytes: &'a [u8]) -> Self {
        let max = bytes.len().min(MAX_INLINE_STRING_LEN);
        let len = bytes[..max].iter().position(|&c| c == 0).unwrap_or(max);
        Self(StringRefInner::Inline(&bytes[..len]))
    }

    #[inline]
    fn into_parts(self) -> (u16, &'a [u8]) {
        match self.0 {
            StringRefInner::Interned(s) => (StringRefHeader::indexed(s.id()).bits(), &[]),
            StringRefInner::Inline(b) => (StringRefHeader::inline(b.len() as u16).bits(), b),
        }
    }
}

/// Runs `f` out of line so trace argument arrays occupy this cold helper's stack frame instead of
/// the instrumented caller's frame.
#[doc(hidden)]
#[inline(never)]
#[cold]
pub fn outlined<F: FnOnce()>(f: F) {
    f()
}

#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct Argument<'a> {
    name: &'static InternedString,
    value: ArgValue<'a>,
}

impl<'a> Argument<'a> {
    #[doc(hidden)]
    #[inline]
    pub fn new(name: &'static InternedString, value: impl Into<ArgValue<'a>>) -> Self {
        Self { name, value: value.into() }
    }

    #[inline]
    fn size_words(&self) -> usize {
        match self.value {
            ArgValue::Bool(_)
            | ArgValue::Int32(_)
            | ArgValue::Uint32(_)
            | ArgValue::StringId(_) => 1,
            ArgValue::Int64(_) | ArgValue::Uint64(_) | ArgValue::Pointer(_) | ArgValue::Koid(_) => {
                2
            }
            ArgValue::String(s) => 1 + s.len().min(MAX_INLINE_STRING_LEN).div_ceil(8),
            ArgValue::Blob(b) => 1 + b.len().min(MAX_BLOB_LEN).div_ceil(8),
        }
    }

    #[inline]
    fn write(&self, res: &mut Reservation<'_>) {
        let (arg_type, val_bits, payload) = self.value.encode();
        let size_words = (1 + payload.size_words()) as u16;
        let mut header = ArgumentHeader::for_argument(self.name.id(), size_words, arg_type);
        header.set_value_bits(val_bits);
        res.write_word(header.bits());
        match payload {
            ArgPayload::Inline => {}
            ArgPayload::Word(w) => res.write_word(w),
            ArgPayload::Bytes(b) => res.write_bytes(b),
        }
    }
}

/// Active duration scope guard returned by `begin_scope!` / `begin_scope_cond!`.
#[derive(Debug)]
pub struct KTraceScope<'a, const N: usize> {
    category: &'static Category,
    name: &'static InternedString,
    timestamp: InstantBootTicks,
    context: Context,
    args: [Argument<'a>; N],
}

impl<'a, const N: usize> KTraceScope<'a, N> {
    /// Begins a duration scope, evaluating `make_args` in this out-of-line frame before sampling
    /// the start timestamp so argument construction neither inflates the caller's stack frame nor
    /// widens the measured duration window.
    #[doc(hidden)]
    #[inline(never)]
    #[cold]
    pub fn begin(
        category: &'static Category,
        name: &'static InternedString,
        context: Context,
        make_args: impl FnOnce() -> [Argument<'a>; N],
    ) -> Self {
        let args = make_args();
        let timestamp = KTrace::timestamp();
        Self { category, name, timestamp, context, args }
    }

    #[doc(hidden)]
    #[inline]
    pub fn end_at_with_args(&self, end_time: InstantBootTicks, end_args: &[Argument<'_>]) {
        KTrace::emit_scope_complete(
            self.category,
            self.name,
            self.timestamp,
            end_time,
            self.context,
            &self.args,
            end_args,
        );
    }

    #[inline(never)]
    #[cold]
    fn finish_drop(&self) {
        let end_time = KTrace::timestamp();
        self.end_at_with_args(end_time, &[]);
    }
}

impl<'a, const N: usize> Drop for KTraceScope<'a, N> {
    #[inline]
    fn drop(&mut self) {
        self.finish_drop();
    }
}

/// Type-erased interface for ending an active `Option<KTraceScope<'a, N>>` early across function
/// boundaries without monomorphizing the callee over the argument count `N` (used by the scheduler
/// to end an outer trace scope before context switching).
pub trait ErasedScope {
    fn end(&mut self);
}

impl<'a, const N: usize> ErasedScope for Option<KTraceScope<'a, N>> {
    #[inline]
    fn end(&mut self) {
        *self = None;
    }
}

/// Zero-sized scope placeholder returned by `begin_scope_cond!` when its compile-time condition is
/// `false`, avoiding `Option<KTraceScope<'a, N>>` stack slots and out-of-line drop calls.
#[must_use]
#[derive(Debug)]
pub struct DisabledKTraceScope<'a, const N: usize = 0>(core::marker::PhantomData<&'a ()>);

// Empty `Drop` allows callers to pass disabled and enabled scope guards uniformly to `drop(...)`
// without triggering `clippy::drop_non_drop`, while matching `Option<KTraceScope<'a, N>>` drop
// borrow checking.
impl<'a, const N: usize> Drop for DisabledKTraceScope<'a, N> {
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn drop(&mut self) {}
}

impl<'a, const N: usize> DisabledKTraceScope<'a, N> {
    #[inline(always)]
    pub fn take(&mut self) -> Option<KTraceScope<'a, N>> {
        None
    }
}

/// Type-level selector mapping a compile-time `bool` trace condition to its scope guard storage.
#[doc(hidden)]
#[derive(Debug)]
pub struct TraceCond<const ENABLED: bool>;

#[doc(hidden)]
pub trait CondScopeStorage<'a, const N: usize> {
    type Scope;
    #[must_use]
    fn make_scope(f: impl FnOnce() -> Option<KTraceScope<'a, N>>) -> Self::Scope;
}

impl<'a, const N: usize> CondScopeStorage<'a, N> for TraceCond<false> {
    type Scope = DisabledKTraceScope<'a, N>;

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn make_scope(_f: impl FnOnce() -> Option<KTraceScope<'a, N>>) -> Self::Scope {
        DisabledKTraceScope(core::marker::PhantomData)
    }
}

impl<'a, const N: usize> CondScopeStorage<'a, N> for TraceCond<true> {
    type Scope = Option<KTraceScope<'a, N>>;

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn make_scope(f: impl FnOnce() -> Option<KTraceScope<'a, N>>) -> Self::Scope {
        f()
    }
}

/// Operations shared by enabled (`Option<KTraceScope<'a, N>>`) and compile-time disabled
/// (`DisabledKTraceScope<'a, N>`) trace scope guards.
pub trait OptionalKTraceScope<'a, const N: usize> {
    /// Borrows this scope as a type-erased `&mut dyn ErasedScope` if currently active.
    fn as_erased(&mut self) -> Option<&mut dyn ErasedScope>;

    #[doc(hidden)]
    fn end_with(self, f: impl FnOnce(&KTraceScope<'a, N>));
}

impl<'a, const N: usize> OptionalKTraceScope<'a, N> for DisabledKTraceScope<'a, N> {
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn as_erased(&mut self) -> Option<&mut dyn ErasedScope> {
        None
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn end_with(self, _f: impl FnOnce(&KTraceScope<'a, N>)) {}
}

impl<'a, const N: usize> OptionalKTraceScope<'a, N> for Option<KTraceScope<'a, N>> {
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline]
    fn as_erased(&mut self) -> Option<&mut dyn ErasedScope> {
        if self.is_some() { Some(self) } else { None }
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn end_with(self, f: impl FnOnce(&KTraceScope<'a, N>)) {
        const { assert!(!core::mem::needs_drop::<[Argument<'static>; 1]>()) };
        if let Some(scope) = self {
            core::hint::cold_path();
            let scope = ManuallyDrop::new(scope);
            f(&scope);
        }
    }
}

/// Per-CPU trace buffer handle scoped to an active [`InterruptDisableGuard`] on an online CPU
/// while tracing writes are enabled.
struct ActiveCpuBuffer<'a> {
    // Safety invariant:
    // - `irqd` disables interrupts on the current CPU (`cpu_num`) for the full lifetime `'a`.
    // - `buf` points to `self.buffers[cpu_num]` of a `KTrace` instance whose `writes_enabled()`
    //   and `mp::is_cpu_online(cpu_num)` were both verified `true` while `irqd` was held, so
    //   neither `KTrace::quiesce_writes` (`emit_drop_stats` / `reset_drop_stats`) nor CPU offline
    //   teardown can complete on `buf` until `'a` ends.
    // - No uncommitted `Reservation` on `buf` outlives any method call on `ActiveCpuBuffer`, and
    //   no ktrace producer runs from NMI or synchronous exception handlers while `irqd` is held.
    buf: &'a Buffer,
    irqd: &'a InterruptDisableGuard,
}

impl<'a> ActiveCpuBuffer<'a> {
    #[inline]
    fn thread_koid(&self) -> u64 {
        self.buf.thread_koid()
    }

    fn write_record(
        &mut self,
        leading_words: &[u64],
        inline_bytes: &[u8],
        args1: &[Argument<'_>],
        args2: &[Argument<'_>],
        trailing_word: Option<u64>,
        make_header: impl FnOnce(u16, u8) -> u64,
    ) -> bool {
        let args1 = &args1[..args1.len().min(MAX_ARGS)];
        let args2 = &args2[..args2.len().min(MAX_ARGS - args1.len())];
        let total_args = args1.len() + args2.len();
        let args_words: usize = args1.iter().map(Argument::size_words).sum::<usize>()
            + args2.iter().map(Argument::size_words).sum::<usize>();
        let total_words = 1
            + leading_words.len()
            + inline_bytes.len().div_ceil(8)
            + args_words
            + usize::from(trailing_word.is_some());
        if total_words > MAX_RECORD_WORDS {
            return false;
        }

        let header = make_header(total_words as u16, total_args as u8);
        // SAFETY:
        // - By `ActiveCpuBuffer`'s safety invariant, `self.irqd` disables interrupts on the
        //   current CPU for `'a`, pinning execution to the CPU that owns `self.buf`, while
        //   `writes_enabled()` and `mp::is_cpu_online` prevent `quiesce_writes()`
        //   (`emit_drop_stats` / `reset_drop_stats`) and CPU offline teardown from overlapping on
        //   `self.buf`.
        // - `make_header` completed before `reserve`, `&mut self` prevents overlapping calls on
        //   this handle, only passive kernel slices are copied below (no page faults or callbacks),
        //   no NMI handler invokes ktrace producers, and `res` is committed before returning.
        let Ok(mut res) = (unsafe { self.buf.reserve(self.irqd, header) }) else {
            return false;
        };
        for &word in leading_words {
            res.write_word(word);
        }
        if !inline_bytes.is_empty() {
            res.write_bytes(inline_bytes);
        }
        for arg in args1 {
            arg.write(&mut res);
        }
        for arg in args2 {
            arg.write(&mut res);
        }
        if let Some(word) = trailing_word {
            res.write_word(word);
        }
        res.commit();
        true
    }

    #[inline]
    fn write_raw(&mut self, header: u64, words: &[u64], bytes: &[u8]) -> bool {
        self.write_record(words, bytes, &[], &[], None, |_, _| header)
    }

    fn write_kernel_object(
        &mut self,
        timestamp: InstantBootTicks,
        koid: u64,
        obj_type: u32,
        name: StringRef<'_>,
        args: &[Argument<'_>],
    ) {
        let (name_ref, name_bytes) = name.into_parts();
        self.write_record(
            &[koid],
            name_bytes,
            args,
            &[],
            Some(timestamp.0 as u64),
            |total_words, arg_count| {
                let mut header = KernelObjectRecordHeader::default();
                header
                    .set_record_size(total_words)
                    .set_obj_type(obj_type as u8)
                    .set_name_ref(name_ref)
                    .set_arg_count(arg_count)
                    .set_has_timestamp(true);
                header.bits()
            },
        );
    }
}

/// Pure-Rust kernel trace subsystem (`KTrace`).
pub struct KTrace {
    categories_bitmask: AtomicU32,
    writes_enabled: AtomicBool,
    buffers: OnceSlice<Buffer>,
    #[cfg(ktest)]
    test: Option<TestInstance>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<KTrace>();
};

impl fmt::Debug for KTrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KTrace")
            .field("writes_enabled", &self.writes_enabled())
            .field("categories_bitmask", &self.categories_bitmask())
            .finish_non_exhaustive()
    }
}

impl KTrace {
    const fn new_global() -> Self {
        Self {
            categories_bitmask: AtomicU32::new(0),
            writes_enabled: AtomicBool::new(false),
            buffers: OnceSlice::new(),
            #[cfg(ktest)]
            test: None,
        }
    }

    #[cfg(ktest)]
    fn new_for_test() -> Option<Self> {
        let control = Box::try_pin_init(KTraceControl::init()).ok()?;
        Some(Self {
            categories_bitmask: AtomicU32::new(0),
            writes_enabled: AtomicBool::new(false),
            buffers: OnceSlice::new(),
            test: Some(TestInstance { control, report_metadata_count: AtomicU32::new(0) }),
        })
    }

    #[inline]
    const fn is_test(&self) -> bool {
        cfg_select! {
            ktest => self.test.is_some(),
            _ => false,
        }
    }

    #[inline]
    fn control_state(&self) -> &KTraceControl {
        #[cfg(ktest)]
        if let Some(test) = &self.test {
            return test.control.as_ref().get_ref();
        }
        GLOBAL_KTRACE_CONTROL.get()
    }

    #[cfg(ktest)]
    fn report_metadata_count(&self) -> u32 {
        // `report_metadata_count` is only incremented under `KTraceControl::lock` and queried
        // synchronously on the test thread after `init` / `control_impl` returns, so `Relaxed`
        // ordering suffices.
        self.test.as_ref().map_or(0, |t| t.report_metadata_count.load(Ordering::Relaxed))
    }

    #[cfg(ktest)]
    fn buffer_size(&self) -> u32 {
        ksync::lock!(let guard = self.control_state().lock_lock());
        *guard.fields().buffer_size
    }

    #[cfg(ktest)]
    fn cpu_koid_for_test(&self, cpu_num: u32) -> u64 {
        ksync::lock!(let guard = self.control_state().lock_lock());
        cpu_koid_from_base(*guard.fields().cpu_koid_base, cpu_num)
    }

    /// Installs `self` as the current thread's active `KTrace` override for the duration of `f`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - The calling CPU is executing in kernel thread context with a valid, initialized current
    ///   [`Thread`](crate::kernel::thread::Thread) (`!current_get().is_null()`).
    /// - `f` does not terminate the current thread (for example via `thread::current_exit`)
    ///   without returning or unwinding, ensuring `AutoThreadKTraceOverride::drop` clears
    ///   [`TEST_OVERRIDE_KTRACE`] and [`TEST_OVERRIDE_THREAD_ADDR`] before `&self`'s borrow ends.
    /// - While this override is active, no secondary CPU in early bringup before per-CPU
    ///   thread-pointer setup (for example, x86 `%gs.base` initialization in `secondary_entry`)
    ///   reaches a ktrace tracepoint.
    #[cfg(ktest)]
    unsafe fn with_thread_local_override<R>(&self, f: impl FnOnce() -> R) -> R {
        struct AutoThreadKTraceOverride<'a> {
            _ktrace: core::marker::PhantomData<&'a KTrace>,
            _not_send: core::marker::PhantomData<*mut ()>,
        }

        impl Drop for AutoThreadKTraceOverride<'_> {
            fn drop(&mut self) {
                // Clear `TEST_OVERRIDE_KTRACE` before releasing `TEST_OVERRIDE_THREAD_ADDR` with
                // `Release` ordering so a subsequent `compare_exchange(..., Acquire, ...)` on
                // another CPU/thread is guaranteed to observe a null `TEST_OVERRIDE_KTRACE` before
                // installing its own thread address.
                TEST_OVERRIDE_KTRACE.store(ptr::null(), Ordering::Release);
                TEST_OVERRIDE_THREAD_ADDR.store(0, Ordering::Release);
            }
        }

        let curr_addr = current_get().addr();
        assert!(curr_addr != 0, "current_get() is null in with_thread_local_override");
        assert!(
            TEST_OVERRIDE_THREAD_ADDR
                .compare_exchange(0, curr_addr, Ordering::Acquire, Ordering::Relaxed)
                .is_ok(),
            "concurrent or nested AutoThreadKTraceOverride is not supported",
        );

        let _guard = AutoThreadKTraceOverride {
            _ktrace: core::marker::PhantomData::<&Self>,
            _not_send: core::marker::PhantomData,
        };
        TEST_OVERRIDE_KTRACE.store(ptr::from_ref(self), Ordering::Release);
        f()
    }

    /// Runs `f` with a thread-local test `KTrace` instance recording `categories`, then copies all
    /// captured FXT words across all per-CPU buffers into `dst` and returns the number of words
    /// written.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - The calling CPU is executing in kernel thread context with a valid, initialized current
    ///   [`Thread`](crate::kernel::thread::Thread) (`!current_get().is_null()`).
    /// - Interrupts are enabled, blocking is permitted, and no spinlocks are held (this function
    ///   acquires `KTraceControl::lock` (`KMutex`), allocates per-CPU kernel-aspace buffers, and
    ///   calls `mp::sync_exec(MpIpiTarget::All, ...)` via `KTRACE_ACTION_STOP`).
    /// - `f` does not terminate the current thread (for example via `thread::current_exit`)
    ///   without returning or unwinding, ensuring the thread-local override guard clears the test
    ///   override before the temporary `KTrace` instance is dropped.
    /// - While this call is active, no secondary CPU in early bringup before per-CPU
    ///   thread-pointer setup (for example, x86 `%gs.base` initialization in `secondary_entry`)
    ///   reaches a ktrace tracepoint (i.e. called after SMP bringup).
    #[cfg(ktest)]
    pub unsafe fn capture_for_test(
        categories: u32,
        dst: &mut [u64],
        f: impl FnOnce(),
    ) -> Result<usize, Status> {
        let Some(ktrace) = Self::new_for_test() else {
            return Err(Status::NO_MEMORY);
        };
        let page_u32 = page::SIZE as u32;
        ktrace.init(page_u32 * max_num_cpus(), 0);
        if categories != 0 {
            ktrace.start_impl(categories)?;
        }
        // SAFETY: Preconditions forwarded from the caller.
        unsafe {
            ktrace.with_thread_local_override(f);
        }
        ktrace.control_impl(KTRACE_ACTION_STOP, 0)?;

        let mut total_words = 0usize;
        if let Some(buffers) = ktrace.buffers() {
            for buf in buffers {
                let avail = buf.available_bytes();
                if avail == 0 {
                    continue;
                }
                let remaining_bytes = (dst.len() - total_words) * core::mem::size_of::<u64>();
                if (avail as usize) > remaining_bytes {
                    return Err(Status::BUFFER_TOO_SMALL);
                }
                let out_bytes: &mut [u8] =
                    zerocopy::IntoBytes::as_mut_bytes(&mut dst[total_words..]);
                // SAFETY: `ktrace` has been stopped via `KTRACE_ACTION_STOP` (which quiesces all
                // writers via `sync_exec`), so we have exclusive consumer access to `buf`.
                let read_bytes = unsafe {
                    buf.read(
                        |offset, src| {
                            let off = offset as usize;
                            let end = off.checked_add(src.len()).ok_or(Status::OUT_OF_RANGE)?;
                            let slot =
                                out_bytes.get_mut(off..end).ok_or(Status::BUFFER_TOO_SMALL)?;
                            slot.copy_from_slice(src);
                            Ok(())
                        },
                        avail,
                    )
                }? as usize;
                if !read_bytes.is_multiple_of(core::mem::size_of::<u64>()) {
                    return Err(Status::BAD_STATE);
                }
                total_words += read_bytes / core::mem::size_of::<u64>();
            }
        }
        Ok(total_words)
    }

    /// Resolves an interned string ID from the kernel's `.data.rel.ro` FXT string table (for
    /// tests).
    #[cfg(ktest)]
    pub fn resolve_interned_string_for_test(id: u16) -> Option<&'static str> {
        // SAFETY: Same `.data.rel.ro` interned string table invariants as `emit_starting_records`.
        for interned in unsafe { InternedString::iter_section() } {
            if interned.id() == id {
                return interned.as_c_str().to_str().ok();
            }
        }
        None
    }

    /// Cold helper resolving the active `KTrace` instance when a `ktest` thread-local override is
    /// installed (`override_addr != 0`).
    #[cfg(ktest)]
    #[coverage(off)]
    #[cold]
    #[inline(never)]
    fn lookup_test_override(override_addr: usize) -> *const Self {
        if current_get().addr() == override_addr {
            let ptr = TEST_OVERRIDE_KTRACE.load(Ordering::Acquire);
            if !ptr.is_null() {
                return ptr;
            }
        }
        &GLOBAL_KTRACE
    }

    /// Cold helper evaluating `category_enabled` when a `ktest` thread-local override is installed.
    #[cfg(ktest)]
    #[coverage(off)]
    #[cold]
    #[inline(never)]
    fn category_enabled_override(override_addr: usize, mask: u32) -> bool {
        let ptr = Self::lookup_test_override(override_addr);
        // SAFETY: `lookup_test_override` returns either `&GLOBAL_KTRACE` or the active
        // thread-local `TEST_OVERRIDE_KTRACE` (synchronized via `Acquire` on the thread holding
        // `AutoThreadKTraceOverride` on its stack, which cannot drop `_guard` before this returns).
        (unsafe { &*ptr }.categories_bitmask() & mask) != 0
    }

    /// Executes `f` with a shared reference to the active `KTrace` instance.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline]
    fn with_instance<R>(f: impl FnOnce(&Self) -> R) -> R {
        #[cfg(ktest)]
        {
            // `Relaxed` suffices: `lookup_test_override` performs an `Acquire` load on
            // `TEST_OVERRIDE_KTRACE` that synchronizes-with `with_thread_local_override`'s
            // `Release` store when an override is active.
            let override_addr = TEST_OVERRIDE_THREAD_ADDR.load(Ordering::Relaxed);
            if override_addr != 0 {
                core::hint::cold_path();
                let ptr = Self::lookup_test_override(override_addr);
                // SAFETY: `lookup_test_override` returns either `&GLOBAL_KTRACE` or the active
                // thread-local `TEST_OVERRIDE_KTRACE` synchronized via `Acquire` on the thread
                // holding `AutoThreadKTraceOverride` on its stack.
                return f(unsafe { &*ptr });
            }
        }
        f(&GLOBAL_KTRACE)
    }

    /// Returns true if the given category is enabled in the active `KTrace` state.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[doc(hidden)]
    #[coverage(off)]
    #[inline]
    pub fn category_enabled(category: &Category) -> bool {
        #[cfg(ktest)]
        {
            // `Relaxed` suffices: `category_enabled_override` synchronizes via `Acquire` on
            // `TEST_OVERRIDE_KTRACE` when an override is active.
            let override_addr = TEST_OVERRIDE_THREAD_ADDR.load(Ordering::Relaxed);
            if override_addr != 0 {
                core::hint::cold_path();
                return Self::category_enabled_override(override_addr, category.mask);
            }
        }
        GLOBAL_KTRACE.is_category_enabled(category)
    }

    /// Returns the current timestamp from the ktrace clock source.
    #[inline]
    pub fn timestamp() -> InstantBootTicks {
        timer_current_boot_ticks()
    }

    #[inline]
    fn buffers(&self) -> Option<&[Buffer]> {
        self.buffers.get()
    }

    /// Returns an [`ActiveCpuBuffer`] for the current CPU if writes are enabled, the current CPU is
    /// online, and per-CPU buffers are allocated.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `irqd` disables interrupts on the current CPU for the full lifetime `'a` (interrupts are
    ///   not re-enabled via `arch_rs::enable_ints` / `arch_interrupt_restore` or non-LIFO drop of
    ///   `irqd` while the returned [`ActiveCpuBuffer`] is live).
    /// - No uncommitted [`Reservation`] for the current CPU's buffer in `self` is live when this
    ///   method is called, and no concurrent or NMI/exception-reentrant producer operation
    ///   (`reserve`, `emit_drop_stats`, or `reset_drop_stats`) overlaps on the current CPU's buffer
    ///   in `self` during `'a`.
    #[inline]
    unsafe fn active_cpu_buffer<'a>(
        &'a self,
        irqd: &'a InterruptDisableGuard,
    ) -> Result<ActiveCpuBuffer<'a>, Status> {
        if !self.writes_enabled() {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        let cpu_num = curr_cpu_num();
        if !mp::is_cpu_online(cpu_num) {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        let Some(buffers) = self.buffers() else {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        };
        let Some(buf) = buffers.get(cpu_num as usize) else {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        };
        Ok(ActiveCpuBuffer { buf, irqd })
    }

    /// Reserves a slot in the current CPU's buffer to write a raw test record into.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `irq_guard` disables interrupts on the current CPU for the full lifetime `'a` (interrupts
    ///   are not re-enabled via `arch_rs::enable_ints` / `arch_interrupt_restore` or non-LIFO drop
    ///   of `irq_guard` while the returned [`Reservation`] is live).
    /// - No uncommitted [`Reservation`] for the current CPU's buffer in `self` is live when this
    ///   method is called.
    /// - No concurrent or NMI/exception-reentrant producer operation (`reserve`,
    ///   `emit_drop_stats`, or `reset_drop_stats`) overlaps on the current CPU's buffer in `self`
    ///   during `'a`.
    #[cfg(ktest)]
    #[inline]
    unsafe fn reserve<'a>(
        &'a self,
        irq_guard: &'a InterruptDisableGuard,
        header: u64,
    ) -> Result<Reservation<'a>, Status> {
        // SAFETY: Upheld directly by this method's `# Safety` contract.
        let active = unsafe { self.active_cpu_buffer(irq_guard) }?;

        // SAFETY: `active_cpu_buffer` verified `writes_enabled()` and `mp::is_cpu_online` while
        // `irq_guard` disables interrupts for `'a`, preventing `quiesce_writes()` and CPU offline
        // teardown from overlapping on `active.buf`. Together with the caller's `# Safety`
        // guarantees, `active.buf` has exclusive IRQ-disabled single-producer access for `'a` with
        // no overlapping `Reservation` or reentrancy.
        unsafe { active.buf.reserve(active.irqd, header) }
    }

    #[inline]
    fn writes_enabled(&self) -> bool {
        // `Acquire` pairs with `start_impl`'s `Release` store so producers observing enabled
        // writes also observe the initialized per-CPU buffers and reset drop stats.
        self.writes_enabled.load(Ordering::Acquire)
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline]
    fn categories_bitmask(&self) -> u32 {
        // `Acquire` pairs with `set_categories_bitmask`'s `Release` store so tracepoints seeing an
        // enabled category also observe `writes_enabled` and starting metadata emitted by
        // `start_impl`.
        self.categories_bitmask.load(Ordering::Acquire)
    }

    #[inline]
    fn set_categories_bitmask(&self, new_mask: u32) {
        // `Release` pairs with `categories_bitmask`'s `Acquire` load.
        self.categories_bitmask.store(new_mask, Ordering::Release);
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline]
    fn is_category_enabled(&self, category: &Category) -> bool {
        (self.categories_bitmask() & category.mask) != 0
    }

    /// Disables categories and buffer writes, then synchronizes across all online CPUs so zero
    /// producers remain active or can start on any per-CPU buffer while `KTraceControl::lock` is
    /// held.
    fn quiesce_writes(&self) {
        self.set_categories_bitmask(0);
        self.writes_enabled.store(false, Ordering::Release);
        // Both `mp::set_curr_cpu_online` and `mp::sync_exec` serialize under `IpiTaskLock`, and
        // `active_cpu_buffer` checks both `writes_enabled()` and `mp::is_cpu_online(cpu)` with
        // interrupts disabled:
        // - Online CPUs either process this IPI (proving any prior IRQ-disabled write finished) or
        //   clear `is_cpu_online(cpu)` under `IpiTaskLock` in `set_curr_cpu_offline` after any
        //   prior IRQ-disabled write finished.
        // - Offline CPUs cannot enter `active_cpu_buffer`, and any CPU coming online after
        //   `sync_exec` acquires `IpiTaskLock` observes `writes_enabled == false`.
        //
        // SAFETY: `MpIpiTarget::All` does not require caller interrupts to be disabled.
        unsafe {
            sync_exec(MpIpiTarget::All, 0, || {});
        }
    }

    /// Reads up to `len` bytes from the global ktrace buffer into the user buffer `ptr`.
    ///
    /// May block on user page faults and must be called without any locks held:
    ///
    /// - If `ptr` is null, returns the total byte capacity needed to read all per-CPU buffers.
    /// - Otherwise, returns the number of bytes copied into `ptr` on success, or a `Status` error.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Interrupts are enabled (`!ints_disabled()`) and blocking is permitted
    ///   (`!blocking_disallowed()`), and the calling CPU is executing in blockable kernel thread
    ///   context with a valid, initialized `THREAD_RUNNING` current
    ///   [`Thread`](crate::kernel::thread::Thread) that is either a user thread or a kernel thread
    ///   with an attached initialized, non-unified `Type::User` `VmAspace`.
    /// - Zero locks of any kind are held by the caller on entry (including untracked spinlocks
    ///   (`arch_num_spinlocks_held() == 0`), untracked mutexes, and active `ChainLockTransaction`s,
    ///   not only lockdep-tracked locks checked by `lockdep::assert_no_locks_held()`).
    /// - Any installed
    ///   [`DeferredDeleteScope`](crate::kernel::deferred_deleter::DeferredDeleteScope) on the
    ///   calling thread has no aliasing Rust references.
    pub unsafe fn read_user(ptr: UserOutPtr<u8>, len: usize) -> Result<usize, Status> {
        // SAFETY: Discharged directly by the caller's `# Safety` preconditions.
        unsafe { GLOBAL_KTRACE.read_user_impl(ptr, len) }
    }

    /// Starts, stops, or rewinds the global ktrace buffer according to `action`.
    ///
    /// When `action == KTRACE_ACTION_START`, `options` specifies the category group bitmask (`0`
    /// selects `KTRACE_GRP_ALL`); otherwise `options` is ignored.
    pub fn control(action: u32, options: u32) -> Result<(), Status> {
        GLOBAL_KTRACE.control_impl(action, options)
    }

    fn init(&self, bufsize: u32, initial_grpmask: u32) {
        if bufsize == 0 {
            return;
        }

        {
            ksync::lock!(let mut guard = self.control_state().lock_lock());
            assert!(*guard.fields().buffer_size == 0, "KTrace::init called twice");

            let num_cpus = max_num_cpus();
            let raw_percpu_bufsize = bufsize / num_cpus;
            debug_assert!(raw_percpu_bufsize > 0);
            if raw_percpu_bufsize == 0 {
                return;
            }
            let buffer_size = 1u32 << raw_percpu_bufsize.ilog2();
            let base = crate::kernel::koid::generate_range(num_cpus as usize);

            *guard.as_mut().fields_mut().cpu_koid_base = base;
            *guard.as_mut().fields_mut().buffer_size = buffer_size;
        }

        if initial_grpmask != 0 {
            let _ = self.start_impl(initial_grpmask);
        }
    }

    fn control_impl(&self, action: u32, options: u32) -> Result<(), Status> {
        match action {
            KTRACE_ACTION_START => {
                let categories = if options != 0 { options } else { KTRACE_GRP_ALL };
                self.start_impl(categories)
            }
            KTRACE_ACTION_STOP => self.stop_impl(),
            KTRACE_ACTION_REWIND => self.rewind_impl(),
            _ => Err(Status::INVALID_ARGS),
        }
    }

    fn alloc_percpu_buffers(
        &self,
        num_cpus: u32,
        buffer_size: u32,
        cpu_koid_base: u64,
    ) -> Result<Box<[Buffer]>, Status> {
        Box::<[Buffer]>::try_from_fn(num_cpus as usize, |i| {
            let cpu_koid = cpu_koid_from_base(cpu_koid_base, i as u32);
            Buffer::new(buffer_size, cpu_koid).map_err(|status| {
                if !self.is_test() {
                    dprintf!(INFO, "ktrace: cannot alloc buffer {}: {}\n", i, status.into_raw());
                }
                Status::NO_MEMORY
            })
        })
    }

    fn start_impl(&self, categories: u32) -> Result<(), Status> {
        ksync::lock!(let mut guard = self.control_state().lock_lock());

        let cpu_koid_base = *guard.fields().cpu_koid_base;
        if self.buffers().is_none() {
            let buffer_size = *guard.fields().buffer_size;
            if buffer_size == 0 {
                return Err(Status::NO_MEMORY);
            }
            let num_cpus = max_num_cpus();

            // Allocate per-CPU kernel-aspace buffers without holding `lock`, since VM allocation
            // may block waiting for memory.
            let allocated = guard.as_mut().call_unlocked(|| {
                self.alloc_percpu_buffers(num_cpus, buffer_size, cpu_koid_base)
            })?;

            // If a concurrent `start_impl` already published buffers while unlocked, release the
            // losing VMAR mappings outside `KTraceControl::lock`.
            if let Err(unused) = self.buffers.set_once(allocated) {
                guard.as_mut().call_unlocked(|| drop(unused));
            }
        }

        assert!(self.buffers().is_some());

        // If writes are already enabled, a trace session is already active; just update the
        // category bitmask.
        if self.writes_enabled() {
            self.set_categories_bitmask(categories);
            // Report the current values of counters that are only emitted on change, in case
            // their categories were just enabled.
            self.report_starting_cpu_counters();
            return Ok(());
        }

        self.writes_enabled.store(true, Ordering::Release);

        // Report static metadata before enabling arbitrary categories so general trace traffic
        // cannot fill the buffer and drop metadata records, which would leave the trace
        // unreadable.
        self.report_metadata(cpu_koid_base);

        self.set_categories_bitmask(categories);

        // Report the current values of counters that are only emitted on change, so that the
        // trace has a value for each from its start. This must follow setting the categories
        // bitmask, since the records are only written for enabled categories.
        self.report_starting_cpu_counters();

        if !self.is_test() {
            Self::log_started_categories(categories);
        }

        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn log_started_categories(categories: u32) {
        dprintf!(INFO, "Enabled category mask: 0x{:03x}\n", categories);
        dprintf!(INFO, "Trace category states:\n");
        for category in &CATEGORIES {
            let status = if (categories & category.mask) != 0 { "enabled" } else { "disabled" };
            dprintf!(INFO, "  {:<20} : 0x{:03x} : {}\n", category.name, category.mask, status);
        }
    }

    fn report_starting_cpu_counters(&self) {
        // Test instances don't write to the global trace buffers.
        if !self.is_test() {
            crate::kernel::scheduler::report_starting_cpu_counters();
        }
    }

    fn report_metadata(&self, cpu_koid_base: u64) {
        #[cfg(ktest)]
        if let Some(test) = &self.test {
            // Protected by `KTraceControl::lock` in `start_impl`.
            test.report_metadata_count.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // Emit the starting FXT metadata records on `BOOT_CPU_ID` to ensure they appear at the
        // very beginning of CPU 0's trace stream when buffers are read out in CPU order.
        let target_mask = cpu_num_to_mask(BOOT_CPU_ID);
        // SAFETY: `MpIpiTarget::Mask` does not require caller interrupts to be disabled.
        unsafe {
            sync_exec(MpIpiTarget::Mask, target_mask, || {
                self.emit_starting_records(cpu_koid_base);
            });
        }

        // Emit the names of all live processes and threads into the current CPU's buffer (which
        // may not be `BOOT_CPU_ID`). Unlike the magic, initialization, and interned-string records
        // above, FXT process and thread kernel-object records do not need to precede trace events
        // that reference their inline KOIDs.
        crate::object::ktrace_report_live_processes();
        // SAFETY: `!self.is_test()` holds here (`GLOBAL_KTRACE`), and `start_impl` only reaches
        // `report_metadata` when `buffer_size != 0`, which is only set by `GLOBAL_KTRACE.init` in
        // `ktrace_init_hook` (`LK_INIT_LEVEL_USER - 1`), long after `thread::init_early`
        // (`thread_lists_init`) completed during early boot.
        unsafe {
            crate::kernel::thread::ktrace_report_live_threads();
        }
    }

    fn emit_starting_records(&self, cpu_koid_base: u64) {
        let irqd = InterruptDisableGuard::new();
        // SAFETY: `irqd` is locally scoped and never re-enables interrupts before `buf` drops,
        // `ActiveCpuBuffer::write_record` commits every `Reservation` before returning, and no
        // NMI/exception handler invokes ktrace producers.
        let Ok(mut buf) = (unsafe { self.active_cpu_buffer(&irqd) }) else {
            return;
        };

        // 1. Magic number record.
        let magic_ok = buf.write_raw(MAGIC_RECORD_HEADER, &[], &[]);
        debug_assert!(magic_ok);

        // 2. Initialization record (`ticks_per_second`).
        let mut init_hdr = RecordHeader::new();
        init_hdr.set_record_type(RecordType::Initialization).set_record_size(2);
        let init_ok = buf.write_raw(init_hdr.bits(), &[ticks_per_second() as u64], &[]);
        debug_assert!(init_ok);

        // 3. Interned string records.
        // SAFETY:
        // - `zircon/kernel/kernel.ld` aligns the table start with `ALIGN(8)`, retains all entries
        //   via `KEEP(*(__fxt_interned_string_table))`, and defines
        //   `[__start___fxt_interned_string_table, __stop___fxt_interned_string_table)` inside
        //   `.data.rel.ro`. `physboot` applies all kernel ELF relocations before `lk_main` and
        //   hardware write-protects `PT_GNU_RELRO`, preventing any mutable aliases.
        // - All non-empty `__fxt_interned_string_table` entries in the kernel come from
        //   `intern_string!`, `declare_interned_string!`, or C++ `FXT_INTERNED_STRING_SECTION`,
        //   each emitting an initialized, immutable `'static` `InternedString` with alignment
        //   `align_of::<InternedString>() == 8` and no overaligned inputs, so entries are packed
        //   contiguously with no inter-entry padding.
        // - Kernel KASAN builds pass `-asan-globals=0`
        //   (`//zircon/kernel/lib/instrumentation/asan:kasan`), and C++ `SPECIAL_SECTION` sets
        //   `no_sanitize("address")`, preventing sanitizer global redzone padding.
        for interned_string in unsafe { InternedString::iter_section() } {
            let id = interned_string.id();
            if id == InternedString::INVALID_ID || id > InternedString::MAX_ID {
                continue;
            }
            let bytes = interned_string.as_c_str().to_bytes();
            let bytes = &bytes[..bytes.len().min(InternedString::MAX_STRING_LENGTH)];
            let word_size = 1 + bytes.len().div_ceil(8) as u16;
            let mut str_hdr = StringRecordHeader::default();
            str_hdr
                .set_record_size(word_size)
                .set_string_index(id)
                .set_string_len(bytes.len() as u16);
            buf.write_raw(str_hdr.bits(), &[], bytes);
        }

        // 4. Per-CPU kernel-object records (`cpu-{i}`).
        for cpu in 0..max_num_cpus() {
            Self::emit_cpu_object_record(&mut buf, cpu, cpu_koid_base);
        }
    }

    #[cold]
    #[inline(never)]
    fn emit_cpu_object_record(buf: &mut ActiveCpuBuffer<'_>, cpu: u32, cpu_koid_base: u64) {
        let mut name_buf = [0u8; 16];
        let name_bytes = kprint::kformat!(&mut name_buf, "cpu-{}", cpu);

        buf.write_kernel_object(
            Self::timestamp(),
            cpu_koid_from_base(cpu_koid_base, cpu),
            ZX_OBJ_TYPE_THREAD,
            StringRef::from_bytes(name_bytes),
            &[
                Argument::new(PROCESS_STR, Koid(NO_PROCESS_KOID)),
                Argument::new(JOB_STR, Koid(NO_PROCESS_KOID)),
            ],
        );
    }

    fn stop_impl(&self) -> Result<(), Status> {
        ksync::lock!(let _guard = self.control_state().lock_lock());

        let Some(buffers) = self.buffers() else {
            return Ok(());
        };

        self.quiesce_writes();
        for buf in buffers {
            let irqd = InterruptDisableGuard::new();
            // Ignore failure if the trace buffer still lacks space for the drop-stats event.
            //
            // SAFETY: `_guard` (`KTraceControl::lock`) serializes all control operations on
            // `self`, and `quiesce_writes()` above guarantees zero active or future producers on
            // `buf` across all online, offline, and unplugging CPUs while `writes_enabled` remains
            // `false`. `irqd` disables interrupts on this CPU for the duration of the call with no
            // producer reentrancy.
            let _ = unsafe { buf.emit_drop_stats(&irqd) };
        }

        Ok(())
    }

    fn rewind_impl(&self) -> Result<(), Status> {
        ksync::lock!(let _guard = self.control_state().lock_lock());

        let Some(buffers) = self.buffers() else {
            return Ok(());
        };

        self.quiesce_writes();
        for buf in buffers {
            // SAFETY: `_guard` (`KTraceControl::lock`) excludes all concurrent `read_user_impl`
            // and `rewind_impl` consumers on `self`, guaranteeing single-consumer exclusivity on
            // `buf` with no reentrancy.
            let _ = unsafe { buf.drain() };
            let irqd = InterruptDisableGuard::new();
            // SAFETY: `_guard` serializes control operations, `quiesce_writes()` guarantees zero
            // active or future producers on `buf` across all CPUs, and `irqd` disables interrupts
            // on this CPU with no producer reentrancy.
            unsafe { buf.reset_drop_stats(&irqd) };
        }

        Ok(())
    }

    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Interrupts are enabled (`!ints_disabled()`) and blocking is permitted
    ///   (`!blocking_disallowed()`), and the calling CPU is executing in blockable kernel thread
    ///   context with a valid, initialized `THREAD_RUNNING` current
    ///   [`Thread`](crate::kernel::thread::Thread) that is either a user thread or a kernel thread
    ///   with an attached initialized, non-unified `Type::User` `VmAspace`.
    /// - Zero locks of any kind are held by the caller on entry (including untracked spinlocks
    ///   (`arch_num_spinlocks_held() == 0`), untracked mutexes, and active `ChainLockTransaction`s,
    ///   not only lockdep-tracked locks checked by `lockdep::assert_no_locks_held()`).
    /// - Any installed
    ///   [`DeferredDeleteScope`](crate::kernel::deferred_deleter::DeferredDeleteScope) on the
    ///   calling thread has no aliasing Rust references.
    unsafe fn read_user_impl(&self, ptr: UserOutPtr<u8>, len: usize) -> Result<usize, Status> {
        // User-copy fault resolution may block while holding `KTraceControl::lock` untracked
        // (an outermost control mutex never acquired on any page-fault path), so ensure the caller
        // holds no locks on entry.
        lockdep::assert_no_locks_held();

        ksync::lock!(let mut guard = self.control_state().lock_lock());

        let buffer_size = *guard.fields().buffer_size;
        let total_size = (buffer_size as usize) * (max_num_cpus() as usize);

        // A null `ptr` queries the buffer size needed to read all per-CPU buffers.
        if ptr.is_null() {
            return Ok(total_size);
        }

        if len > u32::MAX as usize {
            return Err(Status::INVALID_ARGS);
        }

        let Some(buffers) = self.buffers() else {
            return Ok(0);
        };

        // Eventually, this should support users passing in buffers smaller than the sum of the
        // size of all per-CPU buffers, but for now we do not allow this.
        if len < total_size {
            return Err(Status::INVALID_ARGS);
        }

        // Coalesce potential user page faults across all currently readable per-CPU data into a
        // single bulk soft-fault before copying out. Safe to perform user-copy fault resolution
        // while holding `KTraceControl::lock` because it is an outermost control mutex never
        // acquired on any page-fault or deferred-deletion destructor path.
        let initial_available =
            buffers.iter().map(|buf| buf.available_bytes() as usize).sum::<usize>().min(len);
        let (bytes_read, copy_err) = guard.as_mut().call_untracked(|_| {
            let mut prefaulted_len: usize = 0;
            let prefault_to = |prefaulted_len: &mut usize, target_len: usize| {
                let fault_len = target_len - *prefaulted_len;
                let fault_va = untagged_user_vaddr(ptr.element_offset(*prefaulted_len));
                // SAFETY: By `# Safety`, interrupts are enabled (`!ints_disabled()`) and blocking
                // is permitted (`!blocking_disallowed()`) in `THREAD_RUNNING` thread context on
                // either a user thread or a kernel thread with an attached initialized, non-unified
                // `Type::User` `VmAspace`, zero caller locks of any kind (including spinlocks,
                // lockdep-tracked locks, and `ChainLockTransaction`s) are held, and any installed
                // `DeferredDeleteScope` on the calling thread has no aliasing Rust references.
                // `KTraceControl::lock` is an untracked outermost control mutex acquired only by
                // `KTrace` init/control/read operations and never by VM fault, page-request, or
                // queued deferred-deletion object destructors. `fault_len > 0` because callers
                // ensure `target_len > *prefaulted_len`.
                let _ = unsafe {
                    crate::kernel::thread::soft_fault_in_range(
                        fault_va,
                        crate::vm::fault::flag::USER | crate::vm::fault::flag::WRITE,
                        fault_len,
                    )
                };
                *prefaulted_len = target_len;
            };

            if initial_available > 0 {
                prefault_to(&mut prefaulted_len, initial_available);
            }

            let mut bytes_read: usize = 0;
            for buf in buffers {
                let copy_fn = |byte_offset: u32, src: &[u8]| -> Result<(), Status> {
                    if src.is_empty() {
                        return Ok(());
                    }

                    let seg_start = bytes_read + byte_offset as usize;
                    let seg_end = seg_start + src.len();
                    // If concurrent producers appended data beyond the initial pre-faulted
                    // snapshot, bulk-fault only the newly covered tail before copying. Because
                    // `SpscBuffer::read` advances contiguously from offset 0 and aborts on the
                    // first error, `seg_start <= prefaulted_len` holds on every call.
                    if seg_end > prefaulted_len {
                        core::hint::cold_path();
                        prefault_to(&mut prefaulted_len, seg_end);
                    }

                    ptr.element_offset(seg_start).copy_slice_to_user(src)
                };

                // SAFETY: `guard` (`KTraceControl::lock`) is held across the entire read loop
                // (including `call_untracked` user copies), excluding all concurrent
                // `read_user_impl` and `rewind_impl` (`drain`) callers on `self`, and `copy_fn`
                // only faults in / copies user memory without reentrantly calling `read` or
                // `drain` on `buf`.
                match unsafe { buf.read(copy_fn, buffer_size) } {
                    Ok(read) => {
                        bytes_read += read as usize;
                    }
                    Err(status) => {
                        return (bytes_read, Some(status));
                    }
                }
            }

            (bytes_read, None)
        });

        if let Some(status) = copy_err {
            if !self.is_test() {
                dprintf!(INFO, "failed to copy out ktrace data: {}\n", status.into_raw());
            }
            // If we copied some data from a previous buffer, we have to return the fact that we
            // did so here. Otherwise, that data will be lost because earlier per-CPU ring buffers'
            // read cursors were already advanced.
            if bytes_read != 0 {
                return Ok(bytes_read);
            }
            return Err(status);
        }

        Ok(bytes_read)
    }

    /// Out-of-line helper to write an FXT kernel object record.
    #[doc(hidden)]
    #[inline(never)]
    #[cold]
    pub fn emit_kernel_object(
        koid: u64,
        obj_type: u32,
        name: StringRef<'_>,
        args: &[Argument<'_>],
    ) {
        Self::with_instance(|ktrace| {
            let irqd = InterruptDisableGuard::new();
            // SAFETY: `irqd` is locally scoped and never re-enables interrupts before `buf` drops,
            // `ActiveCpuBuffer::write_record` commits every `Reservation` before returning, and no
            // NMI/exception handler invokes ktrace producers.
            if let Ok(mut buf) = unsafe { ktrace.active_cpu_buffer(&irqd) } {
                buf.write_kernel_object(Self::timestamp(), koid, obj_type, name, args);
            }
        });
    }

    /// Writes an FXT event record into the current CPU's trace buffer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `irqd` disables interrupts on the current CPU for the duration of this call (interrupts
    ///   are not re-enabled via `arch_rs::enable_ints` / `arch_interrupt_restore` or non-LIFO drop
    ///   of `irqd`).
    /// - No uncommitted [`Reservation`] for the current CPU's buffer in `self` is live when this
    ///   method is called, and no concurrent or NMI/exception-reentrant producer operation overlaps
    ///   on the current CPU's buffer in `self`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn write_event(
        &self,
        irqd: &InterruptDisableGuard,
        event_type: EventType,
        context: Context,
        category: &Category,
        name: &InternedString,
        timestamp: InstantBootTicks,
        trailing_word: Option<u64>,
        args1: &[Argument<'_>],
        args2: &[Argument<'_>],
    ) {
        // SAFETY: Upheld directly by this method's `# Safety` contract.
        let Ok(mut buf) = (unsafe { self.active_cpu_buffer(irqd) }) else {
            return;
        };

        let (process_koid, thread_koid) = match context {
            Context::Thread => {
                let raw_thread = current_get();
                if raw_thread.is_null() {
                    return;
                }
                // SAFETY: Interrupts are disabled (`irqd`), pinning execution to the current CPU,
                // and `active_cpu_buffer` verified `mp::is_cpu_online`:
                // - On `BOOT_CPU_ID`, `thread::init_early` installs the bootstrap `Thread` before
                //   CPU 0 is marked online.
                // - On secondary CPUs, `aarch64` and `riscv64` set `is_cpu_online` only after
                //   `secondary_cpu_init_early` installs an initialized `Thread`. On `x86_64`,
                //   initial AP bringup keeps `current_get()` null until
                //   `secondary_cpu_init_early` installs an initialized `Thread`, while CPU
                //   hot-replug (`finish_secondary_entry`) does not clear `%gs`'s `current_thread`
                //   on unplug, so between `mp::set_curr_cpu_online()` and
                //   `secondary_cpu_init_early`, `current_get()` points to that CPU's permanently
                //   live `'static` `idle_power_thread` from the prior online epoch.
                // - On CPU hot-unplug, `is_cpu_online` is cleared before thread teardown.
                // Thus non-null `raw_thread` points to a valid, live `Thread` on this CPU.
                let Some(thread) = (unsafe { ThreadPtr::from_raw(raw_thread) }) else {
                    return;
                };
                // SAFETY: `thread` points to the current CPU's valid, live `Thread` for the
                // duration of `irqd`.
                let FxtRef { pid, tid } = unsafe { thread.fxt_ref() };
                (pid, tid)
            }
            Context::Cpu => (NO_PROCESS_KOID, buf.thread_koid()),
        };

        buf.write_record(
            &[timestamp.0 as u64, process_koid, thread_koid],
            &[],
            args1,
            args2,
            trailing_word,
            |total_words, arg_count| {
                let mut header = EventRecordHeader::default();
                header
                    .set_record_size(total_words)
                    .set_event_type(event_type)
                    .set_arg_count(arg_count)
                    .set_category_ref(category.label().id())
                    .set_name_ref(name.id());
                header.bits()
            },
        );
    }

    /// Out-of-line 6-register helper for simple FXT events (`Instant`, `DurationBegin`,
    /// `DurationEnd`), sampling the timestamp inside `InterruptDisableGuard`.
    #[doc(hidden)]
    #[inline(never)]
    #[cold]
    pub fn emit_simple_event(
        event_type: EventType,
        context: Context,
        category: &Category,
        name: &InternedString,
        args: &[Argument<'_>],
    ) {
        Self::with_instance(|ktrace| {
            let irqd = InterruptDisableGuard::new();
            let timestamp = Self::timestamp();
            // SAFETY: `irqd` is locally scoped and never re-enables interrupts during this call,
            // `ActiveCpuBuffer::write_record` commits every `Reservation` before returning, and no
            // NMI/exception handler invokes ktrace producers.
            unsafe {
                ktrace.write_event(
                    &irqd,
                    event_type,
                    context,
                    category,
                    name,
                    timestamp,
                    None,
                    args,
                    &[],
                );
            }
        });
    }

    /// Out-of-line helper for FXT events carrying a trailing payload, sampling the timestamp
    /// inside `InterruptDisableGuard`.
    #[doc(hidden)]
    #[inline(never)]
    #[cold]
    pub fn emit_event_now(
        event_type: EventType,
        trailing_word: u64,
        context: Context,
        category: &Category,
        name: &InternedString,
        args: &[Argument<'_>],
    ) {
        Self::with_instance(|ktrace| {
            let irqd = InterruptDisableGuard::new();
            let timestamp = Self::timestamp();
            // SAFETY: `irqd` is locally scoped and never re-enables interrupts during this call,
            // `ActiveCpuBuffer::write_record` commits every `Reservation` before returning, and no
            // NMI/exception handler invokes ktrace producers.
            unsafe {
                ktrace.write_event(
                    &irqd,
                    event_type,
                    context,
                    category,
                    name,
                    timestamp,
                    Some(trailing_word),
                    args,
                    &[],
                );
            }
        });
    }

    /// Out-of-line helper for FXT events carrying an explicit timestamp and/or trailing payload.
    #[doc(hidden)]
    #[inline(never)]
    #[cold]
    pub fn emit_event(
        kind: EventKind,
        context: Context,
        category: &Category,
        name: &InternedString,
        timestamp: InstantBootTicks,
        args: &[Argument<'_>],
    ) {
        Self::with_instance(|ktrace| {
            let irqd = InterruptDisableGuard::new();
            let (event_type, trailing_word) = kind.into_wire();
            // SAFETY: `irqd` is locally scoped and never re-enables interrupts during this call,
            // `ActiveCpuBuffer::write_record` commits every `Reservation` before returning, and no
            // NMI/exception handler invokes ktrace producers.
            unsafe {
                ktrace.write_event(
                    &irqd,
                    event_type,
                    context,
                    category,
                    name,
                    timestamp,
                    trailing_word,
                    args,
                    &[],
                );
            }
        });
    }

    #[inline(never)]
    #[cold]
    fn emit_scope_complete(
        category: &Category,
        name: &InternedString,
        start_time: InstantBootTicks,
        end_time: InstantBootTicks,
        context: Context,
        args1: &[Argument<'_>],
        args2: &[Argument<'_>],
    ) {
        Self::with_instance(|ktrace| {
            let irqd = InterruptDisableGuard::new();
            // SAFETY: `irqd` is locally scoped and never re-enables interrupts during this call,
            // `ActiveCpuBuffer::write_record` commits every `Reservation` before returning, and no
            // NMI/exception handler invokes ktrace producers.
            unsafe {
                ktrace.write_event(
                    &irqd,
                    EventType::DurationComplete,
                    context,
                    category,
                    name,
                    start_time,
                    Some(end_time.0 as u64),
                    args1,
                    args2,
                );
            }
        });
    }

    /// Out-of-line helper to write an FXT context switch record.
    #[doc(hidden)]
    #[inline(never)]
    #[cold]
    pub fn emit_context_switch(
        cpu: u16,
        outgoing_thread_state: u32,
        outgoing_tid: u64,
        incoming_tid: u64,
        args: &[Argument<'_>],
    ) {
        Self::with_instance(|ktrace| {
            let irqd = InterruptDisableGuard::new();
            // SAFETY: `irqd` is locally scoped and never re-enables interrupts before `buf` drops,
            // `ActiveCpuBuffer::write_record` commits every `Reservation` before returning, and no
            // NMI/exception handler invokes ktrace producers.
            let Ok(mut buf) = (unsafe { ktrace.active_cpu_buffer(&irqd) }) else {
                return;
            };
            let timestamp = Self::timestamp();
            buf.write_record(
                &[timestamp.0 as u64, outgoing_tid, incoming_tid],
                &[],
                args,
                &[],
                None,
                |total_words, arg_count| {
                    let mut header = ContextSwitchRecordHeader::default();
                    header
                        .set_record_size(total_words)
                        .set_arg_count(arg_count)
                        .set_cpu_number(cpu)
                        .set_thread_state((outgoing_thread_state & 0xf) as u8);
                    header.bits()
                },
            );
        });
    }

    /// Out-of-line helper to write an FXT thread wakeup record.
    #[doc(hidden)]
    #[inline(never)]
    #[cold]
    pub fn emit_thread_wakeup(cpu: u16, incoming_tid: u64, args: &[Argument<'_>]) {
        Self::with_instance(|ktrace| {
            let irqd = InterruptDisableGuard::new();
            // SAFETY: `irqd` is locally scoped and never re-enables interrupts before `buf` drops,
            // `ActiveCpuBuffer::write_record` commits every `Reservation` before returning, and no
            // NMI/exception handler invokes ktrace producers.
            let Ok(mut buf) = (unsafe { ktrace.active_cpu_buffer(&irqd) }) else {
                return;
            };
            let timestamp = Self::timestamp();
            buf.write_record(
                &[timestamp.0 as u64, incoming_tid],
                &[],
                args,
                &[],
                None,
                |total_words, arg_count| {
                    let mut header = ThreadWakeupRecordHeader::default();
                    header
                        .set_record_size(total_words)
                        .set_arg_count(arg_count)
                        .set_cpu_number(cpu);
                    header.bits()
                },
            );
        });
    }
}

fn ktrace_early_init_hook(_level: init::LkInitLevel) {
    // SAFETY: Single-threaded initialization on `BOOT_CPU_ID` during early boot at
    // `LK_INIT_LEVEL_EARLIEST` with interrupts disabled before any secondary CPUs or concurrent
    // threads exist, so initialization is serialized with respect to all accesses.
    let Ok(()) = unsafe { Pin::static_ref(&GLOBAL_KTRACE_CONTROL).init_pin(KTraceControl::init()) };
}

init::lk_init_hook!(ktrace_early, ktrace_early_init_hook, init::LK_INIT_LEVEL_EARLIEST);

fn ktrace_init_hook(_level: init::LkInitLevel) {
    let opts = BootOptions::get();
    let bufsize = match bufsize_mib_to_bytes(opts.ktrace_bufsize) {
        Ok(bytes) => bytes,
        Err(clamped) => {
            dprintf!(
                INFO,
                "ktrace_init: bufsize {} MiB overflows u32, clamping to {} bytes\n",
                opts.ktrace_bufsize,
                clamped,
            );
            clamped
        }
    };
    let initial_grpmask = opts.ktrace_grpmask;

    dprintf!(INFO, "ktrace_init: bufsize={} grpmask={:x}\n", bufsize, initial_grpmask);

    if bufsize == 0 {
        dprintf!(INFO, "ktrace: disabled\n");
        return;
    }

    dprintf!(INFO, "Trace categories:\n");
    for category in &CATEGORIES {
        dprintf!(INFO, "  {:<20} : 0x{:03x}\n", category.name, category.mask);
    }

    if initial_grpmask == 0 {
        dprintf!(INFO, "ktrace: delaying buffer allocation\n");
    }

    let mut delete_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
    // SAFETY: `delete_scope` is fresh stack storage not active on any thread, and
    // `_deferred_delete` drops normally at function exit. `ktrace_init_hook` runs at
    // `LK_INIT_LEVEL_USER - 1` on the initialized `bootstrap2` thread in blockable thread context
    // (`!blocking_disallowed()`) with interrupts enabled and no locks held.
    let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };
    GLOBAL_KTRACE.init(bufsize, initial_grpmask);
}

// Finish initialization before starting userspace (i.e. before debug syscalls can occur).
init::lk_init_hook!(ktrace, ktrace_init_hook, init::LkInitLevel(init::LK_INIT_LEVEL_USER.0 - 1));
