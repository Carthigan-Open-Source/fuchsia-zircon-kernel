// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The `#[check_cpp_layout]` attribute macro for the Rust definitions of the boot
//! option types.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{ToTokens, quote, quote_spanned};
use syn::parse::{Nothing, Parse, ParseStream};
use syn::token::Paren;
use syn::{
    Attribute, Fields, Generics, Ident, Item, ItemEnum, ItemStruct, parenthesized,
    parse_macro_input,
};

/// Statically asserts that a struct or enum has the layout of its C++
/// counterpart, which is the bindgen-generated type of the same name in
/// `crate::bindings`.
///
/// The type must have a `#[repr]` that specifies its layout, which would
/// otherwise be unspecified: `C` or `transparent` for a struct, and `C` or an
/// integer type for an enum.
///
/// For a struct with named fields, the size and alignment of the struct and
/// the offset, size, and alignment of each of its fields must match. A field
/// may be subject to `#[cfg]`, in which case so are the assertions about it.
/// For any other struct, only its size and alignment must match.
///
/// For an enum, every variant of which must be a unit variant, its size and
/// alignment and the value of each of its variants must match.
///
/// In either case, it is also an error for the C++ type to have a field or
/// variant that the Rust one lacks.
///
/// TODO(https://fxbug.dev/576429247): Remove once the Rust is the source of
/// truth.
#[proc_macro_attribute]
pub fn check_cpp_layout(attr: TokenStream, item: TokenStream) -> TokenStream {
    let Nothing = parse_macro_input!(attr as Nothing);
    parse_macro_input!(item as LayoutChecked).into_token_stream().into()
}

/// The definition of a struct or enum whose layout is asserted to be that of
/// its bindgen-generated C++ counterpart.
enum LayoutChecked {
    Struct(ItemStruct),
    Enum(ItemEnum),
}

impl LayoutChecked {
    /// Returns an error if there are any generic parameters, which a type
    /// with a C++ counterpart of the same name cannot have.
    fn reject_generics(generics: &Generics) -> syn::Result<()> {
        if generics.params.is_empty() {
            Ok(())
        } else {
            Err(syn::Error::new_spanned(generics, "generic types are not supported"))
        }
    }

    /// The `#[repr]`s that specify the layout of a struct.
    const STRUCT_REPRS: &[&str] = &["C", "transparent"];

    /// The `#[repr]`s that specify the layout of an enum.
    const ENUM_REPRS: &[&str] =
        &["C", "u8", "u16", "u32", "u64", "usize", "i8", "i16", "i32", "i64", "isize"];

    /// Returns an error unless the given attributes of the type include a
    /// `#[repr]` with one of the `allowed` representations - described by
    /// `expected` - without which its layout would be unspecified.
    fn require_repr(
        attrs: &[Attribute],
        ident: &Ident,
        allowed: &[&str],
        expected: &str,
    ) -> syn::Result<()> {
        let mut reprs = attrs.iter().filter(|attr| attr.path().is_ident("repr")).peekable();
        if reprs.peek().is_none() {
            return Err(syn::Error::new_spanned(ident, "missing `#[repr]` attribute"));
        }

        let mut specified = false;
        for repr in reprs {
            repr.parse_nested_meta(|meta| {
                specified |= allowed.iter().any(|allowed| meta.path.is_ident(allowed));

                // Skip over any arguments, as in `align(8)`.
                if meta.input.peek(Paren) {
                    let arguments;
                    parenthesized!(arguments in meta.input);
                    arguments.parse::<TokenStream2>()?;
                }
                Ok(())
            })?;
        }
        if specified {
            Ok(())
        } else {
            Err(syn::Error::new_spanned(ident, format!("`#[repr]` must specify {expected}")))
        }
    }

    /// Returns the `#[cfg]` attributes among the given ones.
    fn cfgs(attrs: &[Attribute]) -> impl Iterator<Item = &Attribute> {
        attrs.iter().filter(|attr| attr.path().is_ident("cfg"))
    }

    /// Returns the assertions that the type of the given name has the size
    /// and alignment of `Theirs`, which are attributed to the name so that a
    /// failure points to it.
    fn type_checks(ident: &Ident) -> TokenStream2 {
        let [size_message, align_message] = ["size", "alignment"]
            .map(|what| format!("`{ident}` differs in {what} from its C++ counterpart"));
        quote_spanned! {ident.span()=>
            ::zr::static_assert!(
                ::core::mem::size_of::<#ident>() == ::core::mem::size_of::<Theirs>(),
                #size_message
            );
            ::zr::static_assert!(
                ::core::mem::align_of::<#ident>() == ::core::mem::align_of::<Theirs>(),
                #align_message
            );
        }
    }
}

impl Parse for LayoutChecked {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        match input.parse::<Item>()? {
            Item::Struct(item) => {
                Self::reject_generics(&item.generics)?;
                Self::require_repr(
                    &item.attrs,
                    &item.ident,
                    Self::STRUCT_REPRS,
                    "`C` or `transparent`",
                )?;
                Ok(Self::Struct(item))
            }
            Item::Enum(item) => {
                Self::reject_generics(&item.generics)?;
                Self::require_repr(
                    &item.attrs,
                    &item.ident,
                    Self::ENUM_REPRS,
                    "`C` or an integer type",
                )?;
                for variant in &item.variants {
                    if !matches!(variant.fields, Fields::Unit) {
                        return Err(syn::Error::new_spanned(
                            &variant.fields,
                            "only unit variants are supported",
                        ));
                    }
                }
                Ok(Self::Enum(item))
            }
            item => Err(syn::Error::new_spanned(item, "expected a struct or an enum")),
        }
    }
}

impl ToTokens for LayoutChecked {
    fn to_tokens(&self, tokens: &mut TokenStream2) {
        match self {
            Self::Struct(item) => {
                let ident = &item.ident;

                // Only a struct with named fields is checked field by field.
                let fields: Vec<_> = match &item.fields {
                    Fields::Named(fields) => fields.named.iter().collect(),
                    Fields::Unnamed(_) | Fields::Unit => Vec::new(),
                };

                // The pattern for each field in the exhaustive destructuring
                // of `Theirs`.
                let field_patterns = fields.iter().map(|field| {
                    let cfgs = Self::cfgs(&field.attrs);
                    let name = &field.ident;
                    quote! { #(#cfgs)* #name: _ }
                });

                // The assertions about each field, which are attributed to
                // the field itself so that a failure points to it.
                let field_checks = fields.iter().map(|field| {
                    let cfgs: Vec<_> = Self::cfgs(&field.attrs).collect();
                    let name = field.ident.as_ref().expect("a named field");
                    let [offset_message, size_message, align_message] =
                        ["offset", "size", "alignment"].map(|what| {
                            format!("`{ident}::{name}` differs in {what} from its C++ counterpart")
                        });
                    quote_spanned! {name.span()=>
                        #(#cfgs)*
                        ::zr::static_assert!(
                            ::core::mem::offset_of!(#ident, #name)
                                == ::core::mem::offset_of!(Theirs, #name),
                            #offset_message
                        );
                        #(#cfgs)*
                        ::zr::static_assert!(
                            size_of_field::<#ident, _>(|s| &s.#name)
                                == size_of_field::<Theirs, _>(|s| &s.#name),
                            #size_message
                        );
                        #(#cfgs)*
                        ::zr::static_assert!(
                            align_of_field::<#ident, _>(|s| &s.#name)
                                == align_of_field::<Theirs, _>(|s| &s.#name),
                            #align_message
                        );
                    }
                });

                let by_field = (!fields.is_empty()).then(|| {
                    quote! {
                        // These give the size and alignment of a field of
                        // `S`, given a function that returns a reference to
                        // it.
                        const fn size_of_field<S, T>(_: fn(&S) -> &T) -> usize {
                            ::core::mem::size_of::<T>()
                        }
                        const fn align_of_field<S, T>(_: fn(&S) -> &T) -> usize {
                            ::core::mem::align_of::<T>()
                        }

                        // Fails to compile if `Theirs` has a field that is
                        // not listed.
                        const _: fn(&Theirs) = |Theirs { #(#field_patterns),* }| {};

                        #(#field_checks)*
                    }
                });

                let type_checks = Self::type_checks(ident);

                tokens.extend(quote! {
                    #item

                    const _: () = {
                        type Theirs = crate::bindings::#ident;

                        #type_checks

                        #by_field
                    };
                });
            }
            Self::Enum(item) => {
                let ident = &item.ident;
                let variants: Vec<_> = item.variants.iter().map(|variant| &variant.ident).collect();

                let type_checks = Self::type_checks(ident);

                // The assertion about each variant, which is attributed to
                // the variant itself so that a failure points to it.
                let variant_checks = variants.iter().map(|variant| {
                    let message =
                        format!("`{ident}::{variant}` differs in value from its C++ counterpart");
                    quote_spanned! {variant.span()=>
                        ::zr::static_assert!(
                            #ident::#variant as i128 == Theirs::#variant as i128,
                            #message
                        );
                    }
                });

                tokens.extend(quote! {
                    #item

                    const _: () = {
                        type Theirs = crate::bindings::#ident;

                        // Fails to compile if `Theirs` has a variant that is
                        // not listed.
                        const _: fn(Theirs) = |theirs| match theirs {
                            #(Theirs::#variants => {})*
                        };

                        #type_checks
                        #(#variant_checks)*
                    };
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns the result of applying `#[check_cpp_layout]` to the given item.
    fn apply_check_cpp_layout(item: TokenStream2) -> syn::Result<TokenStream2> {
        syn::parse2::<LayoutChecked>(item).map(|item| item.to_token_stream())
    }

    #[test]
    fn structs_with_named_fields_are_checked_by_field() {
        let expanded = apply_check_cpp_layout(quote! {
            /// Docs for `Foo`.
            #[repr(C)]
            pub struct Foo {
                /// Docs for `a`.
                pub a: u8,

                #[cfg(target_arch = "x86_64")]
                #[other]
                pub b: Bar,
            }
        })
        .unwrap();
        let expected = quote! {
            /// Docs for `Foo`.
            #[repr(C)]
            pub struct Foo {
                /// Docs for `a`.
                pub a: u8,

                #[cfg(target_arch = "x86_64")]
                #[other]
                pub b: Bar,
            }

            const _: () = {
                type Theirs = crate::bindings::Foo;

                ::zr::static_assert!(
                    ::core::mem::size_of::<Foo>() == ::core::mem::size_of::<Theirs>(),
                    "`Foo` differs in size from its C++ counterpart"
                );
                ::zr::static_assert!(
                    ::core::mem::align_of::<Foo>() == ::core::mem::align_of::<Theirs>(),
                    "`Foo` differs in alignment from its C++ counterpart"
                );

                const fn size_of_field<S, T>(_: fn(&S) -> &T) -> usize {
                    ::core::mem::size_of::<T>()
                }
                const fn align_of_field<S, T>(_: fn(&S) -> &T) -> usize {
                    ::core::mem::align_of::<T>()
                }

                const _: fn(&Theirs) = |Theirs {
                    a: _,
                    #[cfg(target_arch = "x86_64")]
                    b: _
                }| {};

                ::zr::static_assert!(
                    ::core::mem::offset_of!(Foo, a) == ::core::mem::offset_of!(Theirs, a),
                    "`Foo::a` differs in offset from its C++ counterpart"
                );
                ::zr::static_assert!(
                    size_of_field::<Foo, _>(|s| &s.a) == size_of_field::<Theirs, _>(|s| &s.a),
                    "`Foo::a` differs in size from its C++ counterpart"
                );
                ::zr::static_assert!(
                    align_of_field::<Foo, _>(|s| &s.a) == align_of_field::<Theirs, _>(|s| &s.a),
                    "`Foo::a` differs in alignment from its C++ counterpart"
                );

                #[cfg(target_arch = "x86_64")]
                ::zr::static_assert!(
                    ::core::mem::offset_of!(Foo, b) == ::core::mem::offset_of!(Theirs, b),
                    "`Foo::b` differs in offset from its C++ counterpart"
                );
                #[cfg(target_arch = "x86_64")]
                ::zr::static_assert!(
                    size_of_field::<Foo, _>(|s| &s.b) == size_of_field::<Theirs, _>(|s| &s.b),
                    "`Foo::b` differs in size from its C++ counterpart"
                );
                #[cfg(target_arch = "x86_64")]
                ::zr::static_assert!(
                    align_of_field::<Foo, _>(|s| &s.b) == align_of_field::<Theirs, _>(|s| &s.b),
                    "`Foo::b` differs in alignment from its C++ counterpart"
                );
            };
        };
        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn other_structs_are_checked_by_size_and_alignment() {
        for item in [
            quote! { #[repr(transparent)] pub struct Foo([u8; 160]); },
            quote! { #[repr(C)] pub struct Foo; },
            quote! { #[repr(C)] pub struct Foo {} },
        ] {
            let expanded = apply_check_cpp_layout(item.clone()).unwrap();
            let expected = quote! {
                #item

                const _: () = {
                    type Theirs = crate::bindings::Foo;

                    ::zr::static_assert!(
                        ::core::mem::size_of::<Foo>() == ::core::mem::size_of::<Theirs>(),
                        "`Foo` differs in size from its C++ counterpart"
                    );
                    ::zr::static_assert!(
                        ::core::mem::align_of::<Foo>() == ::core::mem::align_of::<Theirs>(),
                        "`Foo` differs in alignment from its C++ counterpart"
                    );
                };
            };
            assert_eq!(expanded.to_string(), expected.to_string());
        }
    }

    #[test]
    fn enums_are_checked_by_variant() {
        let expanded = apply_check_cpp_layout(quote! {
            /// Docs for `Foo`.
            #[repr(u8)]
            pub enum Foo {
                Bar = 0,

                /// Docs for `Baz`.
                #[other]
                Baz = 1,
            }
        })
        .unwrap();
        let expected = quote! {
            /// Docs for `Foo`.
            #[repr(u8)]
            pub enum Foo {
                Bar = 0,

                /// Docs for `Baz`.
                #[other]
                Baz = 1,
            }

            const _: () = {
                type Theirs = crate::bindings::Foo;

                const _: fn(Theirs) = |theirs| match theirs {
                    Theirs::Bar => {}
                    Theirs::Baz => {}
                };

                ::zr::static_assert!(
                    ::core::mem::size_of::<Foo>() == ::core::mem::size_of::<Theirs>(),
                    "`Foo` differs in size from its C++ counterpart"
                );
                ::zr::static_assert!(
                    ::core::mem::align_of::<Foo>() == ::core::mem::align_of::<Theirs>(),
                    "`Foo` differs in alignment from its C++ counterpart"
                );
                ::zr::static_assert!(
                    Foo::Bar as i128 == Theirs::Bar as i128,
                    "`Foo::Bar` differs in value from its C++ counterpart"
                );
                ::zr::static_assert!(
                    Foo::Baz as i128 == Theirs::Baz as i128,
                    "`Foo::Baz` differs in value from its C++ counterpart"
                );
            };
        };
        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn non_unit_variants_are_rejected() {
        for variant in [quote! { Bar(u8) }, quote! { Bar { x: u8 } }] {
            let err = apply_check_cpp_layout(quote! {
                #[repr(u8)]
                pub enum Foo {
                    #variant,
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), "only unit variants are supported");
        }
    }

    #[test]
    fn missing_reprs_are_rejected() {
        for item in [
            quote! { pub struct Foo { a: u8 } },
            quote! { pub struct Foo([u8; 160]); },
            quote! { #[derive(Clone)] pub enum Foo { Bar } },
        ] {
            let err = apply_check_cpp_layout(item).unwrap_err();
            assert_eq!(err.to_string(), "missing `#[repr]` attribute");
        }
    }

    #[test]
    fn reprs_that_do_not_specify_layout_are_rejected() {
        for item in [
            quote! { #[repr(Rust)] pub struct Foo { a: u8 } },
            quote! { #[repr(align(8))] pub struct Foo { a: u8 } },
            quote! { #[repr(u8)] pub struct Foo { a: u8 } },
        ] {
            let err = apply_check_cpp_layout(item).unwrap_err();
            assert_eq!(err.to_string(), "`#[repr]` must specify `C` or `transparent`");
        }

        for item in [
            quote! { #[repr(Rust)] pub enum Foo { Bar } },
            quote! { #[repr(align(8))] pub enum Foo { Bar } },
            quote! { #[repr(transparent)] pub enum Foo { Bar } },
        ] {
            let err = apply_check_cpp_layout(item).unwrap_err();
            assert_eq!(err.to_string(), "`#[repr]` must specify `C` or an integer type");
        }
    }

    #[test]
    fn reprs_with_further_modifiers_are_accepted() {
        for item in [
            quote! { #[repr(C, align(8))] pub struct Foo { a: u8 } },
            quote! { #[repr(align(8))] #[repr(C)] pub struct Foo { a: u8 } },
            quote! { #[repr(C, u8)] pub enum Foo { Bar } },
        ] {
            apply_check_cpp_layout(item).unwrap();
        }
    }

    #[test]
    fn generic_types_are_rejected() {
        for item in [
            quote! { #[repr(C)] pub struct Foo<T>(T); },
            quote! { #[repr(u8)] pub enum Foo<T> { Bar } },
        ] {
            let err = apply_check_cpp_layout(item).unwrap_err();
            assert_eq!(err.to_string(), "generic types are not supported");
        }
    }

    #[test]
    fn other_items_are_rejected() {
        for item in [quote! { pub union Foo { a: u8 } }, quote! { pub type Foo = u8; }] {
            let err = apply_check_cpp_layout(item).unwrap_err();
            assert_eq!(err.to_string(), "expected a struct or an enum");
        }
    }
}
