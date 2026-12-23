// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Procedural macro crate backing `return_abi::in_regs`.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::ext::IdentExt as _;
use syn::parse::{Parse, ParseStream, Parser as _};
use syn::punctuated::Punctuated;
use syn::{
    AttrStyle, Attribute, FnArg, GenericParam, Ident, ItemFn, MacroDelimiter, Meta, Pat, PatIdent,
    PatType, Path, ReturnType, Safety, Signature, Token,
};

struct InRegsArgs {
    free: Option<Ident>,
}

impl Parse for InRegsArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut free = None;
        while !input.is_empty() {
            let ident: Ident = input.parse()?;
            if ident == "free" {
                if free.is_some() {
                    return Err(syn::Error::new_spanned(ident, "duplicate `free` option"));
                }
                free = Some(ident);
            } else {
                return Err(syn::Error::new_spanned(ident, "expected `free`"));
            }
            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(Self { free })
    }
}

fn is_cfg_or_cfg_attr(attr: &Attribute) -> bool {
    attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr")
}

fn is_inline_never(attr: &Attribute) -> bool {
    matches!(
        &attr.meta,
        Meta::List(list) if matches!(list.delimiter, MacroDelimiter::Paren(_))
    ) && attr.parse_args::<Ident>().is_ok_and(|ident| ident == "never")
}

fn is_test_attr(path: &Path) -> bool {
    if path.is_ident("test")
        || path.is_ident("bench")
        || path.is_ident("should_panic")
        || path.is_ident("ignore")
    {
        return true;
    }
    path.segments.last().is_some_and(|seg| seg.ident == "test" || seg.ident == "bench")
}

fn is_export_or_naked_ident(path: &Path) -> bool {
    path.is_ident("no_mangle")
        || path.is_ident("export_name")
        || path.is_ident("linkage")
        || path.is_ident("naked")
        || path.is_ident("rustc_std_internal_symbol")
        || path.is_ident("used")
}

fn is_shim_only_codegen_attr(path: &Path) -> bool {
    path.is_ident("cold")
        || path.is_ident("optimize")
        || path.is_ident("target_feature")
        || path.is_ident("instruction_set")
        || path.is_ident("patchable_function_entry")
        || path.is_ident("link_section")
}

fn is_clippy_too_many_arguments(path: &Path) -> bool {
    path.leading_colon.is_none()
        && path.segments.len() == 2
        && path.segments[0].ident == "clippy"
        && path.segments[1].ident == "too_many_arguments"
}

fn is_facade_expect_lint(path: &Path) -> bool {
    if path.leading_colon.is_some() {
        return false;
    }
    match path.segments.len() {
        1 => matches!(
            path.segments[0].ident.to_string().as_str(),
            "dead_code"
                | "missing_docs"
                | "non_snake_case"
                | "unreachable_pub"
                | "private_interfaces"
                | "private_bounds"
                | "unnameable_types"
                | "improper_ctypes"
                | "improper_ctypes_definitions"
                | "exported_private_dependencies"
                | "single_use_lifetimes"
                | "mismatched_lifetime_syntaxes"
        ),
        2 => {
            let tool = path.segments[0].ident.to_string();
            let lint = path.segments[1].ident.to_string();
            match tool.as_str() {
                "rustdoc" => true,
                "clippy" => matches!(
                    lint.as_str(),
                    "too_many_arguments"
                        | "type_complexity"
                        | "missing_errors_doc"
                        | "missing_panics_doc"
                        | "missing_safety_doc"
                        | "doc_markdown"
                        | "doc_lazy_continuation"
                        | "needless_lifetimes"
                        | "extra_unused_lifetimes"
                        | "extra_unused_type_parameters"
                        | "new_ret_no_self"
                        | "should_implement_trait"
                        | "wrong_self_convention"
                        | "must_use_candidate"
                        | "return_self_not_must_use"
                        | "missing_const_for_fn"
                        | "ptr_arg"
                        | "fn_params_excessive_bools"
                        | "result_large_err"
                ),
                _ => false,
            }
        }
        _ => false,
    }
}

fn parse_single_outer_attr(tokens: TokenStream2) -> syn::Result<Attribute> {
    let mut attrs = Attribute::parse_outer.parse2(tokens)?;
    debug_assert_eq!(attrs.len(), 1);
    attrs
        .pop()
        .ok_or_else(|| syn::Error::new(proc_macro2::Span::call_site(), "expected outer attribute"))
}

fn route_expect_attr(
    attr: &Attribute,
    facade_attrs: &mut Vec<Attribute>,
    shim_attrs: &mut Vec<Attribute>,
    body_attrs: &mut Vec<Attribute>,
) -> syn::Result<()> {
    let Ok(items) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
        body_attrs.push(attr.clone());
        return Ok(());
    };

    let mut facade_lints = Vec::new();
    let mut body_lints = Vec::new();
    let mut reason: Option<Meta> = None;

    for meta in items {
        match meta {
            Meta::Path(path) => {
                if is_facade_expect_lint(&path) {
                    facade_lints.push(path);
                } else {
                    body_lints.push(path);
                }
            }
            Meta::NameValue(ref nv) if nv.path.is_ident("reason") && reason.is_none() => {
                reason = Some(meta);
            }
            _ => {
                body_attrs.push(attr.clone());
                return Ok(());
            }
        }
    }

    if facade_lints.is_empty() {
        body_attrs.push(attr.clone());
        return Ok(());
    }

    // Suppress the same item/signature lints on the generated private helpers so they do not
    // re-emit warnings while the expectation itself is checked on the facade.
    let helper_allows: Vec<&Path> =
        facade_lints.iter().filter(|p| !is_clippy_too_many_arguments(p)).collect();
    if !helper_allows.is_empty() {
        let allow_attr = parse_single_outer_attr(quote!(#[allow(#(#helper_allows),*)]))?;
        shim_attrs.push(allow_attr.clone());
        body_attrs.push(allow_attr);
    }

    if body_lints.is_empty() {
        facade_attrs.push(attr.clone());
    } else {
        let facade_expect = match &reason {
            Some(reason) => {
                parse_single_outer_attr(quote!(#[expect(#(#facade_lints),*, #reason)]))?
            }
            None => parse_single_outer_attr(quote!(#[expect(#(#facade_lints),*)]))?,
        };
        let body_expect = match &reason {
            Some(reason) => parse_single_outer_attr(quote!(#[expect(#(#body_lints),*, #reason)]))?,
            None => parse_single_outer_attr(quote!(#[expect(#(#body_lints),*)]))?,
        };
        facade_attrs.push(facade_expect);
        body_attrs.push(body_expect);
    }
    Ok(())
}

fn in_regs_impl(attr: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    let args: InRegsArgs = syn::parse2(attr)?;
    let fn_item: ItemFn = syn::parse2(item)?;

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
        output,
    } = &fn_item.sig;

    if let Some(tok) = constness {
        return Err(syn::Error::new_spanned(tok, "#[in_regs] functions cannot be `const`"));
    }
    if let Some(tok) = asyncness {
        return Err(syn::Error::new_spanned(tok, "#[in_regs] functions cannot be `async`"));
    }
    if let Safety::Unsafe(tok) = safety {
        return Err(syn::Error::new_spanned(tok, "#[in_regs] functions cannot be `unsafe`"));
    }
    if let Some(tok) = abi {
        return Err(syn::Error::new_spanned(
            tok,
            "#[in_regs] functions cannot specify an explicit ABI",
        ));
    }
    if let Some(tok) = variadic {
        return Err(syn::Error::new_spanned(tok, "#[in_regs] functions cannot be variadic"));
    }
    let ReturnType::Type(_, ret_ty) = output else {
        return Err(syn::Error::new_spanned(
            fn_name,
            "#[in_regs] functions must have an explicit return type",
        ));
    };

    let mut facade_attrs = Vec::new();
    let mut shim_attrs = Vec::new();
    let mut body_attrs = Vec::new();
    for attr in &fn_item.attrs {
        if matches!(attr.style, AttrStyle::Inner(_)) {
            return Err(syn::Error::new_spanned(
                attr,
                "#[in_regs] functions cannot have inner attributes",
            ));
        }
        let path = attr.path();
        if path.is_ident("inline") {
            if is_inline_never(attr) {
                shim_attrs.push(attr.clone());
                continue;
            }
            return Err(syn::Error::new_spanned(
                attr,
                "#[in_regs] only supports `#[inline(never)]` (forwarded to the shim)",
            ));
        }
        if path.is_ident("unsafe") {
            let inner: Meta = attr.parse_args().map_err(|_| {
                syn::Error::new_spanned(
                    attr,
                    "#[in_regs] cannot be combined with this `#[unsafe(...)]` attribute",
                )
            })?;
            let inner_path = inner.path();
            if is_export_or_naked_ident(inner_path) {
                return Err(syn::Error::new_spanned(
                    attr,
                    "#[in_regs] cannot be combined with symbol-export or naked attributes",
                ));
            }
            if inner_path.is_ident("link_section") {
                shim_attrs.push(attr.clone());
                continue;
            }
            return Err(syn::Error::new_spanned(
                attr,
                "#[in_regs] cannot be combined with unrecognized `#[unsafe(...)]` attributes",
            ));
        }
        if is_export_or_naked_ident(path) {
            return Err(syn::Error::new_spanned(
                attr,
                "#[in_regs] cannot be combined with symbol-export or naked attributes",
            ));
        }
        if is_test_attr(path) {
            return Err(syn::Error::new_spanned(
                attr,
                "#[in_regs] cannot be combined with test attributes",
            ));
        }
        if path.is_ident("doc") || path.is_ident("must_use") || path.is_ident("deprecated") {
            facade_attrs.push(attr.clone());
        } else if path.is_ident("cfg")
            || path.is_ident("cfg_attr")
            || path.is_ident("track_caller")
            || path.is_ident("allow")
            || path.is_ident("warn")
            || path.is_ident("deny")
            || path.is_ident("forbid")
        {
            facade_attrs.push(attr.clone());
            shim_attrs.push(attr.clone());
            body_attrs.push(attr.clone());
        } else if path.is_ident("expect") {
            route_expect_attr(attr, &mut facade_attrs, &mut shim_attrs, &mut body_attrs)?;
        } else if is_shim_only_codegen_attr(path) {
            shim_attrs.push(attr.clone());
        } else {
            shim_attrs.push(attr.clone());
            body_attrs.push(attr.clone());
        }
    }

    let mut fwd_inputs = Vec::with_capacity(inputs.len());
    let mut call_args = Vec::with_capacity(inputs.len());
    for (idx, arg) in inputs.iter().enumerate() {
        match arg {
            FnArg::Receiver(receiver) => {
                if let Some(free_tok) = &args.free {
                    return Err(syn::Error::new_spanned(
                        free_tok,
                        "#[in_regs(free)] cannot be used on methods taking `self`",
                    ));
                }
                let mut fwd_receiver = receiver.clone();
                fwd_receiver.mutability = None;
                fwd_receiver.attrs.retain(is_cfg_or_cfg_attr);
                let receiver_attrs = fwd_receiver.attrs.clone();
                fwd_inputs.push(FnArg::Receiver(fwd_receiver));
                call_args.push(quote!(#(#receiver_attrs)* self));
            }
            FnArg::Typed(pat_type) => {
                let fwd_ident = match &*pat_type.pat {
                    Pat::Ident(PatIdent { ident, .. }) => ident.clone(),
                    other => Ident::new(
                        &format!("__in_regs_arg_{idx}"),
                        syn::spanned::Spanned::span(other),
                    ),
                };
                let fwd_attrs: Vec<Attribute> =
                    pat_type.attrs.iter().filter(|a| is_cfg_or_cfg_attr(a)).cloned().collect();
                let fwd_pat = Pat::Ident(PatIdent {
                    attrs: Vec::new(),
                    by_ref: None,
                    mutability: None,
                    ident: fwd_ident.clone(),
                    subpat: None,
                });
                call_args.push(quote!(#(#fwd_attrs)* #fwd_ident));
                fwd_inputs.push(FnArg::Typed(PatType {
                    attrs: fwd_attrs,
                    pat: Box::new(fwd_pat),
                    colon_token: pat_type.colon_token,
                    ty: pat_type.ty.clone(),
                }));
            }
        }
    }

    let raw_name = fn_name.unraw();
    let shim_ident = Ident::new(&format!("__{raw_name}_in_regs"), fn_name.span());
    let body_ident = Ident::new(&format!("__{raw_name}_in_regs_body"), fn_name.span());

    let turbofish_args: Vec<&Ident> = generics
        .params
        .iter()
        .filter_map(|param| match param {
            GenericParam::Lifetime(_) => None,
            GenericParam::Type(ty) => Some(&ty.ident),
            GenericParam::Const(c) => Some(&c.ident),
        })
        .collect();
    let turbofish =
        if turbofish_args.is_empty() { quote!() } else { quote!(::<#(#turbofish_args),*>) };

    let (shim_call, body_call) = if args.free.is_some() {
        (
            quote!(#shim_ident #turbofish (#(#call_args),*)),
            quote!(#body_ident #turbofish (#(#call_args),*)),
        )
    } else {
        (
            quote!(Self::#shim_ident #turbofish (#(#call_args),*)),
            quote!(Self::#body_ident #turbofish (#(#call_args),*)),
        )
    };

    let vis = &fn_item.vis;
    let body_inputs: Vec<&FnArg> = inputs.iter().collect();
    let where_clause = &generics.where_clause;
    let body = &fn_item.block;

    Ok(quote! {
        #(#facade_attrs)*
        #[inline(always)]
        #vis fn #fn_name #generics (#(#fwd_inputs),*) -> #ret_ty #where_clause {
            <::return_abi::InRegs<#ret_ty>>::into_inner(#shim_call)
        }

        #(#shim_attrs)*
        #[doc(hidden)]
        #[allow(clippy::too_many_arguments)]
        fn #shim_ident #generics (#(#fwd_inputs),*) -> ::return_abi::InRegs<#ret_ty> #where_clause {
            <::return_abi::InRegs<#ret_ty>>::new(#body_call)
        }

        #(#body_attrs)*
        #[doc(hidden)]
        #[inline(always)]
        #[allow(clippy::too_many_arguments)]
        fn #body_ident #generics (#(#body_inputs),*) -> #ret_ty #where_clause #body
    })
}

/// Wraps a function in an `#[inline(always)]` facade delegating to a private shim that returns its
/// value through `return_abi::InRegs` and forwards to an `#[inline(always)]` body helper.
///
/// The private shim has no forced inlining by default so the compiler may inline or outline it as
/// appropriate. Attach `#[inline(never)]` to force outlining on the shim; other `#[inline]` forms
/// are rejected.
///
/// By default the attribute targets inherent methods inside an `impl` block (dispatching via
/// `Self::`). Pass `free` for non-method functions.
///
/// # Attribute routing
///
/// - `#[inline(never)]` and single-target codegen attributes (`#[cold]`, `#[optimize(...)]`,
///   `#[target_feature(...)]`, `#[instruction_set(...)]`, `#[patchable_function_entry(...)]`,
///   `#[link_section = ...]` / `#[unsafe(link_section = ...)]`) are forwarded only to the shim.
/// - `#[doc]`, `#[must_use]`, and `#[deprecated]` are placed only on the facade.
/// - `#[cfg]`, `#[cfg_attr]`, `#[track_caller]`, `#[allow]`, `#[warn]`, `#[deny]`, and `#[forbid]`
///   are placed on all three generated functions.
/// - `#[expect(...)]` routes known item, signature, and `rustdoc::*` lints to the facade (with
///   matching `#[allow(...)]` on the private helpers) and other lints to the body helper. Unlisted
///   custom item/signature lints in `#[expect(...)]` are routed to the body helper; use `#[allow]`
///   if an unlisted signature lint triggers on the facade.
/// - Symbol-export (`#[no_mangle]`, `#[export_name]`, `#[linkage]`, and `#[unsafe(...)]` forms),
///   `#[naked]` / `#[unsafe(naked)]`, `#[used]`, and test attributes (`#[test]`, `#[bench]`,
///   `#[should_panic]`, `#[ignore]`) are rejected.
///
/// # Options
///
/// - `free`: emit unqualified helper calls instead of `Self::...`.
#[proc_macro_attribute]
pub fn in_regs(attr: TokenStream, item: TokenStream) -> TokenStream {
    in_regs_impl(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

#[cfg(test)]
mod tests {
    use super::{TokenStream2, in_regs_impl};
    use quote::quote;
    use syn::ImplItem;

    #[test]
    fn expands_associated_method_with_mut_and_wildcard() {
        let expanded = in_regs_impl(
            quote!(),
            quote! {
                /// Creates a value.
                #[cfg(test)]
                pub fn create(
                    mut options: u64,
                    _: u32,
                    (a, b): (u32, u32),
                ) -> Result<(usize, u32), i32> {
                    options += u64::from(a + b);
                    Ok((options as usize, 1))
                }
            },
        )
        .expect("expansion succeeds");
        let parsed: syn::ItemImpl =
            syn::parse2(quote!(impl Foo { #expanded })).expect("valid impl");
        assert_eq!(parsed.items.len(), 3);
        let ImplItem::Fn(facade) = &parsed.items[0] else { panic!("expected fn") };
        assert_eq!(facade.sig.ident, "create");
        let ImplItem::Fn(shim) = &parsed.items[1] else { panic!("expected fn") };
        assert_eq!(shim.sig.ident, "__create_in_regs");
        let ImplItem::Fn(body) = &parsed.items[2] else { panic!("expected fn") };
        assert_eq!(body.sig.ident, "__create_in_regs_body");
    }

    #[test]
    fn expands_free() {
        let expanded = in_regs_impl(
            quote!(free,),
            quote! {
                pub fn build(x: u32) -> Result<u32, i32> {
                    Ok(x)
                }
            },
        )
        .expect("expansion succeeds");
        let file: syn::File = syn::parse2(expanded.clone()).expect("valid file");
        assert_eq!(file.items.len(), 3);
        let text = expanded.to_string();
        assert!(text.contains("return_abi :: InRegs"));
        assert!(!text.contains("Self ::"));
    }

    #[test]
    fn preserves_mut_ref_receiver_and_strips_mut_owned_receiver() {
        let mut_ref = in_regs_impl(
            quote!(),
            quote!(
                fn foo(&mut self) -> u32 {
                    1
                }
            ),
        )
        .expect("mut ref succeeds");
        assert!(mut_ref.to_string().contains("& mut self"));

        let mut_val = in_regs_impl(
            quote!(),
            quote!(
                fn foo(mut self) -> u32 {
                    1
                }
            ),
        )
        .expect("mut self succeeds");
        let parsed: syn::ItemImpl = syn::parse2(quote!(impl Foo { #mut_val })).expect("valid impl");
        let ImplItem::Fn(facade) = &parsed.items[0] else { panic!("expected fn") };
        assert!(!quote!(#facade).to_string().contains("mut self"));
        let ImplItem::Fn(body) = &parsed.items[2] else { panic!("expected fn") };
        assert!(quote!(#body).to_string().contains("mut self"));
    }

    #[test]
    fn routes_inline_never_cold_track_caller_and_expect() {
        let expanded = in_regs_impl(
            quote!(),
            quote! {
                #[inline(never)]
                #[cold]
                #[unsafe(link_section = ".text.cold")]
                #[track_caller]
                #[expect(clippy::too_many_arguments, dead_code, unused_variables, reason = "test")]
                pub fn traced(x: u32) -> Result<Option<u32>, i32> {
                    let y = 1;
                    Ok(Some(x))
                }
            },
        )
        .expect("expansion succeeds");
        let parsed: syn::ItemImpl =
            syn::parse2(quote!(impl Foo { #expanded })).expect("valid impl");
        assert_eq!(parsed.items.len(), 3);
        let ImplItem::Fn(facade) = &parsed.items[0] else { panic!("expected fn") };
        let ImplItem::Fn(shim) = &parsed.items[1] else { panic!("expected fn") };
        let ImplItem::Fn(body) = &parsed.items[2] else { panic!("expected fn") };

        let has_attr =
            |attrs: &[syn::Attribute], name: &str| attrs.iter().any(|a| a.path().is_ident(name));
        let attrs_text = |attrs: &[syn::Attribute]| quote!(#(#attrs)*).to_string();

        // `#[inline(never)]`, `#[cold]`, and `#[unsafe(link_section = ...)]` go only to shim.
        assert!(!attrs_text(&facade.attrs).contains("inline (never)"));
        assert!(attrs_text(&shim.attrs).contains("inline (never)"));
        assert!(!attrs_text(&body.attrs).contains("inline (never)"));
        assert!(!has_attr(&facade.attrs, "cold"));
        assert!(has_attr(&shim.attrs, "cold"));
        assert!(!has_attr(&body.attrs, "cold"));
        assert!(!attrs_text(&facade.attrs).contains("link_section"));
        assert!(attrs_text(&shim.attrs).contains("link_section"));
        assert!(!attrs_text(&body.attrs).contains("link_section"));

        // `#[track_caller]` goes to all three.
        assert!(has_attr(&facade.attrs, "track_caller"));
        assert!(has_attr(&shim.attrs, "track_caller"));
        assert!(has_attr(&body.attrs, "track_caller"));

        // `#[expect(...)]` splits item/signature lints to facade (+ allow on helpers) and body
        // lints to body, preserving `reason`.
        let facade_text = attrs_text(&facade.attrs);
        let shim_text = attrs_text(&shim.attrs);
        let body_text = attrs_text(&body.attrs);
        assert!(
            facade_text
                .contains("expect (clippy :: too_many_arguments , dead_code , reason = \"test\")")
        );
        assert!(!facade_text.contains("unused_variables"));
        assert!(shim_text.contains("allow (dead_code)"));
        assert!(!shim_text.contains("expect ("));
        assert!(body_text.contains("allow (dead_code)"));
        assert!(body_text.contains("expect (unused_variables , reason = \"test\")"));
        assert!(!body_text.contains("expect (clippy"));
    }

    #[test]
    fn forwards_param_cfg_attrs_and_generic_turbofish() {
        let expanded = in_regs_impl(
            quote!(),
            quote! {
                pub fn generic<'a, T, const N: usize>(
                    #[cfg(feature = "recv")] &self,
                    #[cfg(any())] disabled: u32,
                    active: &'a T,
                ) -> Result<Option<usize>, i32>
                where
                    T: Sized,
                {
                    let _ = active;
                    Ok(Some(N))
                }
            },
        )
        .expect("expansion succeeds");
        let parsed: syn::ItemImpl =
            syn::parse2(quote!(impl Foo { #expanded })).expect("valid impl");
        let ImplItem::Fn(facade) = &parsed.items[0] else { panic!("expected fn") };
        let ImplItem::Fn(shim) = &parsed.items[1] else { panic!("expected fn") };

        let facade_body = quote!(#facade).to_string();
        let shim_body = quote!(#shim).to_string();
        assert!(facade_body.contains("Self :: __generic_in_regs :: < T , N >"));
        assert!(shim_body.contains("Self :: __generic_in_regs_body :: < T , N >"));
        assert!(facade_body.contains("# [cfg (feature = \"recv\")] self"));
        assert!(facade_body.contains("# [cfg (any ())] disabled"));
        assert!(shim_body.contains("# [cfg (feature = \"recv\")] self"));
        assert!(shim_body.contains("# [cfg (any ())] disabled"));

        // Lifetime-only generics should not emit turbofish.
        let lifetime_only = in_regs_impl(
            quote!(free),
            quote!(
                fn borrow<'a>(x: &'a u32) -> &'a u32 {
                    x
                }
            ),
        )
        .expect("lifetime-only succeeds");
        assert!(!lifetime_only.to_string().contains(":: <"));
    }

    #[test]
    fn rejects_invalid_inputs() {
        let cases = [
            (quote!(unknown), "fn f() -> u32 { 0 }", "expected `free`"),
            (quote!(free, free), "fn f() -> u32 { 0 }", "duplicate `free` option"),
            (quote!(free), "fn f(&self) -> u32 { 0 }", "cannot be used on methods taking `self`"),
            (quote!(), "const fn f() -> u32 { 0 }", "cannot be `const`"),
            (quote!(), "async fn f() -> u32 { 0 }", "cannot be `async`"),
            (quote!(), "unsafe fn f() -> u32 { 0 }", "cannot be `unsafe`"),
            (quote!(), "safe fn f() -> u32 { 0 }", "expected `fn`"),
            (quote!(), "extern \"C\" fn f() -> u32 { 0 }", "explicit ABI"),
            (quote!(), "fn f(x: u32, ...) -> u32 { x }", "cannot be variadic"),
            (quote!(), "fn f() {}", "explicit return type"),
            (quote!(), "#[inline] fn f() -> u32 { 0 }", "only supports `#[inline(never)]`"),
            (quote!(), "#[inline(always)] fn f() -> u32 { 0 }", "only supports `#[inline(never)]`"),
            (
                quote!(),
                "#[inline(never, always)] fn f() -> u32 { 0 }",
                "only supports `#[inline(never)]`",
            ),
            (quote!(), "#[no_mangle] fn f() -> u32 { 0 }", "symbol-export or naked"),
            (quote!(), "#[unsafe(no_mangle)] fn f() -> u32 { 0 }", "symbol-export or naked"),
            (quote!(), "#[export_name = \"foo\"] fn f() -> u32 { 0 }", "symbol-export or naked"),
            (
                quote!(),
                "#[unsafe(export_name = \"foo\")] fn f() -> u32 { 0 }",
                "symbol-export or naked",
            ),
            (quote!(), "#[unsafe(naked)] fn f() -> u32 { 0 }", "symbol-export or naked"),
            (quote!(), "#[test] fn f() -> u32 { 0 }", "test attributes"),
            (quote!(), "#[fuchsia::test] fn f() -> u32 { 0 }", "test attributes"),
            (quote!(), "#[bench] fn f() -> u32 { 0 }", "test attributes"),
            (quote!(), "#[should_panic] fn f() -> u32 { 0 }", "test attributes"),
            (quote!(), "#[ignore] fn f() -> u32 { 0 }", "test attributes"),
            (quote!(), "fn f() -> u32 { #![allow(dead_code)] 0 }", "inner attributes"),
        ];
        for (attr, src, expected) in cases {
            let item: TokenStream2 = src.parse().expect("valid tokens");
            let err = in_regs_impl(attr, item).expect_err("expected error");
            assert!(
                err.to_string().contains(expected),
                "expected `{expected}` for `{src}`, got `{err}`",
            );
        }
    }
}
