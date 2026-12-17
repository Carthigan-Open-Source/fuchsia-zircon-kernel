// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Procedural macro for Zircon kernel syscall entry points.

use proc_macro::TokenStream;
use proc_macro2::{TokenStream as TokenStream2, TokenTree};
use quote::quote;
use syn::ext::IdentExt as _;
use syn::parse::{Nothing, Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{
    Abi, AttrStyle, Attribute, FnArg, Ident, ItemFn, Meta, Pat, Path, Safety, Signature, Token,
    Visibility, parse_quote,
};

fn is_cfg_path(path: &Path) -> bool {
    path.segments.last().is_some_and(|seg| seg.ident.unraw() == "cfg")
}

fn is_cfg_attr_path(path: &Path) -> bool {
    path.segments.last().is_some_and(|seg| seg.ident.unraw() == "cfg_attr")
}

fn validate_cfg_attr(meta: &Meta) -> syn::Result<()> {
    let list = meta.require_list()?;
    list.parse_args_with(|input: ParseStream<'_>| {
        // Skip the configuration predicate up to the first top-level comma.
        while !input.is_empty() && !input.peek(Token![,]) {
            input.parse::<TokenTree>()?;
        }
        if input.is_empty() {
            return Err(syn::Error::new_spanned(
                meta,
                "expected `,` in `#[cfg_attr(predicate, ...)]`",
            ));
        }
        input.parse::<Token![,]>()?;

        let nested = Punctuated::<Meta, Token![,]>::parse_terminated(input)?;
        for nested_meta in &nested {
            if is_cfg_path(nested_meta.path()) {
                return Err(syn::Error::new_spanned(
                    nested_meta,
                    "#[syscall] functions cannot use `cfg` inside `#[cfg_attr(...)]`",
                ));
            }
            if is_cfg_attr_path(nested_meta.path()) {
                validate_cfg_attr(nested_meta)?;
            }
        }
        Ok(())
    })
}

/// Parsed and validated `sys_<name>` function annotated with [`syscall`].
struct Syscall {
    fn_item: ItemFn,
    base_name: Ident,
}

impl Parse for Syscall {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        // `ItemFn::parse` delegates to `Signature::parse`, which rejects `safe fn` with a generic
        // "expected `fn`" error instead of populating `Safety::Safe`. Check for an explicit `safe`
        // qualifier up front so callers get a clear diagnostic.
        let fork = input.fork();
        if fork.call(Attribute::parse_outer).is_ok()
            && fork.parse::<Visibility>().is_ok()
            && fork.parse::<Option<Token![const]>>().is_ok()
            && fork.parse::<Option<Token![async]>>().is_ok()
            && let Ok(Some(safe_token)) = fork.parse::<Option<Token![safe]>>()
            && fork.parse::<Option<Abi>>().is_ok()
            && fork.peek(Token![fn])
        {
            return Err(syn::Error::new_spanned(
                safe_token,
                "#[syscall] functions cannot have an explicit `safe` qualifier",
            ));
        }

        let fn_item: ItemFn = input.parse()?;
        fn_item.modifiers.require_empty()?;

        for attr in &fn_item.attrs {
            if matches!(attr.style, AttrStyle::Inner(_)) {
                return Err(syn::Error::new_spanned(
                    attr,
                    "#[syscall] functions cannot have inner attributes",
                ));
            }
            if is_cfg_attr_path(attr.path()) {
                validate_cfg_attr(&attr.meta)?;
            }
        }

        let Signature {
            constness,
            asyncness,
            safety,
            abi,
            fn_token: _,
            ident: fn_name,
            generics,
            paren_token: _,
            inputs,
            variadic,
            output: _,
        } = &fn_item.sig;

        if let Some(constness) = constness {
            return Err(syn::Error::new_spanned(
                constness,
                "#[syscall] functions cannot be `const`",
            ));
        }

        if let Some(asyncness) = asyncness {
            return Err(syn::Error::new_spanned(
                asyncness,
                "#[syscall] functions cannot be `async`",
            ));
        }

        match safety {
            Safety::Default => {}
            Safety::Unsafe(unsafe_token) => {
                return Err(syn::Error::new_spanned(
                    unsafe_token,
                    "#[syscall] functions cannot be `unsafe`",
                ));
            }
            Safety::Safe(_) => {
                unreachable!("`ItemFn::parse` never constructs `Safety::Safe`")
            }
        }

        if let Some(abi) = abi {
            return Err(syn::Error::new_spanned(
                abi,
                "#[syscall] functions cannot specify an explicit ABI",
            ));
        }

        if generics.lt_token.is_some() {
            return Err(syn::Error::new_spanned(
                generics,
                "#[syscall] functions cannot be generic",
            ));
        }

        if let Some(where_clause) = &generics.where_clause {
            return Err(syn::Error::new_spanned(
                where_clause,
                "#[syscall] functions cannot have a `where` clause",
            ));
        }

        if let Some(variadic) = variadic {
            return Err(syn::Error::new_spanned(
                variadic,
                "#[syscall] functions cannot be variadic",
            ));
        }

        let fn_name_string = fn_name.to_string();
        let Some(syscall_name) = fn_name_string.strip_prefix("sys_") else {
            return Err(syn::Error::new_spanned(
                fn_name,
                "#[syscall] function names must start with 'sys_' prefix",
            ));
        };

        let Ok(mut base_name) = syn::parse_str::<Ident>(syscall_name) else {
            return Err(syn::Error::new_spanned(
                fn_name,
                "#[syscall] function name after 'sys_' prefix must be a valid identifier",
            ));
        };
        base_name.set_span(fn_name.span());

        for arg in inputs {
            match arg {
                FnArg::Typed(pat_type) => match &*pat_type.pat {
                    Pat::Ident(_) => {}
                    _ => {
                        return Err(syn::Error::new_spanned(
                            &pat_type.pat,
                            "#[syscall] only supports identifier patterns for arguments",
                        ));
                    }
                },
                FnArg::Receiver(receiver) => {
                    return Err(syn::Error::new_spanned(
                        receiver,
                        "#[syscall] functions cannot take `self`",
                    ));
                }
            }
        }

        Ok(Syscall { fn_item, base_name })
    }
}

fn syscall_impl(attr: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    let _: Nothing = syn::parse2(attr)?;
    let Syscall { mut fn_item, base_name } = syn::parse2(item)?;

    let cfg_attrs: Vec<Attribute> =
        fn_item.attrs.iter().filter(|attr| is_cfg_path(attr.path())).cloned().collect();
    // Syscall arity (up to 8 arguments) is fixed by the public Zircon ABI.
    if fn_item.sig.inputs.len() > 7 {
        fn_item.attrs.push(parse_quote!(#[allow(clippy::too_many_arguments)]));
    }
    // The implementation is only called by the entry point generated below (and by tests), so it
    // keeps internal Rust linkage and can be inlined into it.
    let fn_name = &fn_item.sig.ident;
    let entry = frame_entry(&fn_item.sig, &base_name);

    Ok(quote! {
        #fn_item

        #(#cfg_attrs)*
        const _: crate::syscalls_rs::syscall_signatures::#base_name = #fn_name;

        #(#cfg_attrs)*
        #entry
    })
}

/// Returns whether `ty` is `&mut _`, which is how syscall signatures spell a singular output
/// handle (`&mut HandleValue`) that the entry point copies out to user memory.
fn is_out_handle(ty: &syn::Type) -> bool {
    matches!(ty, syn::Type::Reference(r) if r.mutability.is_some())
}

/// Generates the entry point `entry_<name>` of the syscall whose
/// implementation has signature `sig`.
///
/// The entry point validates the user PC, reads the raw argument registers from the saved user
/// register frame, sanitizes them into the implementation's parameter types, calls the
/// implementation, copies out any output handles and returns the raw 64-bit result.
fn frame_entry(sig: &Signature, base_name: &Ident) -> TokenStream2 {
    // Derive the generated entry symbol (`entry_<name>`) and its syscall number constant
    // (`ZX_SYS_<NAME>`, passed to `invalid_syscall_pc` if PC validation fails).
    let fn_name = &sig.ident;
    let entry_name = quote::format_ident!("entry_{}", base_name.unraw());
    let syscall_num =
        quote::format_ident!("ZX_SYS_{}", base_name.unraw().to_string().to_uppercase());
    let syscalls = quote!(crate::syscalls_rs::syscalls);

    // Partition per-argument codegen in one pass over the signature:
    // - `raw_idents` / `raw_exprs`: raw argument registers read from `frame` under a short-lived
    //   shared borrow that ends before calling `sys_<name>`.
    // - `out_handles`: stack locals for singular output handles.
    // - `call_args`: expressions passed to `sys_<name>` (sanitized inputs or `&mut out_handle_*`).
    // - `copy_outs`: copy output handles back to user memory after `sys_<name>` returns `Ok`.
    let mut raw_idents = Vec::new();
    let mut raw_exprs = Vec::new();
    let mut out_handles = Vec::new();
    let mut call_args = Vec::new();
    let mut copy_outs = Vec::new();
    for (index, arg) in sig.inputs.iter().enumerate() {
        let FnArg::Typed(pat_type) = arg else { unreachable!("receivers are rejected") };
        let raw = quote::format_ident!("raw_{}", index);
        raw_idents.push(raw.clone());
        raw_exprs.push(quote!(#syscalls::syscall_arg::<#index>(frame)));
        if is_out_handle(&pat_type.ty) {
            // Output handles are written into a stack local by `sys_<name>` and only copied out to
            // user memory once the syscall succeeds.
            let out = quote::format_ident!("out_handle_{}", index);
            out_handles.push(quote! {
                let mut #out = crate::object::HandleValue::new(zx_types::ZX_HANDLE_INVALID);
            });
            call_args.push(quote!(&mut #out));
            // If copying an output handle fails, the handle is already installed in the process
            // handle table (leaked from user mode's perspective): raise a handle-leak policy
            // exception and keep the first copy-out error while still attempting to copy out any
            // remaining handles.
            copy_outs.push(quote! {
                if let Err(err) =
                    crate::user_copy::UserOutPtr::<zx_types::zx_handle_t>::sanitize(#raw)
                        .copy_to_user(&#out.raw_value())
                {
                    core::hint::cold_path();
                    crate::kernel::thread::signal_policy_exception(
                        zx_types::ZX_EXCP_POLICY_CODE_HANDLE_LEAK,
                        0,
                    );
                    if result.is_ok() {
                        result = Err(err);
                    }
                }
            });
        } else {
            // Regular inputs are narrowed/sanitized from raw 64-bit register values before
            // reaching `sys_<name>`.
            call_args.push(quote!(SafeSyscallArgument::sanitize(#raw)));
        }
    }

    // Load all arguments under a single short-lived `&SyscallFrame` borrow that ends before
    // `#fn_name` runs, so a syscall may stage extra return values in the saved frame (including
    // via the thread's stack-top frame pointer) without aliasing a live reference.
    let loads = match (raw_idents.as_slice(), raw_exprs.as_slice()) {
        ([], []) => quote!(),
        ([raw], [expr]) => quote! {
            let #raw = {
                // SAFETY: Per the caller, `frame` is non-null, aligned, initialized, valid for
                // reads, and has no aliasing Rust references or concurrent accesses while loading
                // arguments. This borrow ends before calling the syscall implementation.
                let frame = unsafe { &*frame };
                #expr
            };
        },
        _ => quote! {
            let (#(#raw_idents),*) = {
                // SAFETY: Per the caller, `frame` is non-null, aligned, initialized, valid for
                // reads, and has no aliasing Rust references or concurrent accesses while loading
                // arguments. This borrow ends before calling the syscall implementation.
                let frame = unsafe { &*frame };
                (#(#raw_exprs),*)
            };
        },
    };

    // Avoid an unused-parameter warning on zero-argument syscalls, and emit the handle copy-out
    // path only when the syscall actually has output handles (skipping copy-out on error).
    let frame_param = if sig.inputs.is_empty() { quote!(_frame) } else { quote!(frame) };
    let call = if copy_outs.is_empty() {
        quote! { #fn_name(#(#call_args),*).into_raw_return() }
    } else {
        quote! {
            let mut result = #fn_name(#(#call_args),*);
            if result.is_err() {
                core::hint::cold_path();
                return result.into_raw_return();
            }
            #(#copy_outs)*
            result.into_raw_return()
        }
    };

    quote! {
        /// Kernel entry point of this syscall, called through
        /// `SYSCALL_ENTRIES` by the syscall dispatcher.
        ///
        /// # Safety
        ///
        /// The caller must ensure this is called only by `syscall_dispatch`, after
        /// `do_syscall_pre`, on the syscall path of the current user thread, with `frame`
        /// non-null, aligned for `SyscallFrame`, pointing to the thread's live, initialized
        /// syscall register frame, valid for reads and writes, with no aliasing Rust references or
        /// concurrent accesses (other than the syscall's own exclusive access while running, which
        /// must keep `frame` initialized and drop any borrow before returning), and `pc_offset`
        /// equal to the offset of the user program counter from the start of the vDSO code.
        // SAFETY: `entry_<base_name>` is uniquely named per syscall (enforced by the
        // `syscall_signatures::#base_name` type check and matching `#[cfg]` propagation) and
        // matches the Zither-generated `extern "C"` declaration in `kernel_wrappers.rs`.
        #[unsafe(no_mangle)]
        unsafe extern "C" fn #entry_name(
            #frame_param: *mut #syscalls::SyscallFrame,
            pc_offset: usize,
        ) -> u64 {
            #[allow(unused_imports)]
            use crate::syscalls_rs::safe_syscall_argument::SafeSyscallArgument;
            #[allow(unused_imports)]
            use #syscalls::SyscallReturn as _;
            if !crate::userabi::valid_syscall_pc::#base_name(pc_offset) {
                core::hint::cold_path();
                return #syscalls::invalid_syscall_pc(
                    crate::syscalls_rs::syscall_numbers::#syscall_num,
                    pc_offset,
                );
            }
            #loads
            #(#out_handles)*
            #call
        }
    }
}

/// Marks a Zircon kernel syscall implementation `sys_<name>`, verifies its signature against
/// `syscall_signatures::<name>` and generates its `entry_<name>` entry point for the syscall
/// dispatch table.
#[proc_macro_attribute]
pub fn syscall(attr: TokenStream, item: TokenStream) -> TokenStream {
    syscall_impl(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

#[cfg(test)]
mod tests {
    use super::{TokenStream2, syscall_impl};
    use quote::quote;
    use syn::{File, parse_quote};

    #[test]
    fn preserves_attributes_and_expands_valid_syscall() {
        let expanded = syscall_impl(
            quote!(),
            quote! {
                /// Syscall doc comment.
                #[cfg(target_arch = "x86_64")]
                #[cfg_attr(target_arch = "riscv64", allow(unused_mut))]
                #[cfg_attr(target_arch = "x86_64", cfg_attr(debug_assertions, inline))]
                #[cfg_attr(unix,)]
                #[cold]
                #[inline]
                #[allow(clippy::too_many_arguments)]
                pub fn sys_example_call(
                    mut options: u32,
                    #[allow(unused_variables)] extra: u64,
                    out: &mut HandleValue,
                ) -> Result<(), Status> {
                    options += 1;
                    *out = HandleValue::new(options);
                    Ok(())
                }
            },
        )
        .expect("valid #[syscall] item should expand");

        let actual: File = syn::parse2(expanded).expect("expanded tokens should parse as a file");
        let expected: File = parse_quote! {
            /// Syscall doc comment.
            #[cfg(target_arch = "x86_64")]
            #[cfg_attr(target_arch = "riscv64", allow(unused_mut))]
            #[cfg_attr(target_arch = "x86_64", cfg_attr(debug_assertions, inline))]
            #[cfg_attr(unix,)]
            #[cold]
            #[inline]
            #[allow(clippy::too_many_arguments)]
            pub fn sys_example_call(
                mut options: u32,
                #[allow(unused_variables)] extra: u64,
                out: &mut HandleValue,
            ) -> Result<(), Status> {
                options += 1;
                *out = HandleValue::new(options);
                Ok(())
            }

            #[cfg(target_arch = "x86_64")]
            const _: crate::syscalls_rs::syscall_signatures::example_call = sys_example_call;
        };
        assert_eq!(actual.items[..2], expected.items[..]);

        // The third item is the entry point, carrying the same `cfg`.
        assert_eq!(actual.items.len(), 3);
        let syn::Item::Fn(entry) = &actual.items[2] else { panic!("expected an entry fn") };
        assert_eq!(entry.sig.ident, "entry_example_call");
        let cfgs: Vec<syn::Attribute> =
            entry.attrs.iter().filter(|attr| attr.path().is_ident("cfg")).cloned().collect();
        let expected_cfgs: Vec<syn::Attribute> = vec![parse_quote!(#[cfg(target_arch = "x86_64")])];
        assert_eq!(cfgs, expected_cfgs);

        // The `&mut` parameter is treated as an output handle and copied out.
        let body = quote!(#entry).to_string();
        assert!(body.contains("* mut crate :: syscalls_rs :: syscalls :: SyscallFrame"), "{body}");
        assert!(body.contains("syscall_arg :: < 2usize >"), "{body}");
        assert!(body.contains("out_handle_2"), "{body}");
        assert!(body.contains("ZX_SYS_EXAMPLE_CALL"), "{body}");
        assert!(body.contains("valid_syscall_pc :: example_call"), "{body}");
        assert!(body.contains("ZX_EXCP_POLICY_CODE_HANDLE_LEAK"), "{body}");
    }

    #[test]
    fn expands_zero_arg_and_non_handle_syscalls() {
        let zero_arg = syscall_impl(quote!(), quote! { pub fn sys_zero() -> u64 { 0 } })
            .expect("zero-arg syscall should expand");
        let zero_file: File = syn::parse2(zero_arg).expect("expanded tokens should parse");
        let syn::Item::Fn(zero_entry) = &zero_file.items[2] else { panic!("expected entry fn") };
        assert_eq!(zero_entry.sig.ident, "entry_zero");
        let zero_str = quote!(#zero_entry).to_string();
        assert!(
            zero_str.contains("_frame : * mut crate :: syscalls_rs :: syscalls :: SyscallFrame"),
            "{zero_str}"
        );
        assert!(!zero_str.contains("& * frame"), "{zero_str}");
        assert!(!zero_str.contains("syscall_arg ::"), "{zero_str}");
        assert!(zero_str.contains("sys_zero () . into_raw_return ()"), "{zero_str}");
        assert!(!zero_str.contains("ZX_EXCP_POLICY_CODE_HANDLE_LEAK"), "{zero_str}");

        let one_arg = syscall_impl(quote!(), quote! { pub fn sys_one(a: u32) -> u64 { a.into() } })
            .expect("one-arg syscall should expand");
        let one_file: File = syn::parse2(one_arg).expect("expanded tokens should parse");
        let syn::Item::Fn(one_entry) = &one_file.items[2] else { panic!("expected entry fn") };
        let one_str = quote!(#one_entry).to_string();
        assert!(
            one_str.contains("frame : * mut crate :: syscalls_rs :: syscalls :: SyscallFrame"),
            "{one_str}"
        );
        assert!(
            one_str.contains(
                "let raw_0 = { let frame = unsafe { & * frame } ; \
                 crate :: syscalls_rs :: syscalls :: syscall_arg :: < 0usize > (frame) } ;"
            ),
            "{one_str}"
        );

        let no_handle = syscall_impl(
            quote!(),
            quote! { pub fn sys_two_args(a: u32, b: u64) -> Result<(), Status> { Ok(()) } },
        )
        .expect("non-handle syscall should expand");
        let no_handle_file: File = syn::parse2(no_handle).expect("expanded tokens should parse");
        let syn::Item::Fn(no_handle_entry) = &no_handle_file.items[2] else {
            panic!("expected entry fn");
        };
        let no_handle_str = quote!(#no_handle_entry).to_string();
        assert!(
            no_handle_str
                .contains("frame : * mut crate :: syscalls_rs :: syscalls :: SyscallFrame"),
            "{no_handle_str}"
        );
        assert!(
            no_handle_str.contains(
                "let (raw_0 , raw_1) = { let frame = unsafe { & * frame } ; \
                 (crate :: syscalls_rs :: syscalls :: syscall_arg :: < 0usize > (frame) , \
                 crate :: syscalls_rs :: syscalls :: syscall_arg :: < 1usize > (frame)) } ;"
            ),
            "{no_handle_str}"
        );
        assert!(!no_handle_str.contains("out_handle_"), "{no_handle_str}");
        assert!(!no_handle_str.contains("ZX_EXCP_POLICY_CODE_HANDLE_LEAK"), "{no_handle_str}");
        assert!(
            no_handle_str.contains(
                "sys_two_args (SafeSyscallArgument :: sanitize (raw_0) , \
                 SafeSyscallArgument :: sanitize (raw_1)) . into_raw_return ()"
            ),
            "{no_handle_str}"
        );
    }

    #[test]
    fn expands_multi_out_handle_and_eight_arg_syscall() {
        let expanded = syscall_impl(
            quote!(),
            quote! {
                pub fn sys_multi_out(
                    a0: u32,
                    out0: &mut HandleValue,
                    a2: u64,
                    a3: u64,
                    a4: u64,
                    a5: u64,
                    a6: u64,
                    out1: &mut HandleValue,
                ) -> Result<(), Status> {
                    Ok(())
                }
            },
        )
        .expect("8-arg multi-out-handle syscall should expand");
        let file: File = syn::parse2(expanded).expect("expanded tokens should parse");
        let syn::Item::Fn(entry) = &file.items[2] else { panic!("expected entry fn") };
        let body = quote!(#entry).to_string();
        assert!(body.contains("syscall_arg :: < 7usize > (frame)"), "{body}");
        assert!(body.contains("let mut out_handle_1 ="), "{body}");
        assert!(body.contains("let mut out_handle_7 ="), "{body}");
        assert!(body.contains("if result . is_err ()"), "{body}");
        // Both output handles are copied out in argument order, signaling HANDLE_LEAK per failure
        // and preserving the first error status.
        let copy1 = body.find("copy_to_user (& out_handle_1 . raw_value ())").expect("copy out1");
        let copy7 = body.find("copy_to_user (& out_handle_7 . raw_value ())").expect("copy out7");
        assert!(copy1 < copy7, "out handles must copy out in parameter order: {body}");
        assert_eq!(body.matches("ZX_EXCP_POLICY_CODE_HANDLE_LEAK").count(), 2, "{body}");
        assert_eq!(body.matches("if result . is_ok () { result = Err (err) ; }").count(), 2);
    }

    #[test]
    fn rejects_unexpected_attribute_arguments() {
        let err = syscall_impl(
            quote!(vdsocall),
            quote! {
                pub fn sys_foo() {}
            },
        )
        .expect_err("non-empty #[syscall(...)] arguments must be rejected");
        assert!(
            err.to_string().contains("unexpected token"),
            "expected `unexpected token`, got: {err}"
        );
    }

    #[test]
    fn rejects_inner_attributes_and_conditional_cfg_attr() {
        let cases = [
            (
                quote! {
                    pub fn sys_foo() {
                        #![cfg(target_arch = "x86_64")]
                    }
                },
                "#[syscall] functions cannot have inner attributes",
            ),
            (
                quote! {
                    pub fn sys_foo() {
                        #![allow(unused_variables)]
                    }
                },
                "#[syscall] functions cannot have inner attributes",
            ),
            (
                quote! {
                    #[cfg_attr(target_arch = "x86_64", cfg(foo))]
                    pub fn sys_foo() {}
                },
                "#[syscall] functions cannot use `cfg` inside `#[cfg_attr(...)]`",
            ),
            (
                quote! {
                    #[cfg_attr(target_arch = "x86_64", allow(unused_variables), cfg(foo))]
                    pub fn sys_foo() {}
                },
                "#[syscall] functions cannot use `cfg` inside `#[cfg_attr(...)]`",
            ),
            (
                quote! {
                    #[cfg_attr(a, cfg_attr(b, cfg(c)))]
                    pub fn sys_foo() {}
                },
                "#[syscall] functions cannot use `cfg` inside `#[cfg_attr(...)]`",
            ),
            (
                quote! {
                    #[cfg_attr(true, cfg(false))]
                    pub fn sys_foo() {}
                },
                "#[syscall] functions cannot use `cfg` inside `#[cfg_attr(...)]`",
            ),
            (
                quote! {
                    #[core::cfg_attr(a, core::cfg(b))]
                    pub fn sys_foo() {}
                },
                "#[syscall] functions cannot use `cfg` inside `#[cfg_attr(...)]`",
            ),
            (
                quote! {
                    #[cfg_attr(target_arch = "x86_64")]
                    pub fn sys_foo() {}
                },
                "expected `,` in `#[cfg_attr(predicate, ...)]`",
            ),
        ];

        for (item, expected_msg) in cases {
            let src = item.to_string();
            let err = syscall_impl(quote!(), item)
                .expect_err("unsupported attribute form must be rejected");
            assert!(
                err.to_string().contains(expected_msg),
                "expected `{expected_msg}` for `{src}`, got `{err}`",
            );
        }
    }

    #[test]
    fn rejects_invalid_signature_qualifiers_and_generics() {
        // Use string inputs so `rustfmt` cannot normalize `extern fn` or strip empty `<>`.
        let cases = [
            ("pub unsafe fn sys_foo() {}", "#[syscall] functions cannot be `unsafe`"),
            (
                "pub safe fn sys_foo() {}",
                "#[syscall] functions cannot have an explicit `safe` qualifier",
            ),
            (
                "pub safe extern \"C\" fn sys_foo() {}",
                "#[syscall] functions cannot have an explicit `safe` qualifier",
            ),
            ("pub const fn sys_foo() {}", "#[syscall] functions cannot be `const`"),
            ("pub async fn sys_foo() {}", "#[syscall] functions cannot be `async`"),
            (
                "pub extern \"C\" fn sys_foo() {}",
                "#[syscall] functions cannot specify an explicit ABI",
            ),
            ("pub extern fn sys_foo() {}", "#[syscall] functions cannot specify an explicit ABI"),
            ("pub fn sys_foo<T>() {}", "#[syscall] functions cannot be generic"),
            ("pub fn sys_foo<'a>(arg: &'a u32) {}", "#[syscall] functions cannot be generic"),
            ("pub fn sys_foo<const N: usize>() {}", "#[syscall] functions cannot be generic"),
            ("pub fn sys_foo<>() {}", "#[syscall] functions cannot be generic"),
            (
                "pub fn sys_foo() where (): Sized {}",
                "#[syscall] functions cannot have a `where` clause",
            ),
            ("pub fn sys_foo(arg: u32, ...) {}", "#[syscall] functions cannot be variadic"),
            ("pub fn sys_foo(...) {}", "#[syscall] functions cannot be variadic"),
        ];

        for (src, expected_msg) in cases {
            let item: TokenStream2 = src.parse().expect("valid token stream");
            let err = syscall_impl(quote!(), item)
                .expect_err("invalid #[syscall] signature must be rejected");
            assert!(
                err.to_string().contains(expected_msg),
                "expected `{expected_msg}` for `{src}`, got `{err}`",
            );
        }
    }

    #[test]
    fn rejects_invalid_names_and_parameter_forms() {
        let cases = [
            ("pub fn foo() {}", "#[syscall] function names must start with 'sys_' prefix"),
            (
                "pub fn sys_() {}",
                "#[syscall] function name after 'sys_' prefix must be a valid identifier",
            ),
            (
                "pub fn sys_0() {}",
                "#[syscall] function name after 'sys_' prefix must be a valid identifier",
            ),
            (
                "pub fn sys_type() {}",
                "#[syscall] function name after 'sys_' prefix must be a valid identifier",
            ),
            ("pub fn sys_foo(&self) {}", "#[syscall] functions cannot take `self`"),
            (
                "pub fn sys_foo((a, b): (u32, u32)) {}",
                "#[syscall] only supports identifier patterns for arguments",
            ),
            (
                "pub fn sys_foo(_: u32) {}",
                "#[syscall] only supports identifier patterns for arguments",
            ),
        ];

        for (src, expected_msg) in cases {
            let item: TokenStream2 = src.parse().expect("valid token stream");
            let err = syscall_impl(quote!(), item)
                .expect_err("invalid #[syscall] name or parameter must be rejected");
            assert!(
                err.to_string().contains(expected_msg),
                "expected `{expected_msg}` for `{src}`, got `{err}`",
            );
        }
    }
}
