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
    provider: Option<syn::Ident>,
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
            } else if name == "provider" && options.provider.is_none() {
                options.provider = Some(input.parse()?);
            } else {
                return Err(syn::Error::new(
                    name.span(),
                    "expected at most one of each option: provider, security, is_missing",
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
    let (impl_generics, type_generics, where_clause) = signature.generics.split_for_impl();
    let cfg: Vec<_> = function
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .collect();
    let (declaration, provider_type, resolve) = if let Some(provider) = options.provider {
        let visibility = &function.vis;
        let doc = format!("Dependency supplied by the `{name}` function.");
        let declaration = quote! {
            #(#cfg)*
            #[doc = #doc]
            #visibility struct #provider #impl_generics (pub #value) #where_clause;

            #(#cfg)*
            impl #impl_generics ::core::clone::Clone for #provider #type_generics #where_clause {
                fn clone(&self) -> Self { Self(::core::clone::Clone::clone(&self.0)) }
            }

            #(#cfg)*
            impl #impl_generics ::core::ops::Deref for #provider #type_generics #where_clause {
                type Target = #value;

                fn deref(&self) -> &Self::Target { &self.0 }
            }
        };
        (
            declaration,
            quote! { #provider #type_generics },
            quote! { #name(#(#arguments),*) #await_call .map(Self) },
        )
    } else {
        (
            TokenStream::new(),
            quote! { #value },
            quote! { #name(#(#arguments),*) #await_call },
        )
    };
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
    Ok(quote! {
        #function
        #declaration

        #(#cfg)*
        impl #impl_generics fastapi_core::FromDependency for #provider_type #where_clause {
            type Error = #error;
            #missing
            #security
            async fn from_dependency(
                __ctx: &fastapi_core::RequestContext,
                __req: &mut fastapi_core::Request,
            ) -> ::core::result::Result<Self, Self::Error> {
                #(#extraction)*
                #resolve
            }
        }
    })
}
