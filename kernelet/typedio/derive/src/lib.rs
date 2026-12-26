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

const UNSUPPORTED_TYPES: &[&str] = &[
    "usize", "isize", "u128", "i128", "f32", "f64", "char", "Vec", "String", "Box", "Arc",
];
const GENERIC_CONTAINERS: &[&str] = &["Option", "BoundedVec", "KletBuf"];

fn validate(ty: &Type) -> syn::Result<()> {
    match ty {
        Type::Array(array) => validate(&array.elem),
        Type::Tuple(tuple) if tuple.elems.is_empty() => Ok(()),
        Type::Path(path) if path.qself.is_none() => {
            for segment in &path.path.segments {
                validate_segment(ty, segment)?;
            }
            Ok(())
        }
        _ => Err(syn::Error::new_spanned(
            ty,
            "references, pointers and unbounded fields cannot be TypedIO messages",
        )),
    }
}

fn validate_segment(ty: &Type, segment: &syn::PathSegment) -> syn::Result<()> {
    let name = segment.ident.to_string();
    if UNSUPPORTED_TYPES.contains(&name.as_str()) {
        return Err(syn::Error::new_spanned(
            ty,
            "unsupported TypedIO field; use fixed-width integers and BoundedVec",
        ));
    }
    match &segment.arguments {
        syn::PathArguments::None => Ok(()),
        syn::PathArguments::AngleBracketed(args) => {
            if !GENERIC_CONTAINERS.contains(&name.as_str()) {
                return Err(syn::Error::new_spanned(
                    ty,
                    "only Option, BoundedVec and KletBuf generic fields are supported",
                ));
            }
            validate_generic_args(args)
        }
        _ => Err(syn::Error::new_spanned(ty, "unsupported TypedIO field")),
    }
}

fn validate_generic_args(args: &syn::AngleBracketedGenericArguments) -> syn::Result<()> {
    for arg in &args.args {
        match arg {
            syn::GenericArgument::Type(ty) => validate(ty)?,
            syn::GenericArgument::Const(_) => (),
            _ => {
                return Err(syn::Error::new_spanned(
                    arg,
                    "unsupported TypedIO generic argument",
                ));
            }
        }
    }
    Ok(())
}

fn collect_variants(input: &DeriveInput) -> syn::Result<Vec<(Option<syn::Ident>, Fields)>> {
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "generic message declarations are unsupported",
        ));
    }
    match &input.data {
        Data::Struct(data) => Ok(vec![(None, data.fields.clone())]),
        Data::Enum(data) => {
            if data
                .variants
                .iter()
                .any(|variant| variant.discriminant.is_some())
            {
                return Err(syn::Error::new_spanned(
                    &input.ident,
                    "explicit discriminants are unsupported; wire tags use declaration order",
                ));
            }
            Ok(data
                .variants
                .iter()
                .map(|variant| (Some(variant.ident.clone()), variant.fields.clone()))
                .collect())
        }
        Data::Union(_) => Err(syn::Error::new_spanned(
            &input.ident,
            "unions cannot derive Message",
        )),
    }
}

struct VariantTokens {
    wire_fields: Vec<proc_macro2::TokenStream>,
    hash: Vec<proc_macro2::TokenStream>,
    encode_arm: proc_macro2::TokenStream,
    decode_arm: proc_macro2::TokenStream,
}

fn expand_variant(
    variant_index: usize,
    variant: Option<syn::Ident>,
    fields: Fields,
) -> syn::Result<VariantTokens> {
    let mut wire_fields = Vec::new();
    let mut hash = Vec::new();
    let variant_name = variant
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let shape = match &fields {
        Fields::Named(_) => "named",
        Fields::Unnamed(_) => "tuple",
        Fields::Unit => "unit",
    };
    hash.push(quote! {
        h = ::typed_io::digest_str(h, #variant_name.as_bytes());
        h = ::typed_io::digest_str(h, #shape.as_bytes());
    });
    let mut patterns = Vec::new();
    let mut encodes = Vec::new();
    let mut decodes = Vec::new();
    for (field_index, field) in fields.iter().enumerate() {
        validate(&field.ty)?;
        let ty = &field.ty;
        let member = field
            .ident
            .as_ref()
            .map(|n| quote! { #n })
            .unwrap_or_else(|| {
                let i = syn::Index::from(field_index);
                quote! { #i }
            });
        let local = format_ident!("field_{field_index}");
        let wire_field = format_ident!("v{variant_index}_f{field_index}");
        let label = field
            .ident
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| field_index.to_string());
        wire_fields.push(quote! { pub #wire_field: <#ty as ::typed_io::Message>::Wire });
        hash.push(quote! {
            h = ::typed_io::digest_str(h, #label.as_bytes());
            h = ::typed_io::digest_word(h, <#ty as ::typed_io::Message>::DIGEST);
        });
        patterns.push(quote! { #member: #local });
        encodes
            .push(quote! { out.#wire_field = <#ty as ::typed_io::Message>::encode(#local, cx)?; });
        decodes
            .push(quote! { #member: <#ty as ::typed_io::Message>::decode(&wire.#wire_field, cx)? });
    }
    let constructor = match variant {
        Some(v) => quote! { Self::#v },
        None => quote! { Self },
    };
    let tag = variant_index as u32;
    let encode_arm = quote! {
        #constructor { #(#patterns),* } => {
            #( #encodes )*
            out.tag = #tag.to_le_bytes();
        }
    };
    let decode_arm = quote! { #tag => Ok(#constructor { #(#decodes),* }) };
    Ok(VariantTokens {
        wire_fields,
        hash,
        encode_arm,
        decode_arm,
    })
}

fn expand(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let variants = collect_variants(&input)?;
    let kind = if matches!(&input.data, Data::Enum(_)) {
        "enum"
    } else {
        "struct"
    };
    let name = input.ident;
    let wire = format_ident!("{}Wire", name);
    let mut wire_fields = Vec::new();
    let mut hash = Vec::new();
    let mut encode_arms = Vec::new();
    let mut decode_arms = Vec::new();
    for (index, (variant, fields)) in variants.into_iter().enumerate() {
        let tokens = expand_variant(index, variant, fields)?;
        wire_fields.extend(tokens.wire_fields);
        hash.extend(tokens.hash);
        encode_arms.push(tokens.encode_arm);
        decode_arms.push(tokens.decode_arm);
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
