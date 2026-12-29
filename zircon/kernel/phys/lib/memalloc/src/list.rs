// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! This module is a shim around C++'s intrusive linked list library, exposed to have the same API
//! as the Rust fbl::DoublyLinkedList library.

// TODO(https://fxbug.dev/570652165): Remove this module when we finally have Rust as the source of
// truth for the Pool module.

use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::NonNull;

use zr::Opaque;

unsafe extern "C" {
    fn cpp_list_cursor_front(
        list: *mut bindings::memalloc_Pool_List,
        out: *mut bindings::memalloc_Pool_mutable_iterator,
    );
    fn cpp_list_cursor_get(
        cursor: *const bindings::memalloc_Pool_mutable_iterator,
    ) -> *mut bindings::memalloc_Pool_Node;
    fn cpp_list_cursor_move_next(cursor: *mut bindings::memalloc_Pool_mutable_iterator);
    fn cpp_list_cursor_move_prev(cursor: *mut bindings::memalloc_Pool_mutable_iterator);
    fn cpp_list_cursor_insert_before(
        list: *mut bindings::memalloc_Pool_List,
        cursor: *const bindings::memalloc_Pool_mutable_iterator,
        node: *mut bindings::memalloc_Pool_Node,
    );
    fn cpp_list_cursor_insert_after(
        list: *mut bindings::memalloc_Pool_List,
        cursor: *const bindings::memalloc_Pool_mutable_iterator,
        node: *mut bindings::memalloc_Pool_Node,
    );
    fn cpp_list_cursor_erase(
        list: *mut bindings::memalloc_Pool_List,
        cursor: *const bindings::memalloc_Pool_mutable_iterator,
    ) -> *mut bindings::memalloc_Pool_Node;
    fn cpp_list_pop_back(
        list: *mut bindings::memalloc_Pool_List,
    ) -> *mut bindings::memalloc_Pool_Node;
    fn cpp_list_push_back(
        list: *mut bindings::memalloc_Pool_List,
        node: *mut bindings::memalloc_Pool_Node,
    );
}

/// An intrusive list link embedded in elements stored in a List.
///
/// Mirrors the API of fbl::DoublyLinkedListNode.
#[repr(transparent)]
pub(crate) struct ListNode<T>(Opaque<bindings::memalloc_Pool_Node_State>, PhantomData<*mut T>);

/// The List type.
///
/// Wraps the C++ linked list type and mirrors the API of fbl::DoublyLinkedList.
#[repr(transparent)]
pub(crate) struct List<P>(Opaque<bindings::memalloc_Pool_List>, PhantomData<P>);

impl<T> List<NonNull<T>> {
    /// Construct a cursor at the front of the list.
    pub(crate) fn cursor_front_mut(self: Pin<&mut Self>) -> CursorMut<'_, NonNull<T>> {
        let mut current = MaybeUninit::<bindings::memalloc_Pool_mutable_iterator>::uninit();
        unsafe { cpp_list_cursor_front(self.0.get(), current.as_mut_ptr()) };
        // SAFETY: cpp_list_cursor_front initialized current in place.
        let current = unsafe { current.assume_init() };
        CursorMut { list: self, current }
    }

    /// Push an element to the back of the list.
    ///
    /// # Safety
    ///
    /// `ptr` must point to a valid, unlinked, pinned element that outlives the list and is not
    /// accessed elsewhere while mutably borrowed through the list.
    pub(crate) unsafe fn push_back_raw(self: Pin<&mut Self>, ptr: NonNull<T>) {
        unsafe { cpp_list_push_back(self.0.get(), ptr.as_ptr().cast()) };
    }

    /// Pop an element off the back of the list.
    pub(crate) fn pop_back(self: Pin<&mut Self>) -> Option<NonNull<T>> {
        NonNull::new(unsafe { cpp_list_pop_back(self.0.get()) }.cast())
    }
}

/// The list cursor type.
///
/// This is a nice Rust abstraction to let us mutably borrow the list and allow us to walk the
/// nodes and edit the list at the same time.  It wraps the C++ iterator type and mirrors the API
/// of fbl::doubly_linked_list::CursorMut.
pub(crate) struct CursorMut<'a, P> {
    list: Pin<&'a mut List<P>>,
    current: bindings::memalloc_Pool_mutable_iterator,
}

impl<T> CursorMut<'_, NonNull<T>> {
    /// Get the current node pointed at by the cursor.
    pub(crate) fn get(&self) -> Option<&T> {
        let ptr = unsafe { cpp_list_cursor_get(&self.current) }.cast::<T>();
        if ptr.is_null() {
            None
        } else {
            // SAFETY: `ptr` is non-null, so it points to a live element in `self.list` with no
            // active mutable references.
            Some(unsafe { &*ptr })
        }
    }

    /// Get a mutable reference to the current node pointed at by the cursor.
    pub(crate) fn get_mut(&mut self) -> Option<Pin<&mut T>> {
        let ptr = unsafe { cpp_list_cursor_get(&self.current) }.cast::<T>();
        if ptr.is_null() {
            None
        } else {
            // SAFETY: `ptr` is non-null, so it points to a live, pinned element in `self.list`
            // that this cursor exclusively borrows.
            Some(unsafe { Pin::new_unchecked(&mut *ptr) })
        }
    }

    /// Advance the cursor by one.
    pub(crate) fn move_next(&mut self) {
        unsafe { cpp_list_cursor_move_next(&mut self.current) };
    }

    /// Move the cursor backward by one.
    pub(crate) fn move_prev(&mut self) {
        // SAFETY: `self.current` is a valid iterator into `self.list`, which `self` exclusively
        // borrows.
        unsafe { cpp_list_cursor_move_prev(&mut self.current) };
    }

    /// Insert a new element to the list before the element pointed to by the cursor.
    ///
    /// # Safety
    ///
    /// `ptr` must point to a valid, unlinked, pinned element that outlives the list and is not
    /// accessed elsewhere while mutably borrowed through the list.
    pub(crate) unsafe fn insert_before_raw(&mut self, ptr: NonNull<T>) {
        unsafe {
            cpp_list_cursor_insert_before(self.list.0.get(), &self.current, ptr.as_ptr().cast())
        };
    }

    /// Insert a new element to the list after the element pointed to by the cursor.
    ///
    /// # Safety
    ///
    /// `ptr` must point to a valid, unlinked, pinned element that outlives the list and is not
    /// accessed elsewhere while mutably borrowed through the list.
    pub(crate) unsafe fn insert_after_raw(&mut self, ptr: NonNull<T>) {
        unsafe {
            cpp_list_cursor_insert_after(self.list.0.get(), &self.current, ptr.as_ptr().cast())
        };
    }

    /// Remove the element pointed to by the cursor and advance the cursor to the next element.
    pub(crate) fn erase(&mut self) -> Option<NonNull<T>> {
        let to_erase = self.current;
        self.move_next();
        // SAFETY: `to_erase` is a valid iterator into `self.list`, which `self` exclusively
        // borrows, and `self.current` has already moved past it.
        NonNull::new(unsafe { cpp_list_cursor_erase(self.list.0.get(), &to_erase) }.cast())
    }
}
