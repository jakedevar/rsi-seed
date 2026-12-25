//! `#[store_ext(Trait)]`: keep an `impl Store { .. }` block in a store-domain
//! crate (#1021 E19 T1, plan `thoughts/shared/plans/2026-10-27-1021-next-split.md`
//! section 3.2).
//!
//! Rust allows inherent methods only in the crate that defines the type, so a
//! block moved out of `rsid-store` becomes extension traits implemented for the
//! block's self type:
//!
//! - `pub trait Trait` declares the block's `pub` methods and consts;
//! - `pub(crate) trait TraitInternal` declares the others, so `self.helper()`
//!   calls inside the bodies keep resolving.
//!
//! Bodies are emitted unchanged. Doc comments move to the declarations; `cfg`,
//! `cfg_attr`, `allow`, `expect`, `must_use` and `deprecated` attributes are
//! kept on both. A `cfg` every internal item shares is also put on the internal
//! trait itself, so a block whose only private method is `#[cfg(test)]` adds no
//! unused trait to a normal build. A method call resolves only where its trait
//! is in scope: each domain crate exports its public traits from a `prelude`,
//! and the compiler names a missing import.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{
    Attribute, FnArg, Ident, ImplItem, ItemImpl, Pat, PatIdent, TraitItem, TraitItemConst,
    TraitItemFn, Visibility, spanned::Spanned,
};

/// See the crate documentation. The argument is the public trait's name.
#[proc_macro_attribute]
pub fn store_ext(
    attr: proc_macro::TokenStream,
    item: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// The declarations and implementations of one trait.
#[derive(Default)]
struct Half {
    declarations: Vec<TraitItem>,
    implementations: Vec<ImplItem>,
    cfgs: Vec<Vec<String>>,
}

fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let public_name: Ident = syn::parse2(attr)?;
    let block: ItemImpl = syn::parse2(item)?;
    if let Some((_, path, _)) = &block.trait_ {
        return Err(syn::Error::new(
            path.span(),
            "store_ext takes an inherent `impl` block",
        ));
    }
    if !block.generics.params.is_empty() || block.generics.where_clause.is_some() {
        return Err(syn::Error::new(
            block.generics.span(),
            "store_ext takes an `impl` block without generics",
        ));
    }
    let internal_name = format_ident!("{public_name}Internal");
    let mut public = Half::default();
    let mut internal = Half::default();
    for item in block.items {
        let (half, declaration, implementation) = match item {
            ImplItem::Fn(mut method) => {
                let half = if is_pub(&method.vis) {
                    &mut public
                } else {
                    &mut internal
                };
                let mut sig = method.sig.clone();
                for (index, input) in sig.inputs.iter_mut().enumerate() {
                    if let FnArg::Typed(typed) = input {
                        *typed.pat = declaration_pattern(&typed.pat, index);
                    }
                }
                let declaration = TraitItem::Fn(TraitItemFn {
                    attrs: declaration_attrs(&method.attrs),
                    sig,
                    default: None,
                    semi_token: Some(syn::token::Semi::default()),
                });
                method.vis = Visibility::Inherited;
                method
                    .attrs
                    .retain(|attr| !is_any(attr, &["doc", "must_use"]));
                (half, declaration, ImplItem::Fn(method))
            }
            ImplItem::Const(mut constant) => {
                let half = if is_pub(&constant.vis) {
                    &mut public
                } else {
                    &mut internal
                };
                let declaration = TraitItem::Const(TraitItemConst {
                    attrs: declaration_attrs(&constant.attrs),
                    const_token: constant.const_token,
                    ident: constant.ident.clone(),
                    generics: constant.generics.clone(),
                    colon_token: constant.colon_token,
                    ty: constant.ty.clone(),
                    default: None,
                    semi_token: constant.semi_token,
                });
                constant.vis = Visibility::Inherited;
                constant
                    .attrs
                    .retain(|attr| !is_any(attr, &["doc", "must_use"]));
                (half, declaration, ImplItem::Const(constant))
            }
            other => {
                return Err(syn::Error::new(
                    other.span(),
                    "store_ext moves only methods and associated consts",
                ));
            }
        };
        half.cfgs.push(cfg_strings(&declaration));
        half.declarations.push(declaration);
        half.implementations.push(implementation);
    }
    let attrs = &block.attrs;
    let self_ty = &block.self_ty;
    let public_vis: Visibility = syn::parse_quote!(pub);
    let internal_vis: Visibility = syn::parse_quote!(pub(crate));
    let mut output = emit(&public_name, &public_vis, attrs, self_ty, public);
    if !internal.declarations.is_empty() {
        output.extend(emit(
            &internal_name,
            &internal_vis,
            attrs,
            self_ty,
            internal,
        ));
    }
    Ok(output)
}

fn emit(
    name: &Ident,
    vis: &Visibility,
    attrs: &[Attribute],
    self_ty: &syn::Type,
    half: Half,
) -> TokenStream {
    let Half {
        declarations,
        implementations,
        cfgs,
    } = half;
    // A cfg every item carries also gates the trait and its impl.
    let shared: Vec<Attribute> = declarations
        .first()
        .map(|first| {
            item_attrs(first)
                .iter()
                .filter(|attr| attr.path().is_ident("cfg"))
                .filter(|attr| {
                    let text = attr_text(attr);
                    cfgs.iter().all(|item| item.contains(&text))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let async_allow = declarations
        .iter()
        .any(|item| matches!(item, TraitItem::Fn(method) if method.sig.asyncness.is_some()))
        .then(|| quote!(#[allow(async_fn_in_trait)]));
    let doc = format!(
        "`{}` methods of this module, generated by `rsid_store_ext::store_ext`.",
        quote!(#self_ty)
    );
    quote! {
        #[doc = #doc]
        #async_allow
        #(#shared)*
        #(#attrs)*
        #vis trait #name {
            #(#declarations)*
        }
        #(#shared)*
        #(#attrs)*
        impl #name for #self_ty {
            #(#implementations)*
        }
    }
}

fn is_pub(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

fn is_any(attr: &Attribute, names: &[&str]) -> bool {
    names.iter().any(|name| attr.path().is_ident(name))
}

/// The attributes a declaration keeps: docs, conditional compilation, lint
/// levels and the caller-facing markers.
fn declaration_attrs(attrs: &[Attribute]) -> Vec<Attribute> {
    attrs
        .iter()
        .filter(|attr| {
            is_any(
                attr,
                &[
                    "doc",
                    "cfg",
                    "cfg_attr",
                    "allow",
                    "expect",
                    "must_use",
                    "deprecated",
                ],
            )
        })
        .cloned()
        .collect()
}

/// A method without a body may bind only plain names: drop `mut`/`ref` and name
/// any other pattern by position.
fn declaration_pattern(pat: &Pat, index: usize) -> Pat {
    match pat {
        Pat::Ident(ident) if ident.subpat.is_none() => Pat::Ident(PatIdent {
            attrs: ident.attrs.clone(),
            by_ref: None,
            mutability: None,
            ident: ident.ident.clone(),
            subpat: None,
        }),
        _ => {
            let ident = format_ident!("arg{index}", span = pat.span());
            syn::parse_quote!(#ident)
        }
    }
}

fn item_attrs(item: &TraitItem) -> &[Attribute] {
    match item {
        TraitItem::Fn(method) => &method.attrs,
        TraitItem::Const(constant) => &constant.attrs,
        _ => &[],
    }
}

fn cfg_strings(item: &TraitItem) -> Vec<String> {
    item_attrs(item)
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .map(attr_text)
        .collect()
}

fn attr_text(attr: &Attribute) -> String {
    quote!(#attr).to_string()
}

#[cfg(test)]
mod tests {
    use super::expand;
    use quote::quote;
    use syn::Item;

    #[test]
    fn expands_public_items_and_gates_the_internal_trait() {
        let output = expand(
            quote!(StoreExt),
            quote! {
                impl Store {
                    #[cfg(unix)]
                    pub fn sum(&self, mut value: u32, (left, right): (u32, u32)) -> u32 {
                        value += left;
                        value + right
                    }

                    pub const ZERO: u32 = 0;

                    #[cfg(test)]
                    fn helper(&self) {}
                }
            },
        )
        .unwrap();
        let mut file: syn::File = syn::parse2(output).unwrap();
        let [
            Item::Trait(public),
            Item::Impl(_),
            Item::Trait(internal),
            Item::Impl(_),
        ] = file.items.as_mut_slice()
        else {
            panic!("expected public and internal trait/impl pairs");
        };
        for generated in [public, internal] {
            generated.attrs.retain(|attr| !attr.path().is_ident("doc"));
        }

        let expected = quote! {
            pub trait StoreExt {
                #[cfg(unix)]
                fn sum(&self, value: u32, arg2: (u32, u32)) -> u32;
                const ZERO: u32;
            }
            impl StoreExt for Store {
                #[cfg(unix)]
                fn sum(&self, mut value: u32, (left, right): (u32, u32)) -> u32 {
                    value += left;
                    value + right
                }
                const ZERO: u32 = 0;
            }
            #[cfg(test)]
            pub(crate) trait StoreExtInternal {
                #[cfg(test)]
                fn helper(&self);
            }
            #[cfg(test)]
            impl StoreExtInternal for Store {
                #[cfg(test)]
                fn helper(&self) {}
            }
        };
        assert_eq!(quote!(#file).to_string(), expected.to_string());
    }

    #[test]
    fn rejects_non_impl_items() {
        let result: syn::Result<_> = expand(
            quote!(StoreExt),
            quote!(
                struct Store;
            ),
        );
        assert!(result.is_err());
    }

    #[test]
    fn rejects_trait_impls() {
        let error = expand(quote!(StoreExt), quote!(impl ExistingTrait for Store {})).unwrap_err();
        assert_eq!(
            error.to_string(),
            "store_ext takes an inherent `impl` block"
        );
    }
}
