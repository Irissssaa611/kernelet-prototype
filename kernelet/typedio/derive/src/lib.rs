// SPDX-License-Identifier: MPL-2.0
//! Generates padding-free C wire records and validated message conversions.
use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, Type, parse_macro_input};

#[proc_macro_derive(Message)]
pub fn derive_message(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
fn validate(ty: &Type) -> syn::Result<()> {
    match ty {
        Type::Array(a) => validate(&a.elem),
        Type::Tuple(t) if t.elems.is_empty() => Ok(()),
        Type::Path(p) if p.qself.is_none() => {
            for seg in &p.path.segments {
                let name = seg.ident.to_string();
                if [
                    "usize", "isize", "u128", "i128", "f32", "f64", "char", "Vec", "String", "Box",
                    "Arc",
                ]
                .contains(&name.as_str())
                {
                    return Err(syn::Error::new_spanned(
                        ty,
                        "unsupported TypedIO field; use fixed-width integers and BoundedVec",
                    ));
                }
                if let syn::PathArguments::AngleBracketed(args) = &seg.arguments {
                    if !["Option", "BoundedVec", "KletBuf"].contains(&name.as_str()) {
                        return Err(syn::Error::new_spanned(
                            ty,
                            "only Option, BoundedVec and KletBuf generic fields are supported",
                        ));
                    }
                    for arg in &args.args {
                        match arg {
                            syn::GenericArgument::Type(t) => validate(t)?,
                            syn::GenericArgument::Const(_) => (),
                            _ => {
                                return Err(syn::Error::new_spanned(
                                    arg,
                                    "unsupported TypedIO generic argument",
                                ));
                            }
                        }
                    }
                } else if !matches!(seg.arguments, syn::PathArguments::None) {
                    return Err(syn::Error::new_spanned(ty, "unsupported TypedIO field"));
                }
            }
            Ok(())
        }
        _ => Err(syn::Error::new_spanned(
            ty,
            "references, pointers and unbounded fields cannot be TypedIO messages",
        )),
    }
}
fn expand(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            input.generics,
            "generic message declarations are unsupported",
        ));
    }
    let name = input.ident;
    let wire = format_ident!("{}Wire", name);
    let mut wire_fields = Vec::new();
    let mut hash = Vec::new();
    let mut encode_arms = Vec::new();
    let mut decode_arms = Vec::new();
    let is_enum = matches!(&input.data, Data::Enum(_));
    let kind = if is_enum { "enum" } else { "struct" };
    let variants: Vec<_> = match input.data {
        Data::Struct(s) => vec![(None, s.fields)],
        Data::Enum(e) => {
            if e.variants.iter().any(|v| v.discriminant.is_some()) {
                return Err(syn::Error::new_spanned(
                    name,
                    "explicit discriminants are unsupported; wire tags use declaration order",
                ));
            }
            e.variants
                .into_iter()
                .map(|v| (Some(v.ident), v.fields))
                .collect()
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                name,
                "unions cannot derive Message",
            ));
        }
    };
    for (vindex, (variant, fields)) in variants.into_iter().enumerate() {
        let variant_name = variant
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let shape = match &fields {
            Fields::Named(_) => "named",
            Fields::Unnamed(_) => "tuple",
            Fields::Unit => "unit",
        };
        hash.push(quote! { h = ::typed_io::digest_str(h, #variant_name.as_bytes()); h = ::typed_io::digest_str(h, #shape.as_bytes()); });
        let mut patterns = Vec::new();
        let mut encodes = Vec::new();
        let mut decodes = Vec::new();
        for (i, f) in fields.iter().enumerate() {
            validate(&f.ty)?;
            let ty = &f.ty;
            let member = f.ident.as_ref().map(|n| quote! { #n }).unwrap_or_else(|| {
                let i = syn::Index::from(i);
                quote! { #i }
            });
            let local = format_ident!("field_{i}");
            let wf = format_ident!("v{vindex}_f{i}");
            let label = f
                .ident
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| i.to_string());
            wire_fields.push(quote! { pub #wf: <#ty as ::typed_io::Message>::Wire });
            hash.push(quote! { h = ::typed_io::digest_str(h, #label.as_bytes()); h = ::typed_io::digest_word(h, <#ty as ::typed_io::Message>::DIGEST); });
            patterns.push(quote! { #member: #local });
            encodes.push(quote! { out.#wf = <#ty as ::typed_io::Message>::encode(#local, cx)?; });
            decodes.push(quote! { #member: <#ty as ::typed_io::Message>::decode(&wire.#wf, cx)? });
        }
        let constructor = match variant {
            Some(v) => quote! { Self::#v },
            None => quote! { Self },
        };
        let tag = vindex as u32;
        encode_arms.push(quote! { #constructor { #(#patterns),* } => { #( #encodes )* out.tag = #tag.to_le_bytes(); } });
        decode_arms.push(quote! { #tag => Ok(#constructor { #(#decodes),* }) });
    }
    // Even structs carry tag zero. This keeps generated wires and validation uniform.
    Ok(quote! {
        #[doc(hidden)]
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct #wire { pub tag: [u8; 4], #(#wire_fields),* }
        // SAFETY: All fields recursively satisfy Message and have alignment one.
        // Inactive variants are zeroed; decode only visits the validated active tag.
        unsafe impl ::typed_io::Message for #name {
            type Wire = #wire;
            const DIGEST: ::typed_io::TypeDigest = {
                let mut h = ::typed_io::digest_str(::typed_io::FNV_OFFSET, stringify!(#name).as_bytes());
                h = ::typed_io::digest_str(h, #kind.as_bytes());
                #(#hash)*
                ::typed_io::digest_layout::<#wire>(h)
            };
            fn encode(&self, cx: &mut ::typed_io::EncodeCx<'_>) -> Result<#wire, ::typed_io::TransferError> {
                let mut out = ::typed_io::zero_wire::<Self>();
                match self { #(#encode_arms),* }
                Ok(out)
            }
            fn decode(wire: &#wire, cx: &mut ::typed_io::DecodeCx<'_>) -> Result<Self, ::typed_io::TransferError> {
                match u32::from_le_bytes(wire.tag) { #(#decode_arms),*, _ => Err(::typed_io::TransferError::Invalid) }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unbounded_and_borrowed_fields() {
        for declaration in [
            "struct X { value: usize }",
            "struct X { value: Vec<u8> }",
            "struct X { value: *const u8 }",
            "struct X<'a> { value: &'a u8 }",
            "struct X<T> { value: T }",
            "union X { value: u32 }",
            "struct X { value: Wrapper<u32> }",
            "enum X { A = 5 }",
        ] {
            assert!(
                expand(syn::parse_str(declaration).unwrap()).is_err(),
                "{declaration}"
            );
        }
    }
}
