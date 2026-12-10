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
    cleanup: bool,
}

impl Parse for Options {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let mut options = Self::default();
        while !input.is_empty() {
            let name: syn::Ident = input.parse()?;
            if name == "cleanup" {
                if options.cleanup {
                    return Err(syn::Error::new(name.span(), "duplicate cleanup option"));
                }
                options.cleanup = true;
            } else {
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
                        "unknown or repeated dependency provider option",
                    ));
                }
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

pub(crate) fn expand(options: Options, mut function: ItemFn) -> syn::Result<TokenStream> {
    let mut provider_args = function.sig.inputs.clone();
    for argument in &mut function.sig.inputs {
        if let FnArg::Typed(parameter) = argument {
            parameter.attrs.retain(|attr| !crate::route::is_named_input(attr));
        }
    }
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

    let value = if options.cleanup {
        match value {
            Type::Tuple(pair) if pair.elems.len() == 2 => &pair.elems[0],
            _ => {
                return Err(syn::Error::new_spanned(
                    value,
                    "cleanup providers must return a value and a cleanup callback as a pair inside Result",
                ));
            }
        }
    } else {
        value
    };

    let mut extraction = Vec::new();
    let mut provider_inputs = Vec::new();
    let mut arguments = Vec::new();
    let mut markers = Vec::new();
    for (index, argument) in provider_args.iter_mut().enumerate() {
        let named = if matches!(argument, FnArg::Typed(parameter)
            if parameter.attrs.iter().any(crate::route::is_named_input))
        {
            crate::route::lower_named_parameter(argument, &signature.ident, index)?
        } else {
            None
        };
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
            provider_inputs.push(ty);
            let local = format_ident!("__input_{index}");
            extraction.push(quote! {
                let #local = <#ty as fastapi_core::FromRequest>::from_request(__ctx, __req).await?;
            });
            if let Some(named) = named {
                let expression = named.argument(&local);
                markers.extend(named.marker);
                expression
            } else {
                quote! { #local }
            }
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
    let named = options.provider.is_some();
    let (declaration, provider_type) = if let Some(provider) = options.provider {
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
        (declaration, quote! { #provider #type_generics })
    } else {
        (TokenStream::new(), quote! { #value })
    };
    let call = quote! { #name(#(#arguments),*) #await_call };
    let (provider_trait, associated, method) = if options.cleanup {
        let wrap = if named {
            quote! { Self(value) }
        } else {
            quote! { value }
        };
        (
            quote! { fastapi_core::FromDependencyWithCleanup },
            quote! { type Value = Self; },
            quote! {
                async fn setup(
                    __ctx: &fastapi_core::RequestContext,
                    __req: &mut fastapi_core::Request,
                ) -> ::core::result::Result<(Self, ::core::option::Option<fastapi_core::CleanupFn>), Self::Error> {
                    #(#extraction)*
                    let (value, cleanup) = #call?;
                    Ok((#wrap, cleanup.into()))
                }
            },
        )
    } else {
        let resolve = if named {
            quote! { #call.map(Self) }
        } else {
            call
        };
        (
            quote! { fastapi_core::FromDependency },
            TokenStream::new(),
            quote! {
                async fn from_dependency(
                    __ctx: &fastapi_core::RequestContext,
                    __req: &mut fastapi_core::Request,
                ) -> ::core::result::Result<Self, Self::Error> {
                    #(#extraction)*
                    #resolve
                }
            },
        )
    };
    let inputs = (!provider_inputs.is_empty()).then(|| quote! {
        fn register_dependency_inputs(__entry: fastapi_core::RouteEntry) -> fastapi_core::RouteEntry {
            use fastapi_core::app::ProviderParameterSchema as _;
            #(
                let __entry = (&&::core::marker::PhantomData::<#provider_inputs>)
                    .register_provider_parameter(__entry);
                let __entry = __entry.dependency_input_schema::<#provider_inputs>();
            )*
            __entry
        }
    });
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
    // Metadata compares exact outward error types. Keep this bound on the
    // generated dependency implementation so generic provider functions remain
    // callable independently of registration and exception-handler metadata.
    let mut dependency_generics = signature.generics.clone();
    for input in &provider_inputs {
        dependency_generics
            .make_where_clause()
            .predicates
            .push(syn::parse_quote!(<#input as fastapi_core::FromRequest>::Error: 'static));
    }
    let (dependency_impl_generics, _, dependency_where_clause) =
        dependency_generics.split_for_impl();
    Ok(quote! {
        #function
        #declaration

        #(#cfg)*
        const _: () = {
            #(#markers)*

            impl #dependency_impl_generics #provider_trait for #provider_type #dependency_where_clause {
                #associated
                type Error = #error;
                #inputs
                #missing
                #security
                #method
            }
        };
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_dependency_arguments_reject_ambiguous_sources() {
        let function = syn::parse_quote! {
            fn choose(#[query] #[header] name: String) -> Result<String, Error> { unreachable!() }
        };
        let error = expand(syn::parse_str("provider = Choice").unwrap(), function).unwrap_err();
        assert!(error.to_string().contains("choose one parameter source"));
    }

    #[test]
    fn cleanup_requires_a_value_and_a_callback() {
        let function = syn::parse_quote! {
            fn lease() -> Result<String, Error> { unreachable!() }
        };
        let error = expand(syn::parse_str("provider = Lease, cleanup").unwrap(), function)
            .unwrap_err();
        assert!(error.to_string().contains("as a pair inside Result"));
        assert!(syn::parse_str::<Options>("cleanup, cleanup").is_err());
        assert!(syn::parse_str::<Options>("provider = A, provider = B").is_err());
    }
}
