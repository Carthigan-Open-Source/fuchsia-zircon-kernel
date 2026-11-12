// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::page::{VmPageDoublyLinkedList, VmPagePtr};
use crate::kernel::event::Event;
use core::fmt;
use core::marker::{PhantomData, PhantomPinned};
use core::pin::Pin;
use core::ptr::NonNull;
use fbl::{HasRefCount, Recyclable, RefCounted, RefPtr};
use page_bindings::vm_page_t;
use page_source_bindings as bindings;
use pin_init::pin_data;
use zr::{Opaque, pin_init_ffi, static_assert, unsafe_pinned_drop_ffi};
use zx_status::Status;
use zx_types::{ZX_KOID_INVALID, ZX_MAX_NAME_LEN, zx_koid_t};

/// The different types of page requests that can exist.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageRequestType {
    /// Request to provide the initial contents for the page.
    Read = 0,
    /// Request to alter contents of the page, i.e. transition it from clean to dirty.
    Dirty = 1,
    /// Request to write back modified page contents back to the source.
    Writeback = 2,
}

static_assert!(size_of::<PageRequestType>() == size_of::<bindings::page_request_type>());
static_assert!(align_of::<PageRequestType>() == align_of::<bindings::page_request_type>());
static_assert!(PageRequestType::Read as u32 == bindings::page_request_type::READ as u32);
static_assert!(PageRequestType::Dirty as u32 == bindings::page_request_type::DIRTY as u32);
static_assert!(PageRequestType::Writeback as u32 == bindings::page_request_type::WRITEBACK as u32);
static_assert!(PageRequestType::COUNT == bindings::page_request_type::COUNT as usize);

impl PageRequestType {
    /// Number of page request types.
    pub const COUNT: usize = 3;

    /// Returns a human readable name for this `PageRequestType`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "READ",
            Self::Dirty => "DIRTY",
            Self::Writeback => "WRITEBACK",
        }
    }
}

impl TryFrom<u32> for PageRequestType {
    type Error = u32;

    /// Converts the raw `page_request_type` value `value`, failing for out-of-range values.
    fn try_from(value: u32) -> Result<Self, u32> {
        match value {
            x if x == Self::Read as u32 => Ok(Self::Read),
            x if x == Self::Dirty as u32 => Ok(Self::Dirty),
            x if x == Self::Writeback as u32 => Ok(Self::Writeback),
            other => Err(other),
        }
    }
}

impl fmt::Display for PageRequestType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// These properties are constant per `PageProvider` type, so a given `VmCowPages` can query and
/// cache these properties once (if it has a `PageSource`) and know they won't change after that.
/// This also avoids per-property plumbing via `PageSource`.
pub type PageSourceProperties = bindings::PageSourceProperties;

/// Wrapper around tracking multiple different page requests that might need waiting. Only one
/// individual request is allowed to be considered 'active' at a time as the one that next needs
/// waiting on. Tracking whether a request is active is, depending on the request type, partially
/// automatic and partially requiring additional input from the user.
/// The PageRequest and LazyPageRequest access methods do not currently have a way to enforce that
/// those specific types of requests are made with the returned objects, however this could change
/// and callers are expected to use the correct method.
/// TODO(adanis): Implement an enforcement strategy.
#[pin_data(PinnedDrop)]
#[repr(transparent)]
pub struct MultiPageRequest {
    /// The optional inner `PageRequest` can appear in intrusive containers, so this object must be
    /// pinned.
    #[pin]
    opaque: Opaque<bindings::MultiPageRequest>,
}

unsafe_pinned_drop_ffi!(MultiPageRequest, bindings::cpp_multi_page_request_destroy);

static_assert!(size_of::<MultiPageRequest>() == size_of::<bindings::MultiPageRequest>());
static_assert!(align_of::<MultiPageRequest>() == align_of::<bindings::MultiPageRequest>());

impl MultiPageRequest {
    /// Returns an in-place initializer for stack-pinning a `MultiPageRequest`.
    pub fn new() -> impl pin_init::PinInit<Self> {
        pin_init_ffi!(bindings::cpp_multi_page_request_construct)
    }

    /// Waits on the currently active page request.
    pub fn wait(self: Pin<&mut Self>, suspendable: bool) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to a valid, pinned `MultiPageRequest`.
        Status::ok(unsafe { bindings::cpp_multi_page_request_wait(self.as_raw(), suspendable) })
    }

    /// Cancel all requests and have no active request.
    pub fn cancel_requests(self: Pin<&mut Self>) {
        // SAFETY: Calling C++ CancelRequests on the pinned instance does not move it.
        unsafe { bindings::cpp_multi_page_request_cancel_requests(self.as_raw()) }
    }

    /// Returns a raw pointer to the underlying C++ `MultiPageRequest`.
    ///
    /// Callers must not use the returned raw pointer to move the object in memory.
    pub fn as_raw(self: Pin<&mut Self>) -> *mut bindings::MultiPageRequest {
        self.opaque.get()
    }

    /// Retrieve the anonymous page request. The caller may or may not arm the
    /// `AnonymousPageRequest`, if it does the anonymous request becomes considered active and no
    /// other request may be retrieved.
    #[inline]
    pub fn get_anonymous(
        self: Pin<&mut Self>,
    ) -> &mut super::anonymous_page_request::AnonymousPageRequest {
        // SAFETY: `self.as_raw()` points to a valid `MultiPageRequest`. The C++ method returns
        // a pointer to its inline `AnonymousPageRequest`, which is valid and uniquely borrowed
        // for the lifetime of `self`.
        unsafe { &mut *bindings::cpp_multi_page_request_get_anonymous(self.as_raw()).cast() }
    }

    /// Retrieve and commit to initializing the page request for read. After calling this it is
    /// assumed that the page request will be made waitable and no other request may be retrieved.
    ///
    /// # Safety
    ///
    /// No request may currently be active on `self`. Because this marks the read request active,
    /// the caller must either initialize the returned request via [`PageSource::get_pages`] (such
    /// that it returns `Err(Status::SHOULD_WAIT)`) before calling [`MultiPageRequest::wait`], or
    /// call [`MultiPageRequest::cancel_requests`] before waiting.
    #[inline]
    pub unsafe fn get_read_request(self: Pin<&mut Self>) -> Pin<&mut PageRequestRef> {
        // SAFETY: `self.as_raw()` points to a valid `MultiPageRequest`. The C++ method returns a
        // pointer to its inline `PageRequest`. Since `self` is pinned, the inline struct is
        // also pinned.
        unsafe {
            let ptr = bindings::cpp_multi_page_request_get_read_request(self.as_raw()).cast();
            Pin::new_unchecked(&mut *ptr)
        }
    }

    /// Retrieve a lazy accessor to page request. If a dirty request is generated the caller must
    /// then call `made_dirty_request` so that this helper knows that the page request is active
    /// and should be waited on.
    #[inline]
    pub fn get_lazy_dirty_request(self: Pin<&mut Self>) -> Pin<&mut LazyPageRequest> {
        // SAFETY: `self.as_raw()` points to a valid `MultiPageRequest`.
        unsafe {
            let ptr = bindings::cpp_multi_page_request_get_lazy_dirty_request(self.as_raw()).cast();
            Pin::new_unchecked(&mut *ptr)
        }
    }

    /// Indicate that the page request retrieved by `get_lazy_dirty_request` was used and should be
    /// waited on.
    ///
    /// # Safety
    ///
    /// No request may currently be active on `self`, and the request retrieved via
    /// [`MultiPageRequest::get_lazy_dirty_request`] must have been initialized by a call to
    /// [`PageSource::request_dirty_transition`] that returned `Err(Status::SHOULD_WAIT)` (or must
    /// be cancelled via [`MultiPageRequest::cancel_requests`] before calling
    /// [`MultiPageRequest::wait`]).
    #[inline]
    pub unsafe fn made_dirty_request(self: Pin<&mut Self>) {
        // SAFETY: `self.as_raw()` points to a valid `MultiPageRequest`.
        unsafe { bindings::cpp_multi_page_request_made_dirty_request(self.as_raw()) }
    }
}

/// Wrapper around PageRequest that performs construction on first access. This is useful when a
/// PageRequest needs to be allocated eagerly in case it is used, even if the common case is that it
/// will not be needed.
#[repr(transparent)]
pub struct LazyPageRequest {
    opaque: Opaque<bindings::LazyPageRequest>,
}

impl LazyPageRequest {
    /// Initialize and return the internal `PageRequest`.
    #[inline]
    pub fn get(self: Pin<&mut Self>) -> Pin<&mut PageRequestRef> {
        // SAFETY: `self` is pinned.
        let raw = unsafe { self.get_unchecked_mut().opaque.get() };
        // SAFETY: `raw` points to a valid `LazyPageRequest`.
        unsafe { Pin::new_unchecked(&mut *bindings::cpp_lazy_page_request_get(raw).cast()) }
    }

    /// Returns whether this request has been initialized.
    #[inline]
    pub fn is_initialized(&self) -> bool {
        // SAFETY: `self.opaque.get()` points to a valid `LazyPageRequest`.
        unsafe { bindings::cpp_lazy_page_request_is_initialized(self.opaque.get()) }
    }
}

/// Opaque client handle to a `PageRequest` owned by a `MultiPageRequest` or `LazyPageRequest`.
///
/// Unlike [`PageRequest`], which represents a provider-owned request view read through the
/// `PageProvider::get_request_*` accessors and with intrusive list membership, `PageRequestRef`
/// is used by requestors (`VmCowPages` / `VmObject`) solely to initialize a request via
/// [`PageSource::get_pages`] or [`PageSource::request_dirty_transition`].
#[repr(C)]
pub struct PageRequestRef {
    raw: Opaque<bindings::PageRequest>,
    phantom: PhantomData<PhantomPinned>,
}

impl PageRequestRef {
    /// Domain-specific conversion: returns raw pointer for `PageRequestRef`.
    pub fn as_raw(self: Pin<&mut Self>) -> *mut bindings::PageRequest {
        // SAFETY: Obtaining a raw pointer to `raw` does not move the pinned object.
        unsafe { self.get_unchecked_mut().raw.get() }
    }
}

/// A request for pages from a `PageSource`.
///
/// `PageRequest`s are allocated and owned by C++ (they serve as the allocation of all data needed
/// by all parties involved in a request), and page providers only ever observe them through
/// references or pointers handed over the FFI boundary while the request is owned by the provider
/// (i.e. from `SendAsyncRequest` or `SwapAsyncRequest` until `ClearAsyncRequest` or
/// `SwapAsyncRequest` returns). During that window C++ `PageSource` sets `provider_owned_` and
/// holds the request's `type_`, `offset_`, `len_` and `vmo_debug_info_` fields constant so the
/// provider can read them through the `PageProvider::get_request_*` accessors. A `PageRequest` can
/// appear in intrusive containers, so it must never be moved by Rust.
#[repr(C)]
pub struct PageRequest {
    raw: Opaque<bindings::PageRequest>,
    phantom: PhantomData<PhantomPinned>,
}

impl PageRequest {
    /// Domain-specific conversion: returns raw pointer for `PageRequest`.
    pub fn as_raw(&self) -> *mut bindings::PageRequest {
        self.raw.get()
    }

    /// Returns whether this request is currently in a `PageProviderTag` list.
    pub fn in_container(&self) -> bool {
        fbl::DoublyLinkedListContainable::<PageRequest, PageProviderTag>::get_node(self)
            .in_container()
    }
}

/// Tag for the list owned by the page provider, for tracking outstanding requests.
///
/// This names the same node as the C++ `PageProviderTag`, so a `PageRequest` may be in at most
/// one `PageProviderTag` list across both languages at a time. `PageRequest`s are owned by C++, so
/// lists of this tag hold unmanaged pointers and do not keep their members alive.
pub struct PageProviderTag;

// Mirrors the C++ `PageProviderNodeState` layout assertions in `page_source_ffi.cc`.
static_assert!(
    size_of::<fbl::DoublyLinkedListNode<PageRequest>>() == 2 * size_of::<*mut PageRequest>()
);
static_assert!(
    align_of::<fbl::DoublyLinkedListNode<PageRequest>>() == align_of::<*mut PageRequest>()
);

impl fbl::DoublyLinkedListContainable<PageRequest, PageProviderTag> for PageRequest {
    fn get_node(&self) -> &fbl::DoublyLinkedListNode<PageRequest> {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageRequest`, and the accessor
        // only computes the address of its `PageProviderTag` node state.
        let node = unsafe { bindings::cpp_page_request_provider_node(self.as_raw()) };
        // SAFETY: `node` points to the `fbl::DoublyLinkedListNodeState<PageRequest*>` within
        // `self`, and so lives as long as `self`. That type is layout-compatible with
        // `fbl::DoublyLinkedListNode<PageRequest>` (a `#[repr(C)]` pair of `next` and `prev`
        // pointers, as asserted by `page_source_ffi.cc`), and its pointers target the
        // `PageRequest` itself, which has the same address as the Rust facade. The node's fields
        // are `UnsafeCell`s, so C++ mutating them through its own lists does not invalidate this
        // shared reference.
        unsafe { &*node.cast::<fbl::DoublyLinkedListNode<PageRequest>>() }
    }
}

/// Interface for providing pages to a VMO through page requests.
///
/// This is a facade for the C++ `PageProvider` interface, whose virtual methods are reached
/// through the `cpp_page_provider_*` shims in `page_source_ffi.cc`. The object is owned by C++,
/// and Rust only ever observes it through pointers handed over the FFI boundary.
#[repr(C)]
pub struct PageProvider {
    raw: Opaque<bindings::PageProvider>,
    phantom: PhantomData<PhantomPinned>,
}

impl HasRefCount for PageProvider {
    fn ref_count(&self) -> &RefCounted {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider`, and
        // `cpp_page_provider_get_ref_counted` returns a valid pointer to its `fbl::RefCounted`
        // base.
        unsafe {
            &*(bindings::cpp_page_provider_get_ref_counted(self.as_raw()).cast::<RefCounted>())
        }
    }
}

// SAFETY: `PageProvider` is a C++ `fbl::RefCounted` object freed via `cpp_page_provider_free`.
unsafe impl Recyclable for PageProvider {
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: Caller guarantees `ptr` points to a valid `PageProvider` with zero remaining
        // references.
        unsafe {
            bindings::cpp_page_provider_free(ptr.as_ptr().cast());
        }
    }
}

// SAFETY: `PageProvider` implementations are internally synchronized and may be used from any
// thread.
unsafe impl Send for PageProvider {}
// SAFETY: See the `Send` implementation above.
unsafe impl Sync for PageProvider {}

impl PageProvider {
    /// Domain-specific conversion: returns raw pointer for `PageProvider`.
    pub fn as_raw(&self) -> *mut bindings::PageProvider {
        self.raw.get()
    }

    /// Domain-specific conversion: constructs a `RefPtr<PageProvider>` from an exported pointer.
    ///
    /// # Safety
    ///
    /// `ptr` must be a valid pointer to a C++ `PageProvider` with an owned reference count, or
    /// null.
    pub unsafe fn from_raw(ptr: *mut bindings::PageProvider) -> Option<RefPtr<Self>> {
        // SAFETY: Caller guarantees `ptr` is null or a valid `PageProvider` with an owned
        // reference.
        unsafe { RefPtr::try_from_raw(ptr.cast::<Self>()) }
    }

    // Methods a PageProvider implementation can use to retrieve fields from a PageRequest.

    /// Returns the type of `request`.
    ///
    /// # Safety
    ///
    /// `request` must currently be owned by the calling provider. `PageSource` hands a request to
    /// the provider before calling `send_async_request(request)` (or `swap_async_request` with it
    /// as `new_req`) and takes it back once `clear_async_request(request)` (or `swap_async_request`
    /// with it as `old`) returns, and only modifies a request's type, offset, length and VMO debug
    /// info while it is not owned by the provider.
    #[inline]
    pub unsafe fn get_request_type(request: &PageRequest) -> PageRequestType {
        // SAFETY: The caller guarantees `request` is owned by the provider, so its `type_` is
        // initialized and not concurrently modified.
        let raw = unsafe { bindings::cpp_page_provider_get_request_type(request.as_raw()) };
        PageRequestType::try_from(raw).expect("invalid page request type")
    }

    /// Returns the offset of `request`.
    ///
    /// # Safety
    ///
    /// `request` must currently be owned by the calling provider, as for
    /// [`PageProvider::get_request_type`].
    #[inline]
    pub unsafe fn get_request_offset(request: &PageRequest) -> u64 {
        // SAFETY: The caller guarantees `request` is owned by the provider, so its `offset_` is
        // initialized and not concurrently modified.
        unsafe { bindings::cpp_page_provider_get_request_offset(request.as_raw()) }
    }

    /// Returns the length of `request`.
    ///
    /// # Safety
    ///
    /// `request` must currently be owned by the calling provider, as for
    /// [`PageProvider::get_request_type`].
    #[inline]
    pub unsafe fn get_request_len(request: &PageRequest) -> u64 {
        // SAFETY: The caller guarantees `request` is owned by the provider, so its `len_` is
        // initialized and not concurrently modified.
        unsafe { bindings::cpp_page_provider_get_request_len(request.as_raw()) }
    }

    /// Returns the id of the VMO `request` is for.
    ///
    /// # Safety
    ///
    /// `request` must currently be owned by the calling provider, as for
    /// [`PageProvider::get_request_type`].
    #[inline]
    pub unsafe fn get_request_vmo_id(request: &PageRequest) -> u64 {
        // SAFETY: The caller guarantees `request` is owned by the provider, so its
        // `vmo_debug_info_` is initialized and not concurrently modified.
        unsafe { bindings::cpp_page_provider_get_request_vmo_id(request.as_raw()) }
    }

    /// The returned properties can assumed to be const and never change. As such the caller may
    /// cache them.
    pub fn properties(&self) -> PageSourceProperties {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider`.
        unsafe { bindings::cpp_page_provider_properties(self.as_raw()) }
    }

    /// Informs the backing source of a page request. The provider has ownership
    /// of `request` until the async request is cancelled.
    pub fn send_async_request(&self, request: &PageRequest) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider` and `request` is a
        // live `PageRequest`.
        unsafe { bindings::cpp_page_provider_send_async_request(self.as_raw(), request.as_raw()) }
    }

    /// Informs the backing source that a page request has been fulfilled. This
    /// must be called for all requests that are raised.
    pub fn clear_async_request(&self, request: &PageRequest) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider` and `request` is a
        // live `PageRequest`.
        unsafe { bindings::cpp_page_provider_clear_async_request(self.as_raw(), request.as_raw()) }
    }

    /// Swaps the backing memory for a request. Assumes that `old`
    /// and `new_req` have the same type, offset, and length.
    pub fn swap_async_request(&self, old: &PageRequest, new_req: &PageRequest) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider` and both requests
        // are live.
        unsafe {
            bindings::cpp_page_provider_swap_async_request(
                self.as_raw(),
                old.as_raw(),
                new_req.as_raw(),
            )
        }
    }

    /// Frees `pages`.
    /// This will assert unless is_handling_free is true, in which case this will make the pages
    /// FREE.
    ///
    /// # Safety
    ///
    /// `pages` must contain valid pages owned by this provider's VMO.
    pub unsafe fn free_pages(&self, pages: Pin<&mut VmPageDoublyLinkedList>) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider`, and the caller
        // guarantees `pages` contains valid pages owned by this provider's VMO.
        // `PageProvider::FreePages` implementations only move elements out of the list in place
        // and never move the list header.
        unsafe {
            bindings::cpp_page_provider_free_pages(
                self.as_raw(),
                core::ptr::from_mut(pages.get_unchecked_mut()).cast(),
            )
        }
    }

    /// For asserting purposes only.  This gives the PageProvider a chance to check that a page is
    /// consistent with any rules the PageProvider has re. which pages can go where in the
    /// VmCowPages. PhysicalPageProvider implements this to verify that page at offset makes sense
    /// with respect to phys_base, since VmCowPages can't do that on its own due to lack of
    /// knowledge of phys_base and lack of awareness of contiguous.
    ///
    /// # Safety
    ///
    /// `page` must point to a valid `vm_page_t`.
    pub unsafe fn debug_is_page_ok(&self, page: *mut vm_page_t, offset: u64) -> bool {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider`, and the caller
        // guarantees `page` is valid.
        unsafe { bindings::cpp_page_provider_debug_is_page_ok(self.as_raw(), page, offset) }
    }

    /// `on_detach` is called once no more calls to `send_async_request` will be made. It will be
    /// called before `on_close` and will only be called once.
    pub fn on_detach(&self) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider`.
        unsafe { bindings::cpp_page_provider_on_detach(self.as_raw()) }
    }

    /// After `on_close` is called, no more calls will be made except for `wait_on_event`.
    pub fn on_close(&self) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider`.
        unsafe { bindings::cpp_page_provider_on_close(self.as_raw()) }
    }

    /// Waits on an `event` associated with a page request. The waiting thread can return early
    /// from the wait due to a suspend signal only if `suspendable` is true.
    pub fn wait_on_event(&self, event: &Event, suspendable: bool) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider` and `event` is a
        // live `Event`.
        Status::ok(unsafe {
            bindings::cpp_page_provider_wait_on_event(self.as_raw(), event.as_raw(), suspendable)
        })
    }

    /// Dumps relevant state for debugging purposes. The `max_items` parameter should be used to
    /// cap the number of elements printed from any kind of variable sized list to prevent spam.
    pub fn dump(&self, depth: u32, max_items: u32) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider`.
        unsafe { bindings::cpp_page_provider_dump(self.as_raw(), depth, max_items) }
    }

    /// Retrieves the koid for this page provider, if it has one.
    pub fn get_koid(&self) -> Option<zx_koid_t> {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider`.
        let koid = unsafe { bindings::cpp_page_provider_get_koid(self.as_raw()) };
        if koid == ZX_KOID_INVALID { None } else { Some(koid) }
    }

    /// Retrieves the debug name for this page provider, if it has one.
    pub fn get_debug_name(&self, name: &mut [u8; ZX_MAX_NAME_LEN]) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageProvider` and `name` is a
        // valid, writable buffer of `ZX_MAX_NAME_LEN` bytes. `[u8; ZX_MAX_NAME_LEN]` and
        // `[c_char; ZX_MAX_NAME_LEN]` have identical layout.
        unsafe {
            bindings::cpp_page_provider_get_debug_name(
                self.as_raw(),
                core::ptr::from_mut(name).cast(),
            )
        }
    }
}

/// A page source, which is the interface a VMO uses to request pages from a `PageProvider`.
///
/// The object is owned by C++, and Rust only ever observes it through pointers handed over the
/// FFI boundary.
#[repr(C)]
pub struct PageSource {
    raw: Opaque<bindings::PageSource>,
    phantom: PhantomData<PhantomPinned>,
}

impl HasRefCount for PageSource {
    fn ref_count(&self) -> &RefCounted {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`, and
        // `cpp_page_source_get_ref_counted` returns a valid pointer to its `fbl::RefCounted` base.
        let raw = unsafe { bindings::cpp_page_source_get_ref_counted(self.as_raw()) };
        unsafe { &*(raw.cast::<RefCounted>()) }
    }
}

// SAFETY: `PageSource` is a C++ `fbl::RefCounted` object freed via `cpp_page_source_free`.
unsafe impl Recyclable for PageSource {
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: Caller guarantees `ptr` points to a valid `PageSource` with zero remaining
        // references.
        unsafe {
            bindings::cpp_page_source_free(ptr.as_ptr().cast());
        }
    }
}

impl PageSource {
    /// Domain-specific conversion: returns raw pointer for `PageSource`.
    pub fn as_raw(&self) -> *mut bindings::PageSource {
        self.raw.get()
    }

    /// Domain-specific conversion: constructs a `RefPtr<PageSource>` from an exported pointer.
    ///
    /// # Safety
    ///
    /// `ptr` must be a valid pointer to a C++ `PageSource` with an owned reference count, or null.
    pub unsafe fn from_raw(ptr: *mut bindings::PageSource) -> Option<RefPtr<Self>> {
        // SAFETY: Caller guarantees `ptr` is null or a valid `PageSource` with an owned reference.
        unsafe { RefPtr::try_from_raw(ptr.cast::<Self>()) }
    }

    /// Domain-specific conversion: constructs a `&PageSource` from a raw pointer.
    ///
    /// # Safety
    ///
    /// `ptr` must be a valid, non-null pointer to an initialized C++ `PageSource` that remains
    /// live for the lifetime `'a`.
    pub unsafe fn from_raw_ref<'a>(ptr: *const bindings::PageSource) -> &'a Self {
        let ptr: *const Self = ptr.cast();
        // SAFETY: `bindings::PageSource` is layout-compatible with `PageSource`, and the caller
        // guarantees `ptr` is valid for `'a`.
        unsafe { ptr.as_ref_unchecked() }
    }

    /// Fails outstanding page requests in the range [offset, offset + len). Events associated with
    /// the failed page requests are signaled with the `error_status`, and any waiting threads are
    /// unblocked.
    pub fn on_pages_failed(&self, offset: u64, len: u64, error_status: Status) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        unsafe {
            bindings::cpp_page_source_on_pages_failed(
                self.as_raw(),
                offset,
                len,
                error_status.into_raw(),
            )
        }
    }

    /// Returns whether this `PageSource`'s `paged_vmo_lock` is held by the current thread.
    ///
    /// Intended for `debug_assert!`s that both document and check a caller's obligation to hold
    /// the `paged_vmo_lock` across a call.
    pub fn paged_vmo_lock_is_held(&self) -> bool {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        unsafe { bindings::cpp_page_source_paged_vmo_lock_is_held(self.as_raw()) }
    }

    /// Returns true if `error_status` is a valid `ZX_PAGER_OP_FAIL` failure error code.
    pub fn is_valid_external_failure_code(error_status: Status) -> bool {
        // SAFETY: Pure function checking status code validity.
        unsafe { bindings::cpp_page_source_is_valid_external_failure_code(error_status.into_raw()) }
    }

    /// Returns true if `error_status` is a valid provider failure error code, which can be used
    /// with `on_pages_failed`.
    ///
    /// This returns true for every error code that `IsValidExternalFailureCode` returns true for,
    /// plus any additional error codes that are valid as an internal `PageProvider` status but not
    /// valid for ZX_PAGER_OP_FAIL.
    ///
    /// `Status::NO_MEMORY` will return true, unlike
    /// `IsValidExternalFailureCode(ZX_ERR_NO_MEMORY)` which returns false.
    ///
    /// Not every error code is supported, since these errors can get returned via a zx_vmo_read()
    /// or a zx_vmo_op_range(), if those calls resulted in a page fault.  So the `error_status`
    /// should be a supported return error code for those syscalls.  An error code need not be
    /// specifiable via ZX_PAGER_OP_FAIL for this function to return true.
    pub fn is_valid_internal_failure_code(error_status: Status) -> bool {
        // SAFETY: The C++ helper only inspects the status value.
        unsafe { bindings::cpp_page_source_is_valid_internal_failure_code(error_status.into_raw()) }
    }

    /// Prints state of the page source and any pending requests. The maximum number of requests
    /// printed is capped by `max_items`.
    pub fn dump(&self, depth: u32, max_items: u32) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        unsafe {
            bindings::cpp_page_source_dump(self.as_raw(), depth, max_items);
        }
    }

    /// Similar to `dump`, but only dumps information about this exact object, and will not forward
    /// the `dump` request to the related PageProvider.
    pub fn dump_self(&self, depth: u32, max_items: u32) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        unsafe {
            bindings::cpp_page_source_dump_self(self.as_raw(), depth, max_items);
        }
    }

    /// Closes the source. Will call `Detach()` if the source is not already detached. All pending
    /// transactions will be aborted and all future calls will fail.
    pub fn close(&self) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        unsafe { bindings::cpp_page_source_close(self.as_raw()) }
    }

    /// The returned properties can be assumed to be const and never change. As such the caller may
    /// cache them.
    #[inline]
    pub fn properties(&self) -> PageSourceProperties {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        unsafe { bindings::cpp_page_source_properties(self.as_raw()) }
    }

    /// Whether transitions from clean to dirty should be trapped.
    #[inline]
    pub fn should_trap_dirty_transitions(&self) -> bool {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        unsafe { bindings::cpp_page_source_should_trap_dirty_transitions(self.as_raw()) }
    }

    /// Sends a request to the backing source to provide the requested page at `offset`.
    ///
    /// Returns `Err(Status::NOT_FOUND)` if the request cannot be fulfilled.
    /// Returns `Err(Status::SHOULD_WAIT)` if the request will be asynchronously fulfilled and the
    /// caller should wait on `req`. Depending on the state of pages in the range, `req` might be
    /// generated for a range that is a subset of `[offset, offset + len)`. Never returns `Ok(())`.
    #[inline]
    pub fn get_pages(
        &self,
        offset: u64,
        len: u64,
        req: Pin<&mut PageRequestRef>,
        vmo_debug_info: bindings::VmoDebugInfo,
    ) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        // `req.as_raw()` gets a pointer to a valid `PageRequest` without moving it.
        Status::ok(unsafe {
            bindings::cpp_page_source_get_pages(
                self.as_raw(),
                offset,
                len,
                req.as_raw(),
                vmo_debug_info,
            )
        })
    }

    /// Request the page provider for clean pages in the range `[offset, offset + len)` to become
    /// dirty, in order for a write to proceed. Returns `Err(Status::SHOULD_WAIT)` if the request
    /// will be asynchronously fulfilled; the caller should wait on `req`. Depending on the state
    /// of pages in the range, `req` might be generated for a range that is a subset of
    /// `[offset, offset + len)`. Never returns `Ok(())`.
    #[inline]
    pub fn request_dirty_transition(
        &self,
        req: Pin<&mut PageRequestRef>,
        offset: u64,
        len: u64,
        vmo_debug_info: bindings::VmoDebugInfo,
    ) -> Result<(), Status> {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        // `req.as_raw()` gets a pointer to a valid `PageRequest` without moving it.
        Status::ok(unsafe {
            bindings::cpp_page_source_request_dirty_transition(
                self.as_raw(),
                req.as_raw(),
                offset,
                len,
                vmo_debug_info,
            )
        })
    }

    /// Updates the request tracking metadata to account for pages `[offset, offset + len)` having
    /// been supplied to the owning VMO.
    ///
    /// Note that the range `[offset, offset + len)` should not have been previously supplied. The
    /// page request tracking in `PageSource` works by tracking only a fulfilled length, and not
    /// exact fulfilled offsets, to save on memory required for metadata. So in order to prevent
    /// over-accounting errors, the caller must ensure that they are only calling
    /// `on_pages_supplied` for newly supplied ranges.
    // TODO(rashaeqbal): Consider relaxing this constraint by more precise tracking of fulfilled
    // offsets with a bitmap. Might require capping the max permissible length of a page request.
    #[inline]
    pub fn on_pages_supplied(&self, offset: u64, len: u64) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        unsafe { bindings::cpp_page_source_on_pages_supplied(self.as_raw(), offset, len) }
    }

    /// Updates the request tracking metadata to account for pages `[offset, offset + len)` having
    /// been dirtied in the owning VMO.
    ///
    /// Note that the range `[offset, offset + len)` should not have been previously dirtied. The
    /// page request tracking in `PageSource` works by tracking only a fulfilled length, and not
    /// exact fulfilled offsets, to save on memory required for metadata. So in order to prevent
    /// over-accounting errors, the caller must ensure that they are only calling
    /// `on_pages_dirtied` for newly dirtied ranges.
    // TODO(rashaeqbal): Consider relaxing this constraint by more precise tracking of fulfilled
    // offsets with a bitmap. Might require capping the max permissible length of a page request.
    #[inline]
    pub fn on_pages_dirtied(&self, offset: u64, len: u64) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`.
        unsafe { bindings::cpp_page_source_on_pages_dirtied(self.as_raw(), offset, len) }
    }

    /// Frees `pages`.
    ///
    /// # Safety
    ///
    /// `pages` must contain valid pages owned by this page source's VMO.
    #[inline]
    pub unsafe fn free_pages(&self, pages: Pin<&mut VmPageDoublyLinkedList>) {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`, and `pages` is a valid
        // pinned `VmPageDoublyLinkedList` whose layout matches C++ `VmPageDoublyLinkedList`.
        // `PageSource::FreePages` only pops elements in place and never moves the list header.
        unsafe {
            bindings::cpp_page_source_free_pages(
                self.as_raw(),
                core::ptr::from_mut(pages.get_unchecked_mut()).cast(),
            )
        }
    }

    /// For asserting purposes only. This gives the PageProvider a chance to check that a page is
    /// consistent with any rules the PageProvider has regarding which pages can go where in the
    /// VmCowPages. PhysicalPageProvider implements this to verify that page at offset makes sense
    /// with respect to `phys_base`, since VmCowPages can't do that on its own due to lack of
    /// knowledge of `phys_base` and lack of awareness of contiguous.
    ///
    /// # Safety
    ///
    /// `page` must point to a live `VmPage`.
    #[inline]
    pub unsafe fn debug_is_page_ok(&self, page: VmPagePtr, offset: u64) -> bool {
        // SAFETY: `self.as_raw()` points to an initialized C++ `PageSource`; per `# Safety`
        // `page.as_ffi()` is a live `vm_page_t*` that C++ only reads.
        unsafe { bindings::cpp_page_source_debug_is_page_ok(self.as_raw(), page.as_ffi(), offset) }
    }
}

/// Kernel console `vm_page_source` command implementation.
#[cfg(console_enabled)]
mod console {
    use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};
    use core::ffi::c_int;
    use kprint::kprintln;
    use zx_status::Status;

    /// Console command handler for `k vm_page_source`.
    ///
    /// # Safety
    ///
    /// - `argc` must be `>= 1` and `argv` must be non-null and valid for reads of `argc`
    ///   initialized `CmdArgs` entries for the duration of the call.
    /// - For the `dump` subcommand, `argv[2].arg_uint` must be the aligned address of a live
    ///   `PageSource` that remains valid for the duration of the call.
    unsafe extern "C" fn cmd_page_source(argc: c_int, argv: *const CmdArgs, _flags: u32) -> c_int {
        if argc <= 0 || argv.is_null() {
            return Status::INTERNAL.into_raw();
        }
        // SAFETY: `argv` is non-null and points to `argc` initialized `CmdArgs` entries from the
        // console dispatcher.
        let args = unsafe { core::slice::from_raw_parts(argv, argc as usize) };
        let cmd_name = args[0].as_str();
        let usage = || -> c_int {
            kprintln!("usage:");
            kprintln!("{:s} dump <address>", cmd_name);
            Status::INTERNAL.into_raw()
        };
        let not_enough_args = || -> c_int {
            kprintln!("not enough arguments");
            usage()
        };

        if args.len() < 2 {
            return not_enough_args();
        }

        if args[1].as_str() == "dump" {
            if args.len() < 3 {
                return not_enough_args();
            }
            let ps =
                core::ptr::with_exposed_provenance::<super::PageSource>(args[2].arg_uint as usize);
            if ps.is_null() || !ps.is_aligned() {
                kprintln!("invalid address");
                return usage();
            }
            // SAFETY: Console debugging command dumping a user-supplied `PageSource` pointer.
            unsafe { (*ps).dump(0, u32::MAX) };
        } else {
            kprintln!("unknown command");
            return usage();
        }

        zx_status::sys::ZX_OK
    }

    static_command!(
        PS_OBJECT,
        c"vm_page_source".as_ptr(),
        c"page source debug commands".as_ptr(),
        cmd_page_source,
        CMD_AVAIL_NORMAL
    );
}
