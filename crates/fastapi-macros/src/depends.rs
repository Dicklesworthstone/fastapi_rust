//! Expand function providers into ordinary `FromDependency` implementations.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{
    ExprPath, FnArg, GenericArgument, ItemFn, PathArguments, ReturnType, Token, Type, parse::Parse,
};

#[derive(Default)]
pub(crate) struct Options {
    security: Option<Type>,
    is_missing: Option<ExprPath>,
}

impl Parse for Options {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let mut options = Self::default();
        while !input.is_empty() {
            let name: syn::Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            if name == "security" && options.security.is_none() {
                options.security = Some(input.parse()?);
            } else if name == "is_missing" && options.is_missing.is_none() {
                options.is_missing = Some(input.parse()?);
            } else {
                return Err(syn::Error::new(
                    name.span(),
                    "expected one security or is_missing option",
                ));
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(options)
    }
}

/// Use references to the live request only when all owned inputs have been extracted.
fn borrowed_argument(reference: &syn::TypeReference) -> syn::Result<TokenStream> {
    if let Type::Path(path) = reference.elem.as_ref()
        && let Some(segment) = path.path.segments.last()
    {
        match (
            segment.ident.to_string().as_str(),
            reference.mutability.is_some(),
        ) {
            ("RequestContext", false) => return Ok(quote! { __ctx }),
            ("Cx", false) => return Ok(quote! { __ctx.cx() }),
            ("Request", false) => return Ok(quote! { &*__req }),
            ("Request", true) => return Ok(quote! { &mut *__req }),
            _ => {}
        }
    }
    Err(syn::Error::new_spanned(
        reference,
        "expected &RequestContext, &Cx, &Request, &mut Request or an owned FromRequest extractor",
    ))
}

pub(crate) fn expand(options: Options, function: ItemFn) -> syn::Result<TokenStream> {
    let signature = &function.sig;
    let result_error = || {
        syn::Error::new_spanned(
            &signature.output,
            "dependency provider must return Result<Value, Error>",
        )
    };
    let ReturnType::Type(_, return_ty) = &signature.output else {
        return Err(result_error());
    };
    let Type::Path(path) = return_ty.as_ref() else {
        return Err(result_error());
    };
    let segment = path.path.segments.last().ok_or_else(result_error)?;
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return Err(result_error());
    };
    let mut args = args.args.iter();
    let (Some(GenericArgument::Type(value)), Some(GenericArgument::Type(error)), None) =
        (args.next(), args.next(), args.next())
    else {
        return Err(result_error());
    };
    if segment.ident != "Result" {
        return Err(result_error());
    }

    let mut extraction = Vec::new();
    let mut arguments = Vec::new();
    for (index, argument) in signature.inputs.iter().enumerate() {
        let FnArg::Typed(argument) = argument else {
            return Err(syn::Error::new_spanned(
                argument,
                "expected a free function",
            ));
        };
        let ty = &argument.ty;
        let expression = if let Type::Reference(reference) = ty.as_ref() {
            borrowed_argument(reference)?
        } else {
            let local = format_ident!("__input_{index}");
            extraction.push(quote! {
                let #local = <#ty as fastapi_core::FromRequest>::from_request(__ctx, __req).await?;
            });
            quote! { #local }
        };
        arguments.push(expression);
    }

    let name = &signature.ident;
    let await_call = signature.asyncness.map(|_| quote!(.await));
    let (impl_generics, _, where_clause) = signature.generics.split_for_impl();
    let missing = options.is_missing.map(|predicate| {
        quote! {
            fn is_missing(error: &Self::Error) -> bool { #predicate(error) }
        }
    });
    let security = options.security.map(|ty| quote! {
        fn security_metadata() -> Option<fastapi_openapi::SecurityMetadata> {
            <#ty as fastapi_core::FromRequest>::security_metadata()
        }
        fn security_metadata_with_state(state: &fastapi_core::app::StateContainer) -> Option<fastapi_openapi::SecurityMetadata> {
            <#ty as fastapi_core::FromRequest>::security_metadata_with_state(state)
        }
    });
    let cfg = function
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"));
    Ok(quote! {
        #function

        #(#cfg)*
        impl #impl_generics fastapi_core::FromDependency for #value #where_clause {
            type Error = #error;
            #missing
            #security
            async fn from_dependency(
                __ctx: &fastapi_core::RequestContext,
                __req: &mut fastapi_core::Request,
            ) -> ::core::result::Result<Self, Self::Error> {
                #(#extraction)*
                #name(#(#arguments),*) #await_call
            }
        }
    })
}
