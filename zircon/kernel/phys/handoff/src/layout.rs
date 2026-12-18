// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Statically asserts that a type has the layout of its bindgen-generated C++ counterpart.
///
/// There are three forms:
///
/// ```ignore
/// check_cpp_layout!(struct Foo as bindings::Foo { a, b => b_, });
/// check_cpp_layout!(enum Bar as bindings::Bar { X, Y });
/// check_cpp_layout!(type Baz as bindings::Baz);
/// ```
///
/// For a struct, its size and alignment and the offset, size, and alignment of each listed field
/// must match. A field is listed as `ours => theirs` if it is named differently in the bindings.
/// Every listed field must be followed by a comma, and it is an error for the C++ struct to have
/// a field that is not listed.
///
/// For an enum, its size and alignment and the value of each listed variant must match. It is an
/// error for the C++ enum to have a variant that is not listed.
///
/// For any other type, only its size and alignment must match.
macro_rules! check_cpp_layout {
    (struct $ours:ty as $theirs:ty { $($fields:tt)* }) => {
        check_cpp_layout!(@fields $ours, $theirs, [] $($fields)*);
    };

    (enum $ours:ty as $theirs:ty { $($variant:ident),* $(,)? }) => {
        const _: () = {
            type Ours = $ours;
            type Theirs = $theirs;

            check_cpp_layout!(type $ours as $theirs);

            // Fails to compile if `Theirs` has a variant that is not listed.
            const _: fn(Theirs) = |theirs| match theirs {
                $(Theirs::$variant => {})*
            };

            $(
                assert!(
                    Ours::$variant as i128 == Theirs::$variant as i128,
                    concat!("value mismatch with C++: ", stringify!($variant))
                );
            )*
        };
    };

    (type $ours:ty as $theirs:ty) => {
        const _: () = {
            assert!(size_of::<$ours>() == size_of::<$theirs>(), "size mismatch with C++");
            assert!(align_of::<$ours>() == align_of::<$theirs>(), "alignment mismatch with C++");
        };
    };

    // Normalizes each listed field into an `(ours theirs)` pair of names.
    (@fields $ours:ty, $theirs:ty, [$($pairs:tt)*]
        $field:ident => $their_field:ident, $($rest:tt)*
    ) => {
        check_cpp_layout!(@fields $ours, $theirs, [$($pairs)* ($field $their_field)] $($rest)*);
    };
    (@fields $ours:ty, $theirs:ty, [$($pairs:tt)*] $field:ident, $($rest:tt)*) => {
        check_cpp_layout!(@fields $ours, $theirs, [$($pairs)* ($field $field)] $($rest)*);
    };
    (@fields $ours:ty, $theirs:ty, [$(($field:ident $their_field:ident))*]) => {
        const _: () = {
            type Ours = $ours;
            type Theirs = $theirs;

            check_cpp_layout!(type $ours as $theirs);

            // These give the size and alignment of a field of `S`, given a function that returns
            // a reference to it.
            const fn size_of_field<S, T>(_: fn(&S) -> &T) -> usize {
                size_of::<T>()
            }
            const fn align_of_field<S, T>(_: fn(&S) -> &T) -> usize {
                align_of::<T>()
            }

            // Fails to compile if `Theirs` has a field that is not listed.
            const _: fn(&Theirs) = |Theirs { $($their_field: _),* }| {};

            $(
                assert!(
                    core::mem::offset_of!(Ours, $field)
                        == core::mem::offset_of!(Theirs, $their_field),
                    concat!("offset mismatch with C++: ", stringify!($field))
                );
                assert!(
                    size_of_field::<Ours, _>(|s| &s.$field)
                        == size_of_field::<Theirs, _>(|s| &s.$their_field),
                    concat!("size mismatch with C++: ", stringify!($field))
                );
                assert!(
                    align_of_field::<Ours, _>(|s| &s.$field)
                        == align_of_field::<Theirs, _>(|s| &s.$their_field),
                    concat!("alignment mismatch with C++: ", stringify!($field))
                );
            )*
        };
    };
}
