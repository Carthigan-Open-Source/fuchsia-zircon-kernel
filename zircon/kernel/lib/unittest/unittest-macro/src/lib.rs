// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{ToTokens, quote};
use syn::parse::{Parse, ParseStream};
use syn::{
    Attribute, Block, Error, Expr, Ident, Item, ItemFn, ItemMod, Lit, LitStr, Meta, ReturnType,
    Type, parse_macro_input,
};

const SECTION_NAME: &str = ".data.rel.ro.unittest_testcases";

struct TestSuiteArgs {
    name: Option<String>,
}

impl Parse for TestSuiteArgs {
    fn parse(input: ParseStream<'_>) -> Result<Self, Error> {
        if input.is_empty() {
            return Ok(TestSuiteArgs { name: None });
        }

        let ident: Ident = input.parse()?;
        if ident != "name" {
            return Err(Error::new(ident.span(), "expected 'name'"));
        }

        input.parse::<syn::Token![=]>()?;
        let lit: LitStr = input.parse()?;

        Ok(TestSuiteArgs { name: Some(lit.value()) })
    }
}

#[proc_macro_attribute]
pub fn suite(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as TestSuiteArgs);
    let mut suite = parse_macro_input!(item as TestSuite);
    suite.custom_name = args.name;
    quote!(#suite).into()
}

// Renders a function body that tracks assertion failures: soft assertions
// clear `all_ok`, hard ones return early, and the result is whether every
// assertion passed.
fn render_body(block: &Block) -> TokenStream2 {
    let all_ok = Ident::new("all_ok", Span::mixed_site());
    let record_failure = Ident::new("record_failure", Span::mixed_site());
    // Declarative macros can't reference variables not defined in their
    // scope, but they can reference other macros, so we introduce
    // record_failure!() for use in the assert/expect macros.
    quote! {
        #[allow(unused_mut)]
        let mut #all_ok = true;

        #[allow(unused_macros)]
        macro_rules! #record_failure {
            () => {
                #[allow(unused_assignments)]
                {
                    #all_ok = false;
                }
            };
        }

        #block
        #all_ok
    }
}

// Whether `output` is exactly `-> bool`.
fn returns_bool(output: &ReturnType) -> bool {
    match output {
        ReturnType::Type(_, ty) => {
            matches!(&**ty, Type::Path(path) if path.qself.is_none() && path.path.is_ident("bool"))
        }
        ReturnType::Default => false,
    }
}

fn expand_test_helper(attr: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    if !attr.is_empty() {
        return Err(Error::new_spanned(attr, "#[test_helper] takes no arguments"));
    }
    let mut item_fn: ItemFn = syn::parse2(item)?;
    if let Some(asyncness) = &item_fn.sig.asyncness {
        return Err(Error::new_spanned(
            asyncness,
            "a test helper cannot be `async`: its status would be dropped with the future",
        ));
    }
    if let Some(abi) = &item_fn.sig.abi {
        if !abi.name.as_ref().is_some_and(|name| name.value() == "Rust") {
            return Err(Error::new_spanned(abi, "a test helper must use the Rust ABI"));
        }
    }
    if !returns_bool(&item_fn.sig.output) {
        return Err(Error::new_spanned(
            &item_fn.sig,
            "a test helper must declare `-> bool`, which is whether its assertions passed",
        ));
    }
    if let Some(attr) = item_fn.attrs.iter().find(|attr| attr.path().is_ident("must_use")) {
        return Err(Error::new_spanned(
            attr,
            "#[test_helper] already adds #[must_use]; remove this attribute",
        ));
    }
    let body = render_body(&item_fn.block);
    item_fn.block = syn::parse_quote!({ #body });
    item_fn.attrs.push(syn::parse_quote!(
        #[must_use = "a test helper returns its pass status; use expect_true! or assert_true!"]
    ));
    Ok(quote!(#item_fn))
}

#[proc_macro_attribute]
pub fn test_helper(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_test_helper(attr.into(), item.into()).unwrap_or_else(Error::into_compile_error).into()
}

// Represents a test function, as defined within a #[suite]-annotated
// module.
struct TestCase {
    // The name of the test.
    ident: Ident,
    // A brief description of the test.
    docstring: String,
    // The test function's body.
    block: Block,
    // Whether the test is ignored.
    ignored: bool,
    // The test function's remaining attributes, forwarded to the generated
    // function.
    attrs: Vec<Attribute>,
}

impl TestCase {
    fn from_item_fn(item_fn: ItemFn) -> Result<Self, Error> {
        if !item_fn.sig.generics.params.is_empty() {
            return Err(Error::new_spanned(
                &item_fn.sig.generics,
                "a test function cannot be generic",
            ));
        }

        if !item_fn.sig.inputs.is_empty() {
            return Err(Error::new_spanned(
                &item_fn.sig.inputs,
                "a test function must take no arguments",
            ));
        }

        match &item_fn.sig.output {
            ReturnType::Default => {}
            ReturnType::Type(_, ty) => {
                let unit_type = if let Type::Tuple(type_tuple) = &**ty {
                    type_tuple.elems.is_empty()
                } else {
                    false
                };
                if !unit_type {
                    return Err(Error::new_spanned(ty, "a test function must return ()"));
                }
            }
        }

        if let Some(attr) = item_fn.attrs.iter().find(|attr| attr.path().is_ident("test_helper")) {
            return Err(Error::new_spanned(
                attr,
                "#[test_helper] cannot be applied to a #[test] function; use it on a helper",
            ));
        }

        let docstring =
            get_single_line_docstring(&item_fn.sig.ident, &item_fn.attrs, "test function")?;

        let ignored = item_fn.attrs.iter().any(|attr| attr.path().is_ident("ignore"));

        let attrs = item_fn
            .attrs
            .into_iter()
            .filter(|attr| {
                matches!(attr.style, syn::AttrStyle::Outer)
                    && !attr.path().is_ident("doc")
                    && !attr.path().is_ident("ignore")
            })
            .collect();

        Ok(Self { ident: item_fn.sig.ident, docstring, block: *item_fn.block, ignored, attrs })
    }
}

impl ToTokens for TestCase {
    fn to_tokens(&self, tokens: &mut TokenStream2) {
        let ident = &self.ident;
        let block = &self.block;
        let attrs = &self.attrs;
        let doc_comment = format!(" {}", self.docstring);
        let maybe_allow_dead_code = if self.ignored {
            quote! { #[allow(dead_code)] }
        } else {
            quote! {}
        };

        let body = render_body(block);
        tokens.extend(quote! {
            #[doc = #doc_comment]
            #maybe_allow_dead_code
            #( #attrs )*
            pub extern "C" fn #ident() -> bool {
                #body
            }
        });
    }
}

struct TestSuite {
    ident: Ident,
    docstring: String,
    custom_name: Option<String>,
    non_test_items: Vec<Item>,
    cases: Vec<TestCase>,
}

impl Parse for TestSuite {
    fn parse(input: ParseStream<'_>) -> Result<Self, Error> {
        let input_mod: ItemMod = input.parse()?;
        let mod_ident = &input_mod.ident;

        let docstring =
            get_single_line_docstring(mod_ident, &input_mod.attrs, "test suite module")?;

        let content = input_mod.content.map(|(_, items)| items).unwrap_or(Vec::new());
        let mut cases = Vec::new();
        let mut non_test_items = Vec::new();
        for mut item in content {
            if let Item::Fn(item_fn) = &mut item {
                let test_attr_idx =
                    item_fn.attrs.iter().position(|attr| attr.path().is_ident("test"));
                if let Some(idx) = test_attr_idx {
                    item_fn.attrs.remove(idx);
                    cases.push(TestCase::from_item_fn(item_fn.clone())?);
                    continue;
                }
            }
            non_test_items.push(item);
        }

        if cases.is_empty() {
            return Err(Error::new_spanned(
                mod_ident,
                "a test suite module must contain at least one test function",
            ));
        }

        Ok(Self { ident: mod_ident.clone(), docstring, custom_name: None, non_test_items, cases })
    }
}

impl ToTokens for TestSuite {
    fn to_tokens(&self, tokens: &mut TokenStream2) {
        let mod_ident = &self.ident;
        let suite_name = match &self.custom_name {
            Some(name) => name.clone(),
            None => mod_ident.to_string(),
        };
        let suite_name_c_str = format!("{suite_name}\0");
        let suite_desc_c_str = format!("{}\0", self.docstring);
        let doc_comment = format!(" {}", self.docstring);

        let non_test_items = &self.non_test_items;
        let cases = &self.cases;
        let enabled_cases: Vec<&TestCase> = cases.iter().filter(|c| !c.ignored).collect();
        let reg_entries = enabled_cases.iter().map(|case| {
            let ident = &case.ident;
            let case_name_c_str = format!("{ident}\0");
            quote! {
                ::unittest::TestCaseRegistration {
                    name: #case_name_c_str.as_ptr() as *const core::ffi::c_char,
                    fn_: #ident,
                }
            }
        });

        let enabled_test_count = enabled_cases.len();
        tokens.extend(quote! {
            #[doc = #doc_comment]
            pub mod #mod_ident {
                #[cfg(not(ktest))]
                compile_error!("#[suite] may only be used in a cfg(ktest) context");

                use super::*;

                #( #non_test_items )*

                #( #cases )*

                const _: () = {
                    static TESTS: [::unittest::TestCaseRegistration; #enabled_test_count] = [
                        #( #reg_entries ),*
                    ];

                    #[unsafe(link_section = #SECTION_NAME)]
                    #[used]
                    static SUITE: ::unittest::TestSuiteRegistration = ::unittest::TestSuiteRegistration {
                        name: #suite_name_c_str.as_ptr() as *const core::ffi::c_char,
                        desc: #suite_desc_c_str.as_ptr() as *const core::ffi::c_char,
                        tests: TESTS.as_ptr(),
                        test_cnt: #enabled_test_count,
                    };
                };
            }
        });
    }
}

// Gets an item's docstring, if present, and enforces that it be a single line
// the sake of terminal printing brevity.
fn get_single_line_docstring(
    item: &Ident,
    attrs: &[Attribute],
    what: &str,
) -> Result<String, Error> {
    let mut doc_attr = None;
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if doc_attr.is_some() {
            return Err(Error::new_spanned(
                item,
                format!("a {what}'s docstring must be a single line. Keep it brief!"),
            ));
        }
        doc_attr = Some(attr);
    }
    let Some(doc_attr) = doc_attr else {
        return Err(Error::new_spanned(
            item,
            format!("a {what} must have a docstring description"),
        ));
    };

    if let Meta::NameValue(meta_name_value) = &doc_attr.meta {
        if let Expr::Lit(expr_lit) = &meta_name_value.value {
            if let Lit::Str(lit_str) = &expr_lit.lit {
                let val = lit_str.value().trim().to_string();
                if !val.is_empty() {
                    return Ok(val);
                }
            }
        }
    }
    Err(Error::new_spanned(item, format!("a {what} docstring cannot be empty")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand(item: TokenStream2) -> syn::Result<String> {
        expand_test_helper(TokenStream2::new(), item).map(|tokens| tokens.to_string())
    }

    #[test]
    fn test_helper_accepts_bool() {
        let out = expand(quote! { fn helper(x: u32) -> bool { expect_eq!(x, 1); } }).unwrap();
        assert!(out.contains("let mut all_ok = true"));
        assert!(out.contains("-> bool"));
    }

    #[test]
    fn test_helper_requires_bool() {
        for item in [
            quote! { fn helper() {} },
            quote! { fn helper() -> () {} },
            quote! { fn helper() -> u32 { 0 } },
            quote! { fn helper() -> Result<(), ()> { Ok(()) } },
        ] {
            let err = expand(item).unwrap_err();
            assert!(err.to_string().contains("must declare `-> bool`"), "{err}");
        }
    }

    #[test]
    fn test_helper_rejects_arguments() {
        let err =
            expand_test_helper(quote! { foo }, quote! { fn helper() -> bool {} }).unwrap_err();
        assert!(err.to_string().contains("takes no arguments"));
    }

    #[test]
    fn test_helper_rejects_async() {
        let err = expand(quote! { async fn helper() -> bool {} }).unwrap_err();
        assert!(err.to_string().contains("cannot be `async`"), "{err}");
    }

    #[test]
    fn test_helper_rejects_non_rust_abi() {
        for item in [
            quote! { extern "C" fn helper() -> bool {} },
            quote! { extern fn helper() -> bool {} },
            quote! { unsafe extern "C" fn helper() -> bool {} },
        ] {
            let err = expand(item).unwrap_err();
            assert!(err.to_string().contains("must use the Rust ABI"), "{err}");
        }
        expand(quote! { extern "Rust" fn helper() -> bool {} }).unwrap();
    }

    #[test]
    fn test_helper_accepts_receiver() {
        let out =
            expand(quote! { fn helper(&self, x: u32) -> bool { expect_eq!(x, 1); } }).unwrap();
        assert!(out.contains("& self"));
        assert!(out.contains("let mut all_ok = true"));
    }

    #[test]
    fn test_helper_accepts_unsafe_fn() {
        let out = expand(quote! { unsafe fn helper(p: *const u32) -> bool { expect_eq!(*p, 1); } })
            .unwrap();
        assert!(out.contains("unsafe fn helper"));
    }

    #[test]
    fn test_helper_accepts_generics() {
        let out = expand(quote! {
            fn helper<T: Copy + PartialEq, const N: usize>(x: [T; N]) -> bool
            where
                T: core::fmt::Debug,
            {
                expect_eq!(x[0], x[0]);
            }
        })
        .unwrap();
        assert!(out.contains("< T : Copy + PartialEq , const N : usize >"), "{out}");
        assert!(out.contains("where T : core :: fmt :: Debug"), "{out}");
    }

    #[test]
    fn test_helper_preserves_attributes() {
        let out = expand(quote! {
            /// Docs.
            #[inline(never)]
            pub fn helper() -> bool {}
        })
        .unwrap();
        assert!(out.contains("# [inline (never)]"), "{out}");
        assert!(out.contains("pub fn helper"), "{out}");
    }

    #[test]
    fn test_helper_adds_must_use() {
        let out = expand(quote! { fn helper() -> bool {} }).unwrap();
        assert!(out.contains("# [must_use = \"a test helper returns"), "{out}");
    }

    #[test]
    fn test_helper_rejects_must_use() {
        for item in [
            quote! { #[must_use] fn helper() -> bool {} },
            quote! { #[must_use = "reason"] fn helper() -> bool {} },
        ] {
            let err = expand(item).unwrap_err();
            assert!(err.to_string().contains("already adds #[must_use]"), "{err}");
        }
    }
}
