// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The `#[boot_options]` attribute macro for the `BootOptions` struct, the
//! `#[option_enum]` one for the enums that are the types of its options, and
//! the `#[check_cpp_layout]` one for all of those types.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::mem;

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::parse::{Nothing, Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::token::Paren;
use syn::{
    Attribute, Expr, Field, Fields, Generics, Ident, Item, ItemEnum, ItemStruct, LitStr, Token,
    Visibility, braced, parenthesized, parse_macro_input, parse_quote_spanned,
};

/// Defines the struct of the boot options, which is `BootOptions` outside of
/// tests.
///
/// The struct must be `pub`, and each field must be
/// `pub`, represent a boot option, have a doc comment that documents the
/// option for `//docs/gen/boot-options.md`, and be annotated with
///
/// ```ignore
/// #[option($name (, default = $val)?)]
/// ```
///
/// where `$name` is the name of the option as spelled on the kernel command
/// line, which consists of non-empty, `.`-delimited components, and `$val` is
/// a constant expression giving its default value. The type of each option
/// must implement `crate::OptionType`. If the default is omitted, it is the
/// `OptionType::DEFAULT` of the option's type.
///
/// An option is specific to an architecture if its field is subject to
/// `#[cfg(target_arch = "...")]`, in which case the second `.`-delimited
/// component of its name must be `arm64`, `riscv64`, or `x86` accordingly,
/// and the name of its field must have that as a prefix (e.g., `arm64_*`).
/// No other option may be so named.
///
/// The options must be listed in order: first those common to all
/// architectures, in alphabetical order by name; then those specific to
/// arm64, riscv64, and x86 in turn, each architecture's being in alphabetical
/// order by name.
///
/// The type of each option is statically asserted to implement `OptionType`.
///
/// The macro further generates the following:
///
/// ```ignore
/// impl BootOptions {
///   /// Associated option name constant, where `FOO_BAR` is the all-caps
///   /// version of the associated field name `foo_bar`. This constant is
///   /// only of diagnostic value, so it is generated regardless of any
///   /// cfg-gating that might have annotated the option.
///   pub const FOO_BAR_NAME: &'static str = "kernel.foo.bar";
///
///   ...
///
///   /// Returns the boot options with their default values.
///   pub const fn new() -> Self { ... }
///
///   /// Calls `f` with the name, current value, and default value of each
///   /// option in order, the values being displayed as they would be spelled
///   /// on the kernel command line.
///   pub fn for_each_option(
///       &self,
///       f: &mut dyn FnMut(&'static str, &dyn fmt::Display, &dyn fmt::Display),
///   ) { ... }
///
///   /// Sets the options given by a kernel command line. Each of its
///   /// whitespace-separated words is either "name=value" or just "name",
///   /// for which the value is empty, and sets the option so named to the
///   /// value as parsed or, if that does not parse, to its default. A later
///   /// word supersedes an earlier one.
///   ///
///   /// The command line is mutable as it is not to retain the values of
///   /// certain options, which are overwritten once parsed.
///   ///
///   /// A complaint is written to `complain` about a value that does not
///   /// parse. A word that names no option is ignored, with a complaint as
///   /// well if the name begins with "kernel".
///   pub fn set(&mut self, cmdline: &mut str, complain: &mut dyn fmt::Write) { ... }
/// }
///
/// /// Serializes as the sequence of the options in order. An option is
/// /// included whether or not it applies to the current architecture and
/// /// serializes as a map of
/// ///
/// /// * "name";
/// /// * "arch" ("arm64", "riscv64", or "x86"), if it is specific to one;
/// /// * "syntax", the `OptionType::syntax()` of its type;
/// /// * "documentation", its doc comment;
/// /// * "default", its default value as given by `OptionType::format()`;
/// /// * "value", its current value in the same manner, if it applies to the
/// ///   current architecture.
/// #[cfg(feature = "serde")]
/// impl serde::Serialize for BootOptions { ... }
/// ```
#[proc_macro_attribute]
pub fn boot_options(attr: TokenStream, item: TokenStream) -> TokenStream {
    let Nothing = parse_macro_input!(attr as Nothing);
    parse_macro_input!(item as BootOptions).into_token_stream().into()
}

/// Defines an enum that is the type of a boot option.
///
/// Every variant must be a unit variant (no fields) and must be annotated with
/// `#[value($str)]`, where `$str` is its unique spelling on the kernel command
/// line: non-empty and of printable, non-whitespace ASCII. Exactly one variant
/// must also be annotated with `#[default]`.
///
/// The macro implements `crate::OptionType` for the enum accordingly, the
/// `#[default]` variant being `OptionType::DEFAULT` and the spellings making
/// up `OptionType::syntax()`, as in `[foo | bar]`.
#[proc_macro_attribute]
pub fn option_enum(attr: TokenStream, item: TokenStream) -> TokenStream {
    let Nothing = parse_macro_input!(attr as Nothing);
    parse_macro_input!(item as OptionEnum).into_token_stream().into()
}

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

/// Returns an error if there are any generic parameters or a `where` clause,
/// neither of which a type that these macros apply to may have.
fn reject_generics(generics: &Generics) -> syn::Result<()> {
    if !generics.params.is_empty() {
        Err(syn::Error::new_spanned(generics, "generic types are not supported"))
    } else if let Some(where_clause) = &generics.where_clause {
        Err(syn::Error::new_spanned(where_clause, "`where` clauses are not supported"))
    } else {
        Ok(())
    }
}

/// The definition of a struct or enum whose layout is asserted to be that of
/// its bindgen-generated C++ counterpart.
enum LayoutChecked {
    Struct(ItemStruct),
    Enum(ItemEnum),
}

impl LayoutChecked {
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
                reject_generics(&item.generics)?;
                Self::require_repr(
                    &item.attrs,
                    &item.ident,
                    Self::STRUCT_REPRS,
                    "`C` or `transparent`",
                )?;
                Ok(Self::Struct(item))
            }
            Item::Enum(item) => {
                reject_generics(&item.generics)?;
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

/// The architectures that a boot option applies to. The order is that in
/// which options are listed.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Arch {
    /// All of them.
    Common,
    Arm64,
    Riscv64,
    X86,
}

impl Arch {
    /// Returns the name of the architecture as it appears in the names of
    /// the options specific to it, if it is a specific architecture.
    fn name(self) -> Option<&'static str> {
        match self {
            Self::Common => None,
            Self::Arm64 => Some("arm64"),
            Self::Riscv64 => Some("riscv64"),
            Self::X86 => Some("x86"),
        }
    }
}

impl Parse for Arch {
    /// Parses the arguments of a `#[cfg(target_arch = "...")]` attribute.
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let key: Ident = input.parse()?;
        if key != "target_arch" {
            return Err(syn::Error::new_spanned(key, "expected `target_arch`"));
        }
        input.parse::<Token![=]>()?;
        let target_arch: LitStr = input.parse()?;
        match target_arch.value().as_str() {
            "aarch64" => Ok(Self::Arm64),
            "riscv64" => Ok(Self::Riscv64),
            "x86_64" => Ok(Self::X86),
            _ => Err(syn::Error::new_spanned(target_arch, "unsupported `target_arch`")),
        }
    }
}

/// The arguments of an `#[option($name (, default = $val)?)]` attribute.
struct OptionArgs {
    name: LitStr,
    default: Option<Expr>,
}

impl Parse for OptionArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let name = input.parse()?;
        let mut default = None;

        // A trailing comma is permitted after either argument, as when the
        // attribute is spread across lines.
        if input.parse::<Option<Token![,]>>()?.is_some() && !input.is_empty() {
            let key: Ident = input.parse()?;
            if key != "default" {
                return Err(syn::Error::new_spanned(key, "expected `default`"));
            }
            input.parse::<Token![=]>()?;
            default = Some(input.parse()?);
            input.parse::<Option<Token![,]>>()?;
        }
        Ok(Self { name, default })
    }
}

/// A field of the `BootOptions` struct, which defines a boot option.
struct BootOption {
    /// The field, less its `#[option]` attribute.
    field: Field,

    /// The name of the option, as spelled on the kernel command line.
    name: LitStr,

    /// The default value of the option.
    default: Expr,

    /// The architectures that the option applies to.
    arch: Arch,

    /// The documentation of the option, which is the doc comment of the
    /// field.
    doc: String,
}

impl Parse for BootOption {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut field = input.call(Field::parse_named)?;
        if !matches!(field.vis, Visibility::Public(_)) {
            return Err(syn::Error::new_spanned(&field, "boot option fields must be `pub`"));
        }

        let OptionArgs { name, default } = {
            let (option_attrs, attrs): (Vec<_>, Vec<_>) = mem::take(&mut field.attrs)
                .into_iter()
                .partition(|attr| attr.path().is_ident("option"));
            field.attrs = attrs;
            match option_attrs.as_slice() {
                [attr] => attr.parse_args::<OptionArgs>()?,
                [] => {
                    return Err(syn::Error::new_spanned(&field, "missing `#[option]` attribute"));
                }
                [_, extra, ..] => {
                    return Err(syn::Error::new_spanned(extra, "duplicate `#[option]` attribute"));
                }
            }
        };

        // This is attributed to the type of the field so that a failure of
        // the type to implement `OptionType` points to it.
        let default = default.unwrap_or_else(|| {
            let ty = &field.ty;
            parse_quote_spanned!(ty.span()=> <#ty as crate::OptionType>::DEFAULT)
        });

        let arch = {
            let cfgs: Vec<_> =
                field.attrs.iter().filter(|attr| attr.path().is_ident("cfg")).collect();
            match cfgs.as_slice() {
                [] => Arch::Common,
                [cfg] => cfg.parse_args::<Arch>()?,
                [_, extra, ..] => {
                    return Err(syn::Error::new_spanned(extra, "multiple `#[cfg]` attributes"));
                }
            }
        };

        if let Some(arch) = arch.name() {
            let val = name.value();
            let mut parts = val.split('.');
            let valid = matches!(
                (parts.next(), parts.next(), parts.next()),
                (Some(first), Some(second), Some(third))
                    if !first.is_empty() && second == arch && !third.is_empty()
            );
            if !valid {
                return Err(syn::Error::new_spanned(
                    &name,
                    format!("options specific to {arch} must be named \"*.{arch}.*\""),
                ));
            }
            let ident = field.ident.as_ref().expect("a named field");
            if !ident.to_string().starts_with(&format!("{arch}_")) {
                return Err(syn::Error::new_spanned(
                    ident,
                    format!("fields of options specific to {arch} must be named `{arch}_*`"),
                ));
            }
        }

        let val = name.value();

        // An option common to all architectures is not named as one specific
        // to an architecture would be, which further means that no two
        // options across the groups share a name.
        if arch == Arch::Common
            && let Some(second) = val.split('.').nth(1)
            && [Arch::Arm64, Arch::Riscv64, Arch::X86]
                .iter()
                .any(|arch| arch.name() == Some(second))
        {
            return Err(syn::Error::new_spanned(
                &name,
                format!("options named \"*.{second}.*\" must be specific to {second}"),
            ));
        }

        if val.split('.').any(str::is_empty) {
            return Err(syn::Error::new_spanned(
                &name,
                "option names must consist of non-empty, `.`-delimited components",
            ));
        }

        // Each line of the doc comment is a `#[doc = " ..."]` attribute. Any
        // other form of `#[doc]` (e.g., `#[doc(hidden)]`) is no part of it.
        let mut doc_lines = Vec::new();
        for attr in field.attrs.iter().filter(|attr| attr.path().is_ident("doc")) {
            let syn::Meta::NameValue(meta) = &attr.meta else {
                continue;
            };
            let line: LitStr = syn::parse2(meta.value.to_token_stream())?;
            let line = line.value();
            doc_lines.push(line.strip_prefix(' ').map(str::to_owned).unwrap_or(line));
        }
        let doc = doc_lines.join("\n");
        if doc.trim().is_empty() {
            return Err(syn::Error::new_spanned(&name, "boot options must have a doc comment"));
        }

        Ok(Self { field, name, default, arch, doc })
    }
}

impl ToTokens for BootOption {
    fn to_tokens(&self, tokens: &mut TokenStream2) {
        self.field.to_tokens(tokens);
    }
}

/// The definition of the `BootOptions` struct.
struct BootOptions {
    /// The attributes of the struct.
    attrs: Vec<Attribute>,

    /// The visibility of the struct.
    vis: Visibility,

    /// The name of the struct.
    ident: Ident,

    /// The fields of the struct, in order.
    options: Punctuated<BootOption, Token![,]>,
}

impl Parse for BootOptions {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let attrs = input.call(Attribute::parse_outer)?;
        let vis: Visibility = input.parse()?;
        let struct_token = input.parse::<Token![struct]>()?;
        if !matches!(vis, Visibility::Public(_)) {
            return Err(if matches!(vis, Visibility::Inherited) {
                syn::Error::new_spanned(struct_token, "the struct must be `pub`")
            } else {
                syn::Error::new_spanned(vis, "the struct must be `pub`")
            });
        }
        let ident: Ident = input.parse()?;
        let content;
        braced!(content in input);
        let options = content.parse_terminated(BootOption::parse, Token![,])?;

        // Options are ordered by architecture and then by name.
        for (prev, option) in options.iter().zip(options.iter().skip(1)) {
            match option.arch.cmp(&prev.arch) {
                Ordering::Less => {
                    return Err(syn::Error::new_spanned(
                        &option.name,
                        "options must be grouped by architecture, in the order of those common \
                         to all architectures, arm64, riscv64, and x86",
                    ));
                }
                Ordering::Equal if option.name.value() <= prev.name.value() => {
                    return Err(syn::Error::new_spanned(
                        &option.name,
                        format!(
                            "options must be listed in alphabetical order: \
                             \"{}\" follows \"{}\"",
                            option.name.value(),
                            prev.name.value(),
                        ),
                    ));
                }
                Ordering::Equal | Ordering::Greater => {}
            }
        }

        Ok(Self { attrs, vis, ident, options })
    }
}

impl ToTokens for BootOptions {
    fn to_tokens(&self, tokens: &mut TokenStream2) {
        let Self { attrs, vis, ident, options } = self;

        let name_consts = options.iter().map(|option| {
            let field = option.field.ident.as_ref().expect("a named field");
            let const_ident = format_ident!(
                "{}_NAME",
                field.unraw().to_string().to_uppercase(),
                span = field.span(),
            );
            let name = &option.name;
            let doc = format!("The name of the `{}` option.", name.value());
            quote! {
                #[doc = #doc]
                pub const #const_ident: &'static str = #name;
            }
        });

        let field_defaults = options.iter().map(|option| {
            let field = option.field.ident.as_ref().expect("a named field");
            let cfgs = option.field.attrs.iter().filter(|attr| attr.path().is_ident("cfg"));
            let default = &option.default;
            quote! {
                #(#cfgs)*
                #field: #default
            }
        });
        // The assertion about each option's type, which is attributed to the
        // type itself so that a failure points to it.
        let option_type_assertions = options.iter().map(|option| {
            let cfgs = option.field.attrs.iter().filter(|attr| attr.path().is_ident("cfg"));
            let ty = &option.field.ty;
            quote_spanned! {ty.span()=>
                #(#cfgs)*
                assert_option_type::<#ty>();
            }
        });

        // The visit of each option by `for_each_option()`. The default is
        // given as a value of the field's type, as that is what infers the
        // type of a literal, and as a constant so that it is sure to be
        // evaluated at compile time.
        let visits = options.iter().map(|option| {
            let field = option.field.ident.as_ref().expect("a named field");
            let cfgs = option.field.attrs.iter().filter(|attr| attr.path().is_ident("cfg"));
            let ty = &option.field.ty;
            let name = &option.name;
            let default = &option.default;
            quote! {
                #(#cfgs)*
                f(
                    #name,
                    &Formatted::<#ty>(&self.#field),
                    &Formatted::<#ty>(&const { #default }),
                );
            }
        });

        // The match arm of each option in `set()`, and the length of the
        // longest option name, past which an unrecognized name is not
        // repeated in the complaint about it.
        let max_name_len =
            options.iter().map(|option| option.name.value().len()).max().unwrap_or(0);
        let set_arms = options.iter().map(|option| {
            let field = option.field.ident.as_ref().expect("a named field");
            let cfgs = option.field.attrs.iter().filter(|attr| attr.path().is_ident("cfg"));
            let name = &option.name;
            let default = &option.default;
            quote! {
                #(#cfgs)*
                #name => crate::set_option(&mut self.#field, #default, name, value, complain),
            }
        });

        // The serialization of each option.
        let num_options = options.len();
        let entries = options.iter().map(|option| {
            let BootOption { field, name, default, arch, doc } = option;
            let ty = &field.ty;
            let field_ident = field.ident.as_ref().expect("a named field");
            let arch = match arch.name() {
                Some(arch) => quote! { ::core::option::Option::Some(#arch) },
                None => quote! { ::core::option::Option::None },
            };

            // An option specific to another architecture has no value to
            // give.
            let value = match field.attrs.iter().find(|attr| attr.path().is_ident("cfg")) {
                None => quote! { ::core::option::Option::Some(&self.#field_ident) },
                Some(cfg) => {
                    let predicate = cfg.parse_args::<TokenStream2>().expect("a `#[cfg]` predicate");
                    quote! {{
                        #cfg
                        { ::core::option::Option::Some(&self.#field_ident) }
                        #[cfg(not(#predicate))]
                        { ::core::option::Option::None }
                    }}
                }
            };
            quote! {
                seq.serialize_element(&Entry::<#ty> {
                    name: #name,
                    arch: #arch,
                    documentation: #doc,
                    default: #default,
                    value: #value,
                })?;
            }
        });

        tokens.extend(quote! {
            #(#attrs)*
            #vis struct #ident {
                #options
            }

            const _: () = {
                const fn assert_option_type<T: crate::OptionType>() {}
                #(#option_type_assertions)*
            };

            impl #ident {
                #(#name_consts)*

                /// Returns the boot options with their default values.
                pub const fn new() -> Self {
                    Self {
                        #(#field_defaults,)*
                    }
                }

                /// Calls `f` with the name, current value, and default value
                /// of each option in order, the values being displayed as
                /// they would be spelled on the kernel command line.
                pub fn for_each_option(
                    &self,
                    f: &mut dyn ::core::ops::FnMut(
                        &'static str,
                        &dyn ::core::fmt::Display,
                        &dyn ::core::fmt::Display,
                    ),
                ) {
                    // Displays an option value as `OptionType::format()`
                    // writes it. This is a generic type rather than a closure
                    // per value so that there is only one `Display`
                    // implementation per option type.
                    struct Formatted<'a, T>(&'a T);

                    impl<T: crate::OptionType> ::core::fmt::Display for Formatted<'_, T> {
                        fn fmt(
                            &self,
                            f: &mut ::core::fmt::Formatter<'_>,
                        ) -> ::core::fmt::Result {
                            self.0.format(f)
                        }
                    }

                    #(#visits)*
                }

                /// Sets the options given by a kernel command line. Each of
                /// its whitespace-separated words is either "name=value" or
                /// just "name", for which the value is empty, and sets the
                /// option so named to the value as parsed or, if that does
                /// not parse, to its default. A later word supersedes an
                /// earlier one.
                ///
                /// The command line is mutable as it is not to retain the
                /// values of certain options, which are overwritten once
                /// parsed.
                ///
                /// A complaint is written to `complain` about a value that
                /// does not parse. A word that names no option is ignored,
                /// with a complaint as well if the name begins with "kernel".
                pub fn set(
                    &mut self,
                    cmdline: &mut str,
                    complain: &mut dyn ::core::fmt::Write,
                ) {
                    crate::for_each_word(cmdline, &mut |name, value| match name {
                        #(#set_arms)*
                        _ => crate::complain_unrecognized(name, #max_name_len, complain),
                    });
                }
            }

            #[cfg(feature = "serde")]
            impl ::serde::Serialize for #ident {
                fn serialize<S: ::serde::Serializer>(
                    &self,
                    serializer: S
                ) -> ::core::result::Result<S::Ok, S::Error> {
                    use ::serde::ser::{SerializeMap as _, SerializeSeq as _};

                    struct Entry<'a, T> {
                        name: &'static str,
                        arch: ::core::option::Option<&'static str>,
                        documentation: &'static str,
                        default: T,
                        value: ::core::option::Option<&'a T>,
                    }

                    impl<T: crate::OptionType> ::serde::Serialize for Entry<'_, T> {
                        fn serialize<S: ::serde::Serializer>(
                            &self,
                            serializer: S
                        ) -> ::core::result::Result<S::Ok, S::Error> {
                            let mut map = serializer.serialize_map(::core::option::Option::Some(
                                4 + ::core::primitive::usize::from(self.arch.is_some())
                                    + ::core::primitive::usize::from(self.value.is_some())
                            ))?;
                            map.serialize_entry("name", self.name)?;
                            if let ::core::option::Option::Some(arch) = self.arch {
                                map.serialize_entry("arch", arch)?;
                            }
                            map.serialize_entry(
                                "syntax",
                                &::core::format_args!("{}", ::core::fmt::from_fn(T::syntax))
                            )?;
                            map.serialize_entry("documentation", self.documentation)?;
                            map.serialize_entry(
                                "default",
                                &::core::format_args!(
                                    "{}",
                                    ::core::fmt::from_fn(|f| self.default.format(f))
                                )
                            )?;
                            if let ::core::option::Option::Some(value) = self.value {
                                map.serialize_entry(
                                    "value",
                                    &::core::format_args!(
                                        "{}",
                                        ::core::fmt::from_fn(|f| value.format(f))
                                    )
                                )?;
                            }
                            map.end()
                        }
                    }

                    let mut seq =
                        serializer.serialize_seq(::core::option::Option::Some(#num_options))?;
                    #(#entries)*
                    seq.end()
                }
            }
        });
    }
}

/// The definition of an enum that is the type of a boot option.
struct OptionEnum {
    /// The enum, less the `#[value]` and `#[default]` attributes of its
    /// variants.
    item: ItemEnum,

    /// The `#[default]` variant.
    default: Ident,

    /// The `#[value]` of each variant, in order.
    values: Vec<LitStr>,
}

impl Parse for OptionEnum {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut item: ItemEnum = input.parse()?;
        reject_generics(&item.generics)?;
        let mut default = None;
        let mut values = Vec::new();
        let mut seen_values = HashSet::new();
        for variant in &mut item.variants {
            if !matches!(variant.fields, Fields::Unit) {
                return Err(syn::Error::new_spanned(
                    &variant.fields,
                    "option enum variants must be unit variants",
                ));
            }
            let mut value_attrs = Vec::new();
            let mut default_attrs = Vec::new();
            variant.attrs.retain(|attr| {
                if attr.path().is_ident("value") {
                    value_attrs.push(attr.clone());
                    false
                } else if attr.path().is_ident("default") {
                    default_attrs.push(attr.clone());
                    false
                } else {
                    true
                }
            });
            let value = match value_attrs.as_slice() {
                [attr] => attr.parse_args::<LitStr>()?,
                [] => {
                    return Err(syn::Error::new_spanned(
                        &variant.ident,
                        "missing `#[value]` attribute",
                    ));
                }
                [_, extra, ..] => {
                    return Err(syn::Error::new_spanned(extra, "duplicate `#[value]` attribute"));
                }
            };
            if !seen_values.insert(value.value()) {
                return Err(syn::Error::new_spanned(&value, "duplicate `#[value]` string"));
            }

            // A spelling is a part of a word of the kernel command line,
            // which is delimited by whitespace.
            let spelling = value.value();
            if spelling.is_empty() || !spelling.bytes().all(|byte| byte.is_ascii_graphic()) {
                return Err(syn::Error::new_spanned(
                    &value,
                    "`#[value]` strings must be non-empty and of printable, non-whitespace ASCII",
                ));
            }
            match default_attrs.as_slice() {
                [] => {}
                [attr] => {
                    attr.meta.require_path_only()?;
                    if default.replace(variant.ident.clone()).is_some() {
                        return Err(syn::Error::new_spanned(
                            &variant.ident,
                            "multiple `#[default]` variants",
                        ));
                    }
                }
                [_, extra, ..] => {
                    return Err(syn::Error::new_spanned(extra, "duplicate `#[default]` attribute"));
                }
            }
            values.push(value);
        }
        let Some(default) = default else {
            return Err(syn::Error::new_spanned(&item.ident, "missing `#[default]` variant"));
        };
        Ok(Self { item, default, values })
    }
}

impl ToTokens for OptionEnum {
    fn to_tokens(&self, tokens: &mut TokenStream2) {
        let Self { item, default, values } = self;
        let ident = &item.ident;
        let variants = item.variants.iter().map(|variant| &variant.ident).collect::<Vec<_>>();
        let syntax =
            format!("[{}]", values.iter().map(LitStr::value).collect::<Vec<_>>().join(" | "));
        tokens.extend(quote! {
            #item

            impl crate::OptionType for #ident {
                const DEFAULT: Self = Self::#default;

                fn syntax(f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                    f.write_str(#syntax)
                }

                fn format(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                    f.write_str(match self {
                        #(Self::#variants => #values,)*
                    })
                }

                fn parse(&mut self, value: &mut str) -> bool {
                    *self = match &*value {
                        #(#values => Self::#variants,)*
                        _ => return false,
                    };
                    true
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns the result of applying `#[boot_options]` to the given item.
    fn apply_macro(item: TokenStream2) -> syn::Result<TokenStream2> {
        syn::parse2::<BootOptions>(item).map(|item| item.to_token_stream())
    }

    /// Returns the result of applying `#[check_cpp_layout]` to the given item.
    fn apply_check_cpp_layout(item: TokenStream2) -> syn::Result<TokenStream2> {
        syn::parse2::<LayoutChecked>(item).map(|item| item.to_token_stream())
    }

    /// Returns the result of applying `#[option_enum]` to the given item.
    fn apply_option_enum(item: TokenStream2) -> syn::Result<TokenStream2> {
        syn::parse2::<OptionEnum>(item).map(|item| item.to_token_stream())
    }

    #[test]
    fn option_enums_are_expanded() {
        let expanded = apply_option_enum(quote! {
            /// Docs for `Foo`.
            #[repr(u8)]
            pub enum Foo {
                #[value("bar")]
                Bar = 0,

                /// Docs for `Baz`.
                #[default]
                #[value("baz-baz")]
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
                Baz = 1,
            }

            impl crate::OptionType for Foo {
                const DEFAULT: Self = Self::Baz;

                fn syntax(f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                    f.write_str("[bar | baz-baz]")
                }

                fn format(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                    f.write_str(match self {
                        Self::Bar => "bar",
                        Self::Baz => "baz-baz",
                    })
                }

                fn parse(&mut self, value: &mut str) -> bool {
                    *self = match &*value {
                        "bar" => Self::Bar,
                        "baz-baz" => Self::Baz,
                        _ => return false,
                    };
                    true
                }
            }
        };
        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn missing_value_attributes_are_rejected() {
        let err = apply_option_enum(quote! {
            pub enum Foo {
                #[default]
                #[value("bar")]
                Bar,
                Baz,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "missing `#[value]` attribute");
    }

    #[test]
    fn duplicate_value_attributes_are_rejected() {
        let err = apply_option_enum(quote! {
            pub enum Foo {
                #[default]
                #[value("bar")]
                #[value("baz")]
                Bar,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "duplicate `#[value]` attribute");
    }

    #[test]
    fn malformed_value_attributes_are_rejected() {
        for (attr, expected) in [
            (quote! { #[value] }, "expected attribute arguments in parentheses: #[value(...)]"),
            (quote! { #[value = "bar"] }, "expected parentheses: #[value(...)]"),
            (quote! { #[value()] }, "unexpected end of input, expected string literal"),
            (quote! { #[value(bar)] }, "expected string literal"),
            (quote! { #[value("bar", "baz")] }, "unexpected token"),
        ] {
            let err = apply_option_enum(quote! {
                pub enum Foo {
                    #[default]
                    #attr
                    Bar,
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), expected);
        }
    }

    #[test]
    fn invalid_value_strings_are_rejected() {
        for value in ["", "a b", "a\tb", "a\0b", "\u{e9}"] {
            let err = apply_option_enum(quote! {
                pub enum Foo {
                    #[default]
                    #[value(#value)]
                    Bar,
                }
            })
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "`#[value]` strings must be non-empty and of printable, non-whitespace ASCII"
            );
        }
    }

    #[test]
    fn missing_default_variants_are_rejected() {
        let err = apply_option_enum(quote! {
            pub enum Foo {
                #[value("bar")]
                Bar,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "missing `#[default]` variant");
    }

    #[test]
    fn multiple_default_variants_are_rejected() {
        let err = apply_option_enum(quote! {
            pub enum Foo {
                #[default]
                #[value("bar")]
                Bar,

                #[default]
                #[value("baz")]
                Baz,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "multiple `#[default]` variants");
    }

    #[test]
    fn duplicate_value_strings_are_rejected() {
        let err = apply_option_enum(quote! {
            pub enum Foo {
                #[default]
                #[value("bar")]
                Bar,
                #[value("bar")]
                Baz,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "duplicate `#[value]` string");
    }

    #[test]
    fn duplicate_default_attributes_are_rejected() {
        let err = apply_option_enum(quote! {
            pub enum Foo {
                #[default]
                #[default]
                #[value("bar")]
                Bar,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "duplicate `#[default]` attribute");
    }

    #[test]
    fn malformed_default_attributes_are_rejected() {
        for attr in [quote! { #[default(bar)] }, quote! { #[default = "bar"] }] {
            let err = apply_option_enum(quote! {
                pub enum Foo {
                    #attr
                    #[value("bar")]
                    Bar,
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), "unexpected token in attribute");
        }
    }

    #[test]
    fn generic_option_enums_are_rejected() {
        let err = apply_option_enum(quote! {
            pub enum Foo<T> {
                #[default]
                Bar,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "generic types are not supported");

        let err = apply_option_enum(quote! {
            pub enum Foo
            where
                u8: Copy,
            {
                #[default]
                Bar,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "`where` clauses are not supported");
    }

    #[test]
    fn non_unit_variants_are_rejected() {
        for variant in [quote! { Bar(u8) }, quote! { Bar { x: u8 } }] {
            let err = apply_option_enum(quote! {
                pub enum Foo {
                    #[default]
                    #[value("bar")]
                    #variant,
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), "option enum variants must be unit variants");
        }
    }

    #[test]
    fn option_attributes_are_removed() {
        let expanded = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `a.a`.
                #[option("a.a", default = 30)]
                pub a_a: u8,

                /// Docs for `a.b`.
                #[option("a.b")]
                pub a_b: bool,

                /// Docs for `a.c`.
                #[option("a.c")]
                pub a_c: Baz,

                /// Docs for `kernel.arm64.b`.
                #[cfg(target_arch = "aarch64")]
                #[option("kernel.arm64.b", default = Foo::Bar)]
                pub arm64_b: Foo,

                /// Docs for `kernel.x86.a`.
                #[cfg(target_arch = "x86_64")]
                #[option("kernel.x86.a")]
                pub x86_a: u64,
            }
        })
        .unwrap();
        let expected = quote! {
            pub struct BootOptions {
                /// Docs for `a.a`.
                pub a_a: u8,

                /// Docs for `a.b`.
                pub a_b: bool,

                /// Docs for `a.c`.
                pub a_c: Baz,

                /// Docs for `kernel.arm64.b`.
                #[cfg(target_arch = "aarch64")]
                pub arm64_b: Foo,

                /// Docs for `kernel.x86.a`.
                #[cfg(target_arch = "x86_64")]
                pub x86_a: u64,
            }

            const _: () = {
                const fn assert_option_type<T: crate::OptionType>() {}
                assert_option_type::<u8>();
                assert_option_type::<bool>();
                assert_option_type::<Baz>();
                #[cfg(target_arch = "aarch64")]
                assert_option_type::<Foo>();
                #[cfg(target_arch = "x86_64")]
                assert_option_type::<u64>();
            };

            impl BootOptions {
                #[doc = "The name of the `a.a` option."]
                pub const A_A_NAME: &'static str = "a.a";
                #[doc = "The name of the `a.b` option."]
                pub const A_B_NAME: &'static str = "a.b";
                #[doc = "The name of the `a.c` option."]
                pub const A_C_NAME: &'static str = "a.c";
                #[doc = "The name of the `kernel.arm64.b` option."]
                pub const ARM64_B_NAME: &'static str = "kernel.arm64.b";
                #[doc = "The name of the `kernel.x86.a` option."]
                pub const X86_A_NAME: &'static str = "kernel.x86.a";

                /// Returns the boot options with their default values.
                pub const fn new() -> Self {
                    Self {
                        a_a: 30,
                        a_b: <bool as crate::OptionType>::DEFAULT,
                        a_c: <Baz as crate::OptionType>::DEFAULT,
                        #[cfg(target_arch = "aarch64")]
                        arm64_b: Foo::Bar,
                        #[cfg(target_arch = "x86_64")]
                        x86_a: <u64 as crate::OptionType>::DEFAULT,
                    }
                }

                /// Calls `f` with the name, current value, and default value
                /// of each option in order, the values being displayed as
                /// they would be spelled on the kernel command line.
                pub fn for_each_option(
                    &self,
                    f: &mut dyn ::core::ops::FnMut(
                        &'static str,
                        &dyn ::core::fmt::Display,
                        &dyn ::core::fmt::Display,
                    ),
                ) {
                    struct Formatted<'a, T>(&'a T);

                    impl<T: crate::OptionType> ::core::fmt::Display for Formatted<'_, T> {
                        fn fmt(
                            &self,
                            f: &mut ::core::fmt::Formatter<'_>,
                        ) -> ::core::fmt::Result {
                            self.0.format(f)
                        }
                    }

                    f(
                        "a.a",
                        &Formatted::<u8>(&self.a_a),
                        &Formatted::<u8>(&const { 30 }),
                    );
                    f(
                        "a.b",
                        &Formatted::<bool>(&self.a_b),
                        &Formatted::<bool>(&const { <bool as crate::OptionType>::DEFAULT }),
                    );
                    f(
                        "a.c",
                        &Formatted::<Baz>(&self.a_c),
                        &Formatted::<Baz>(&const { <Baz as crate::OptionType>::DEFAULT }),
                    );
                    #[cfg(target_arch = "aarch64")]
                    f(
                        "kernel.arm64.b",
                        &Formatted::<Foo>(&self.arm64_b),
                        &Formatted::<Foo>(&const { Foo::Bar }),
                    );
                    #[cfg(target_arch = "x86_64")]
                    f(
                        "kernel.x86.a",
                        &Formatted::<u64>(&self.x86_a),
                        &Formatted::<u64>(&const { <u64 as crate::OptionType>::DEFAULT }),
                    );
                }

                /// Sets the options given by a kernel command line. Each of
                /// its whitespace-separated words is either "name=value" or
                /// just "name", for which the value is empty, and sets the
                /// option so named to the value as parsed or, if that does
                /// not parse, to its default. A later word supersedes an
                /// earlier one.
                ///
                /// The command line is mutable as it is not to retain the
                /// values of certain options, which are overwritten once
                /// parsed.
                ///
                /// A complaint is written to `complain` about a value that
                /// does not parse. A word that names no option is ignored,
                /// with a complaint as well if the name begins with "kernel".
                pub fn set(
                    &mut self,
                    cmdline: &mut str,
                    complain: &mut dyn ::core::fmt::Write,
                ) {
                    crate::for_each_word(cmdline, &mut |name, value| match name {
                        "a.a" => crate::set_option(&mut self.a_a, 30, name, value, complain),
                        "a.b" => crate::set_option(
                            &mut self.a_b,
                            <bool as crate::OptionType>::DEFAULT,
                            name,
                            value,
                            complain
                        ),
                        "a.c" => crate::set_option(
                            &mut self.a_c,
                            <Baz as crate::OptionType>::DEFAULT,
                            name,
                            value,
                            complain
                        ),
                        #[cfg(target_arch = "aarch64")]
                        "kernel.arm64.b" => crate::set_option(
                            &mut self.arm64_b,
                            Foo::Bar,
                            name,
                            value,
                            complain
                        ),
                        #[cfg(target_arch = "x86_64")]
                        "kernel.x86.a" => crate::set_option(
                            &mut self.x86_a,
                            <u64 as crate::OptionType>::DEFAULT,
                            name,
                            value,
                            complain
                        ),
                        _ => crate::complain_unrecognized(name, 14usize, complain),
                    });
                }
            }

            #[cfg(feature = "serde")]
            impl ::serde::Serialize for BootOptions {
                fn serialize<S: ::serde::Serializer>(
                    &self,
                    serializer: S
                ) -> ::core::result::Result<S::Ok, S::Error> {
                    use ::serde::ser::{SerializeMap as _, SerializeSeq as _};

                    struct Entry<'a, T> {
                        name: &'static str,
                        arch: ::core::option::Option<&'static str>,
                        documentation: &'static str,
                        default: T,
                        value: ::core::option::Option<&'a T>,
                    }

                    impl<T: crate::OptionType> ::serde::Serialize for Entry<'_, T> {
                        fn serialize<S: ::serde::Serializer>(
                            &self,
                            serializer: S
                        ) -> ::core::result::Result<S::Ok, S::Error> {
                            let mut map = serializer.serialize_map(::core::option::Option::Some(
                                4 + ::core::primitive::usize::from(self.arch.is_some())
                                    + ::core::primitive::usize::from(self.value.is_some())
                            ))?;
                            map.serialize_entry("name", self.name)?;
                            if let ::core::option::Option::Some(arch) = self.arch {
                                map.serialize_entry("arch", arch)?;
                            }
                            map.serialize_entry(
                                "syntax",
                                &::core::format_args!("{}", ::core::fmt::from_fn(T::syntax))
                            )?;
                            map.serialize_entry("documentation", self.documentation)?;
                            map.serialize_entry(
                                "default",
                                &::core::format_args!(
                                    "{}",
                                    ::core::fmt::from_fn(|f| self.default.format(f))
                                )
                            )?;
                            if let ::core::option::Option::Some(value) = self.value {
                                map.serialize_entry(
                                    "value",
                                    &::core::format_args!(
                                        "{}",
                                        ::core::fmt::from_fn(|f| value.format(f))
                                    )
                                )?;
                            }
                            map.end()
                        }
                    }

                    let mut seq =
                        serializer.serialize_seq(::core::option::Option::Some(5usize))?;
                    seq.serialize_element(&Entry::<u8> {
                        name: "a.a",
                        arch: ::core::option::Option::None,
                        documentation: "Docs for `a.a`.",
                        default: 30,
                        value: ::core::option::Option::Some(&self.a_a),
                    })?;
                    seq.serialize_element(&Entry::<bool> {
                        name: "a.b",
                        arch: ::core::option::Option::None,
                        documentation: "Docs for `a.b`.",
                        default: <bool as crate::OptionType>::DEFAULT,
                        value: ::core::option::Option::Some(&self.a_b),
                    })?;
                    seq.serialize_element(&Entry::<Baz> {
                        name: "a.c",
                        arch: ::core::option::Option::None,
                        documentation: "Docs for `a.c`.",
                        default: <Baz as crate::OptionType>::DEFAULT,
                        value: ::core::option::Option::Some(&self.a_c),
                    })?;
                    seq.serialize_element(&Entry::<Foo> {
                        name: "kernel.arm64.b",
                        arch: ::core::option::Option::Some("arm64"),
                        documentation: "Docs for `kernel.arm64.b`.",
                        default: Foo::Bar,
                        value: {
                            #[cfg(target_arch = "aarch64")]
                            { ::core::option::Option::Some(&self.arm64_b) }
                            #[cfg(not(target_arch = "aarch64"))]
                            { ::core::option::Option::None }
                        },
                    })?;
                    seq.serialize_element(&Entry::<u64> {
                        name: "kernel.x86.a",
                        arch: ::core::option::Option::Some("x86"),
                        documentation: "Docs for `kernel.x86.a`.",
                        default: <u64 as crate::OptionType>::DEFAULT,
                        value: {
                            #[cfg(target_arch = "x86_64")]
                            { ::core::option::Option::Some(&self.x86_a) }
                            #[cfg(not(target_arch = "x86_64"))]
                            { ::core::option::Option::None }
                        },
                    })?;
                    seq.end()
                }
            }
        };
        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn unknown_option_arguments_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `foo.bar`.
                #[option("foo.bar", bogus = 1)]
                pub foo_bar: u8,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "expected `default`");
    }

    #[test]
    fn trailing_commas_in_option_arguments_are_accepted() {
        for args in [quote! { "foo.bar", }, quote! { "foo.bar", default = 1, }] {
            apply_macro(quote! {
                pub struct BootOptions {
                    /// Docs for `foo.bar`.
                    #[option(#args)]
                    pub foo_bar: u8,
                }
            })
            .unwrap();
        }
    }

    #[test]
    fn malformed_option_arguments_are_rejected() {
        for (args, message) in [
            (quote! { "foo.bar", default }, "expected `=`"),
            (quote! { "foo.bar", default = 1, extra = 2 }, "unexpected token"),
            (quote! { "foo.bar", default = 1, default = 2 }, "unexpected token"),
            (quote! { "foo.bar", default = 1,, }, "unexpected token"),
            (quote! { "foo.bar" default = 1 }, "unexpected token"),
        ] {
            let err = apply_macro(quote! {
                pub struct BootOptions {
                    /// Docs for `foo.bar`.
                    #[option(#args)]
                    pub foo_bar: u8,
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), message, "{args}");
        }
    }

    #[test]
    fn undocumented_options_are_rejected() {
        for docs in [
            quote! {},
            quote! { #[doc = ""] },
            quote! { #[doc = "   "] },
            quote! { #[doc(hidden)] },
        ] {
            let err = apply_macro(quote! {
                pub struct BootOptions {
                    #docs
                    #[option("foo.bar")]
                    pub bar: bool,
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), "boot options must have a doc comment");
        }
    }

    #[test]
    fn doc_comments_are_the_documentation() {
        // Blank lines and any indentation beyond the first space of a line
        // are preserved, and other forms of `#[doc]` are passed over.
        let expanded = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `foo.bar`:
                ///
                ///  * one
                ///    and more
                #[doc(alias = "baz")]
                ///No leading space.
                #[option("foo.bar")]
                pub bar: bool,
            }
        })
        .unwrap();
        let documentation = "Docs for `foo.bar`:\n\n * one\n   and more\nNo leading space.";
        let expected = quote! { documentation: #documentation, };
        assert!(expanded.to_string().contains(&expected.to_string()));
    }

    #[test]
    fn missing_option_attributes_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `foo.bar`.
                #[option("foo.bar")]
                pub foo_bar: u8,

                /// Docs for `foo.baz`.
                pub foo_baz: u32,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "missing `#[option]` attribute");
    }

    #[test]
    fn duplicate_option_attributes_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `foo.bar`.
                #[option("foo.bar")]
                #[option("foo.baz")]
                pub foo_bar: u8,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "duplicate `#[option]` attribute");
    }

    #[test]
    fn unordered_options_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `foo.baz`.
                #[option("foo.baz")]
                pub foo_baz: u8,

                /// Docs for `foo.bar`.
                #[option("foo.bar")]
                pub foo_bar: u8,
            }
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "options must be listed in alphabetical order: \"foo.bar\" follows \"foo.baz\""
        );
    }

    #[test]
    fn repeated_options_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `foo.bar`.
                #[option("foo.bar")]
                pub foo_bar: u8,

                /// Docs for `foo.bar`.
                #[option("foo.bar")]
                pub foo_bar2: u8,
            }
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "options must be listed in alphabetical order: \"foo.bar\" follows \"foo.bar\""
        );
    }

    #[test]
    fn unordered_architecture_specific_options_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `foo.bar`.
                #[option("foo.bar")]
                pub foo_bar: u8,

                /// Docs for `kernel.x86.b`.
                #[cfg(target_arch = "x86_64")]
                #[option("kernel.x86.b")]
                pub x86_b: u8,

                /// Docs for `kernel.x86.a`.
                #[cfg(target_arch = "x86_64")]
                #[option("kernel.x86.a")]
                pub x86_a: u8,
            }
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "options must be listed in alphabetical order: \"kernel.x86.a\" follows \"kernel.x86.b\""
        );
    }

    #[test]
    fn architecture_specific_options_are_named_by_second_component() {
        apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `foo.x86.bar`.
                #[cfg(target_arch = "x86_64")]
                #[option("foo.x86.bar")]
                pub x86_foo: u8,
            }
        })
        .unwrap();
    }

    #[test]
    fn misnamed_architecture_specific_fields_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `kernel.x86.foo`.
                #[cfg(target_arch = "x86_64")]
                #[option("kernel.x86.foo")]
                pub foo: u8,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "fields of options specific to x86 must be named `x86_*`");
    }

    #[test]
    fn misnamed_architecture_specific_options_are_rejected() {
        for (target_arch, arch) in [("aarch64", "arm64"), ("riscv64", "riscv64"), ("x86_64", "x86")]
        {
            for bad_name in [
                "kernel.foo".to_string(),
                format!("kernel.{arch}"),
                format!(".{arch}.foo"),
                format!("kernel.{arch}."),
            ] {
                let err = apply_macro(quote! {
                    pub struct BootOptions {
                        /// Docs for `kernel.foo`.
                        #[cfg(target_arch = #target_arch)]
                        #[option(#bad_name)]
                        pub foo: u8,
                    }
                })
                .unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("options specific to {arch} must be named \"*.{arch}.*\"")
                );
            }
        }
    }

    #[test]
    fn common_options_named_as_architecture_specific_are_rejected() {
        for arch in ["arm64", "riscv64", "x86"] {
            let name = format!("kernel.{arch}.foo");
            let err = apply_macro(quote! {
                pub struct BootOptions {
                    /// Docs for `kernel.$arch.foo`.
                    #[option(#name)]
                    pub foo: u8,
                }
            })
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("options named \"*.{arch}.*\" must be specific to {arch}")
            );
        }
    }

    #[test]
    fn option_names_with_empty_components_are_rejected() {
        const MESSAGE: &str = "option names must consist of non-empty, `.`-delimited components";

        for bad_name in ["", ".foo", "foo.", "kernel..foo"] {
            let err = apply_macro(quote! {
                pub struct BootOptions {
                    /// Docs for `foo`.
                    #[option(#bad_name)]
                    pub foo: u8,
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), MESSAGE, "{bad_name:?}");
        }

        for bad_name in ["kernel.x86.foo.", "kernel.x86.foo..bar"] {
            let err = apply_macro(quote! {
                pub struct BootOptions {
                    /// Docs for `kernel.x86.foo`.
                    #[cfg(target_arch = "x86_64")]
                    #[option(#bad_name)]
                    pub x86_foo: u8,
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), MESSAGE, "{bad_name:?}");
        }
    }

    #[test]
    fn unsupported_cfgs_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `kernel.foo`.
                #[cfg(feature = "foo")]
                #[option("kernel.foo")]
                pub foo: u8,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "expected `target_arch`");
    }

    #[test]
    fn unsupported_architectures_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `kernel.arm.foo`.
                #[cfg(target_arch = "arm")]
                #[option("kernel.arm.foo")]
                pub foo: u8,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "unsupported `target_arch`");
    }

    const UNGROUPED: &str = "options must be grouped by architecture, in the order of those \
                             common to all architectures, arm64, riscv64, and x86";

    #[test]
    fn common_options_after_architecture_specific_ones_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `kernel.x86.a`.
                #[cfg(target_arch = "x86_64")]
                #[option("kernel.x86.a")]
                pub x86_a: u8,

                /// Docs for `foo.zzz`.
                #[option("foo.zzz")]
                pub foo_zzz: u8,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), UNGROUPED);
    }

    #[test]
    fn unordered_architectures_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `kernel.x86.a`.
                #[cfg(target_arch = "x86_64")]
                #[option("kernel.x86.a")]
                pub x86_a: u8,

                /// Docs for `kernel.arm64.a`.
                #[cfg(target_arch = "aarch64")]
                #[option("kernel.arm64.a")]
                pub arm64_a: u8,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), UNGROUPED);
    }

    #[test]
    fn noncontiguous_architecture_specific_options_are_rejected() {
        let err = apply_macro(quote! {
            pub struct BootOptions {
                /// Docs for `kernel.arm64.a`.
                #[cfg(target_arch = "aarch64")]
                #[option("kernel.arm64.a")]
                pub arm64_a: u8,

                /// Docs for `kernel.x86.a`.
                #[cfg(target_arch = "x86_64")]
                #[option("kernel.x86.a")]
                pub x86_a: u8,

                /// Docs for `kernel.arm64.b`.
                #[cfg(target_arch = "aarch64")]
                #[option("kernel.arm64.b")]
                pub arm64_b: u8,
            }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), UNGROUPED);
    }

    #[test]
    fn non_pub_struct_is_rejected() {
        for item in [quote! { struct BootOptions {} }, quote! { pub(crate) struct BootOptions {} }]
        {
            let err = apply_macro(item).unwrap_err();
            assert_eq!(err.to_string(), "the struct must be `pub`");
        }
    }

    #[test]
    fn struct_name_is_arbitrary() {
        let expanded = apply_macro(quote! {
            pub struct OtherOptions {}
        })
        .unwrap()
        .to_string();
        assert!(expanded.contains("impl OtherOptions"));
    }

    #[test]
    fn non_pub_option_field_is_rejected() {
        for field in [quote! { foo_bar: u8 }, quote! { pub(crate) foo_bar: u8 }] {
            let err = apply_macro(quote! {
                pub struct BootOptions {
                    #[option("foo.bar")]
                    #field,
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), "boot option fields must be `pub`");
        }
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
    fn non_unit_variants_are_rejected_by_layout_check() {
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

        for item in [
            quote! { #[repr(C)] pub struct Foo(u8) where u8: Copy; },
            quote! { #[repr(u8)] pub enum Foo where u8: Copy { Bar } },
        ] {
            let err = apply_check_cpp_layout(item).unwrap_err();
            assert_eq!(err.to_string(), "`where` clauses are not supported");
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
