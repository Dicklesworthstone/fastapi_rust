//! Expand function providers into ordinary `FromDependency` implementations.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{
    ExprPath, FnArg, GenericArgument, GenericParam, ItemFn, PathArguments, ReturnType, Token, Type,
    parse::Parse,
};

#[derive(Default)]
pub(crate) struct Options {
    security: Option<Type>,
    is_missing: Option<ExprPath>,
    provider: Option<syn::Ident>,
    cleanup: bool,
    infallible: bool,
    error: Option<Type>,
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
            } else if name == "infallible" {
                if options.infallible {
                    return Err(syn::Error::new(name.span(), "duplicate infallible option"));
                }
                options.infallible = true;
            } else {
                input.parse::<Token![=]>()?;
                if name == "security" && options.security.is_none() {
                    options.security = Some(input.parse()?);
                } else if name == "is_missing" && options.is_missing.is_none() {
                    options.is_missing = Some(input.parse()?);
                } else if name == "provider" && options.provider.is_none() {
                    options.provider = Some(input.parse()?);
                } else if name == "error" && options.error.is_none() {
                    options.error = Some(input.parse()?);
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
        if let Some(error) = &options.error
            && !options.infallible
        {
            return Err(syn::Error::new_spanned(
                error,
                "error = Type is only supported with infallible; fallible providers keep their declared error type",
            ));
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

#[derive(Default)]
struct ProviderInputs {
    setup: TokenStream,
    extraction: Vec<TokenStream>,
    metadata: Vec<TokenStream>,
    arguments: Vec<TokenStream>,
    markers: Vec<TokenStream>,
    extractors: Vec<Type>,
    parameter_schema: bool,
    field_schema: bool,
}

impl ProviderInputs {
    /// Shared form parsing must follow earlier extractors in signature order.
    /// Each file argument consumes only its own parts of the provider's copy.
    fn add_form_input(
        &mut self,
        form: &crate::route::FormInputs<'_>,
        index: usize,
        local: &syn::Ident,
        ty: &Type,
    ) -> bool {
        if form.first == Some(index) {
            if !form.files.is_empty() {
                let read = form.read_multipart(&quote! { __ctx, __req });
                self.extraction
                    .push(quote! { let mut __multipart = #read?; });
                if form.model.is_none() {
                    let files = form.file_schema();
                    let required = form.required;
                    self.metadata.push(quote! {
                        let __entry = __entry.provider_files_schema(#files, #required);
                    });
                }
            }
            if !form.fields.is_empty() {
                let read = form.read_fields(&quote! { __ctx, __req });
                self.extraction
                    .push(quote! { let mut __form_fields = #read?; });
            }
        }
        let read = if let Some(file) = form.files.iter().find(|file| file.index == index) {
            file.extract()
        } else if let Some(field) = form.fields.iter().find(|field| field.index == index) {
            self.field_schema = true;
            let (name, value, required) = (&field.name, field.value, field.required);
            let select = if required {
                quote! { required }
            } else {
                quote! { optional }
            };
            let register = if form.files.is_empty() {
                quote! { register_provider_form_field }
            } else {
                quote! { register_provider_multipart_field }
            };
            self.metadata.push(quote! {
                let __entry = (&&::core::marker::PhantomData::<#value>)
                    .#register(__entry, #name, #required);
            });
            quote! { __form_fields.#select::<#value>(#name) }
        } else if let Some((_, model)) = form.model.filter(|(i, _)| *i == index) {
            self.field_schema = true;
            self.extractors.push(ty.clone());
            let files = form.file_schema();
            self.metadata.push(quote! {
                let __entry = __entry.validation_error_schema::<#ty>();
                let __entry = (&&::core::marker::PhantomData::<#model>)
                    .register_provider_multipart_model(__entry, #files);
            });
            form.read_model(ty)
        } else {
            return false;
        };
        self.extraction.push(quote! { let #local: #ty = #read?; });
        self.arguments.push(quote! { #local });
        true
    }

    /// Emit the input contract separately from the runtime extraction plan.
    fn registration(&self) -> Option<TokenStream> {
        let metadata = &self.metadata;
        let setup = &self.setup;
        let parameter_schema = self.parameter_schema.then(|| {
            quote! {
                use fastapi_core::app::ProviderParameterSchema as _;
            }
        });
        let field_schema = self.field_schema.then(|| {
            quote! {
                use fastapi_core::app::ProviderBodyFieldSchema as _;
            }
        });
        (!metadata.is_empty()).then(|| quote! {
            fn register_dependency_inputs(__entry: fastapi_core::RouteEntry) -> fastapi_core::RouteEntry {
                #setup
                #parameter_schema
                #field_schema
                #(#metadata)*
                __entry
            }
        })
    }
}

/// Providers and routes share source lowering, aliases, embedding and conflict
/// diagnostics. Providers retain their declared error type through ordinary `?`.
fn provider_inputs(
    inputs: &mut syn::punctuated::Punctuated<FnArg, Token![,]>,
    name: &syn::Ident,
) -> syn::Result<ProviderInputs> {
    let lowered = inputs
        .iter_mut()
        .enumerate()
        .map(|(index, argument)| crate::route::lower_named_parameter(argument, name, index))
        .collect::<syn::Result<Vec<_>>>()?;
    let form = crate::route::form_inputs(inputs)?;
    let parameters = crate::route::typed_parameters(inputs, &lowered, &[])?;
    let form_media = if !form.files.is_empty() {
        Some("multipart/form-data")
    } else if !form.fields.is_empty() {
        Some("application/x-www-form-urlencoded")
    } else {
        None
    };
    let setup = crate::route::typed_json_plan(&parameters, form_media);
    let mut plan = ProviderInputs {
        setup: setup.clone(),
        ..ProviderInputs::default()
    };
    if !parameters.is_empty() {
        let error_conversions = parameters.iter().any(|parameter| form.model.is_none_or(|(index, _)| index != parameter.index)).then(|| quote! {
            use fastapi_core::extract::json_body::{ProviderExtractorError as _, ProviderReadError as _, ProviderFieldError as _};
        });
        plan.extraction.push(quote! {
            #setup
            let mut __json_state = fastapi_core::extract::json_body::JsonBodyState::default();
            #error_conversions
        });
    }
    for (index, argument) in inputs.iter().enumerate() {
        let FnArg::Typed(argument) = argument else {
            return Err(syn::Error::new_spanned(
                argument,
                "expected a free function",
            ));
        };
        let ty = argument.ty.as_ref();
        let local = format_ident!("__input_{index}");
        if plan.add_form_input(&form, index, &local, ty) {
            continue;
        }
        if let Type::Reference(reference) = ty {
            plan.arguments.push(borrowed_argument(reference)?);
            continue;
        }
        if lowered[index]
            .as_ref()
            .is_none_or(|input| input.body_factory.is_none())
        {
            plan.extractors.push(ty.clone());
        }
        let parameter = parameters
            .iter()
            .find(|parameter| parameter.index == index)
            .expect("owned provider input");
        let descriptor = &parameter.local;
        let name = parameter.name();
        let default = lowered[index]
            .as_ref()
            .and_then(|input| input.default_schema.as_ref());
        plan.extraction.push(quote! {
            let #local: #ty = fastapi_core::extract::json_body::finish_provider_parameter(
                #descriptor.extract(__ctx, __req, &mut __json_state, &__json_plan, #name).await,
                |error| (&&::core::marker::PhantomData::<Self::Error>).provider_extractor_error(error, &#descriptor),
                |error, extractor| (&&::core::marker::PhantomData::<Self::Error>).provider_read_error(error, extractor),
                |error, extractor| (&&::core::marker::PhantomData::<Self::Error>).provider_field_error(error, extractor),
            )?;
        });
        plan.metadata.push(quote! {
            let __entry = {
                use fastapi_core::extract::json_body::{ProviderJsonParameterSchema as _, OtherParameterSchema as _};
                let __entry = (&&#descriptor).register_provider_json(__entry, &__json_plan, #name);
                let __entry = (&&#descriptor).register_other_parameter(__entry);
                #descriptor.register_provider_extractor(__entry)
            };
            #default
        });
        let argument = if let Some(lowered) = &lowered[index] {
            plan.markers.extend(lowered.marker.clone());
            lowered.argument(&local)
        } else {
            quote! { #local }
        };
        plan.arguments.push(argument);
    }
    Ok(plan)
}

/// Rust resolves provider aliases and associated outputs; the macro only chooses
/// whether the declared output is fallible and whether it includes cleanup.
struct ProviderOutput {
    declared: Type,
    success: Type,
    value: Type,
    error: Type,
    bounds: Vec<syn::WherePredicate>,
}

/// An unnamed implementation must expose its local self type directly for
/// Rust's orphan rules. Equality bounds below still verify the actual Result
/// contract; a user-defined type or misleading alias cannot change its meaning.
fn direct_result_types(declared: &Type) -> Option<(Type, Type)> {
    let Type::Path(path) = declared else {
        return None;
    };
    let segment = path.path.segments.last()?;
    if segment.ident != "Result" {
        return None;
    }
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    let mut arguments = arguments.args.iter();
    match (arguments.next(), arguments.next(), arguments.next()) {
        (Some(GenericArgument::Type(value)), Some(GenericArgument::Type(error)), None) => {
            Some((value.clone(), error.clone()))
        }
        _ => None,
    }
}

impl ProviderOutput {
    fn new(options: &Options, output: &ReturnType) -> syn::Result<Self> {
        let declared = match output {
            ReturnType::Type(_, ty) => ty.as_ref().clone(),
            ReturnType::Default if options.infallible => syn::parse_quote!(()),
            ReturnType::Default => {
                return Err(syn::Error::new_spanned(
                    output,
                    "return Result<Value, Error> (or an alias), or mark a plain-value provider with infallible",
                ));
            }
        };
        let mut bounds = Vec::<syn::WherePredicate>::new();
        let (success, error): (Type, Type) = if options.infallible {
            (
                declared.clone(),
                options
                    .error
                    .clone()
                    .unwrap_or_else(|| syn::parse_quote!(::core::convert::Infallible)),
            )
        } else if options.provider.is_none() {
            let (value, error) = direct_result_types(&declared).ok_or_else(|| {
                syn::Error::new_spanned(
                    &declared,
                    "use provider = Name for an aliased result; an unnamed provider must expose its local Value as Result<Value, Error> for Rust's orphan rules",
                )
            })?;
            bounds.push(syn::parse_quote!(#declared: fastapi_core::DependencyResult<Value = #value, Error = #error>));
            (value, error)
        } else {
            bounds.push(syn::parse_quote!(#declared: fastapi_core::DependencyResult));
            (
                syn::parse_quote!(<#declared as fastapi_core::DependencyResult>::Value),
                syn::parse_quote!(<#declared as fastapi_core::DependencyResult>::Error),
            )
        };
        let value = if options.cleanup && options.provider.is_none() {
            let Type::Tuple(pair) = &success else {
                return Err(syn::Error::new_spanned(
                    &success,
                    "use provider = Name for an aliased cleanup pair; an unnamed cleanup provider must expose (Value, Callback) directly",
                ));
            };
            if pair.elems.len() != 2 {
                return Err(syn::Error::new_spanned(
                    &success,
                    "cleanup providers must return a value and a cleanup callback as a pair",
                ));
            }
            let value = pair.elems[0].clone();
            bounds
                .push(syn::parse_quote!(#success: fastapi_core::DependencyCleanup<Value = #value>));
            value
        } else if options.cleanup {
            bounds.push(syn::parse_quote!(#success: fastapi_core::DependencyCleanup));
            syn::parse_quote!(<#success as fastapi_core::DependencyCleanup>::Value)
        } else {
            success.clone()
        };
        Ok(Self {
            declared,
            success,
            value,
            error,
            bounds,
        })
    }

    fn resolve(&self, call: TokenStream, options: &Options) -> TokenStream {
        let Self {
            declared, success, ..
        } = self;
        let value = if options.infallible {
            call
        } else {
            quote! { <#declared as fastapi_core::DependencyResult>::into_result(#call)? }
        };
        if options.cleanup {
            quote! { <#success as fastapi_core::DependencyCleanup>::into_cleanup(#value) }
        } else {
            value
        }
    }
}

/// Give every generic configuration an injectable identity even when the
/// resolved value omits it. Function-pointer markers impose no Clone/Send/Sync
/// requirements on configuration types which are never stored at runtime.
fn named_provider(
    function: &ItemFn,
    name: &syn::Ident,
    value: &Type,
    generics: &syn::Generics,
) -> TokenStream {
    let visibility = &function.vis;
    let doc = format!(
        "Dependency supplied by the `{}` function.",
        function.sig.ident
    );
    let cfg = function
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"));
    let cfg: Vec<_> = cfg.collect();
    let (impl_generics, type_generics, where_clause) = generics.split_for_impl();
    let mut clone_generics = generics.clone();
    clone_generics
        .make_where_clause()
        .predicates
        .push(syn::parse_quote!(#value: ::core::clone::Clone));
    let (clone_impl_generics, _, clone_where_clause) = clone_generics.split_for_impl();
    let (marker, initialize) = if generics.params.is_empty() {
        (TokenStream::new(), quote! { Self(value) })
    } else {
        let parameters = generics
            .params
            .iter()
            .filter_map(|parameter| match parameter {
                GenericParam::Type(parameter) => {
                    let name = &parameter.ident;
                    Some(quote! { *const #name })
                }
                GenericParam::Lifetime(parameter) => {
                    let lifetime = &parameter.lifetime;
                    Some(quote! { &#lifetime () })
                }
                GenericParam::Const(_) => None,
            });
        (
            quote! { , ::core::marker::PhantomData<fn() -> (#(#parameters,)*)> },
            quote! { Self(value, ::core::marker::PhantomData) },
        )
    };
    quote! {
        #(#cfg)*
        #[doc = #doc]
        #visibility struct #name #impl_generics (pub #value #marker) #where_clause;

        #(#cfg)*
        impl #impl_generics #name #type_generics #where_clause {
            /// Wrap a resolved value, for example when overriding this provider.
            #[must_use]
            pub fn from_value(value: #value) -> Self { #initialize }
        }

        #(#cfg)*
        impl #clone_impl_generics ::core::clone::Clone for #name #type_generics #clone_where_clause {
            fn clone(&self) -> Self { Self::from_value(::core::clone::Clone::clone(&self.0)) }
        }

        #(#cfg)*
        impl #impl_generics ::core::ops::Deref for #name #type_generics #where_clause {
            type Target = #value;

            fn deref(&self) -> &Self::Target { &self.0 }
        }
    }
}

/// Render setup or resolution without changing the source function's signature.
fn dependency_method(
    signature: &syn::Signature,
    output: &ProviderOutput,
    options: &Options,
    arguments: &[TokenStream],
    extraction: &[TokenStream],
) -> (TokenStream, TokenStream, TokenStream) {
    let name = &signature.ident;
    let await_call = signature.asyncness.map(|_| quote!(.await));
    // Explicit type and const arguments also support configuration parameters
    // which do not occur in either function inputs or its output. Lifetimes
    // remain inferred, including late-bound borrowed request lifetimes.
    let call_generics: Vec<_> = signature
        .generics
        .params
        .iter()
        .filter_map(|parameter| match parameter {
            GenericParam::Type(parameter) => Some(&parameter.ident),
            GenericParam::Const(parameter) => Some(&parameter.ident),
            GenericParam::Lifetime(_) => None,
        })
        .collect();
    let turbofish = (!call_generics.is_empty()).then(|| quote! { ::<#(#call_generics),*> });
    let call = output.resolve(
        quote! { #name #turbofish (#(#arguments),*) #await_call },
        options,
    );
    let wrap = if options.provider.is_some() {
        quote! { Self::from_value(value) }
    } else {
        quote! { value }
    };
    if options.cleanup {
        (
            quote! { fastapi_core::FromDependencyWithCleanup },
            quote! { type Value = Self; },
            quote! {
                async fn setup(
                    __ctx: &fastapi_core::RequestContext,
                    __req: &mut fastapi_core::Request,
                ) -> ::core::result::Result<(Self, ::core::option::Option<fastapi_core::CleanupFn>), Self::Error> {
                    #(#extraction)*
                    let (value, cleanup) = #call;
                    Ok((#wrap, cleanup))
                }
            },
        )
    } else {
        (
            quote! { fastapi_core::FromDependency },
            TokenStream::new(),
            quote! {
                async fn from_dependency(
                    __ctx: &fastapi_core::RequestContext,
                    __req: &mut fastapi_core::Request,
                ) -> ::core::result::Result<Self, Self::Error> {
                    #(#extraction)*
                    let value = #call;
                    Ok(#wrap)
                }
            },
        )
    }
}

/// Keep resolution and metadata bounds on the dependency implementation so
/// direct calls and value construction retain their original generic bounds.
fn dependency_impl_generics(
    provider_generics: &syn::Generics,
    output: &ProviderOutput,
    extractors: &[Type],
) -> syn::Generics {
    let (value, error) = (&output.value, &output.error);
    let mut dependency_generics = provider_generics.clone();
    let resolved_bounds: [syn::WherePredicate; 2] = [
        syn::parse_quote!(#value: ::core::clone::Clone + ::core::marker::Send + ::core::marker::Sync + 'static),
        syn::parse_quote!(#error: fastapi_core::IntoResponse + ::core::marker::Send + ::core::marker::Sync + 'static),
    ];
    dependency_generics
        .make_where_clause()
        .predicates
        .extend(resolved_bounds);
    for parameter in &provider_generics.params {
        match parameter {
            GenericParam::Type(parameter) => {
                let name = &parameter.ident;
                dependency_generics
                    .make_where_clause()
                    .predicates
                    .push(syn::parse_quote!(#name: 'static));
            }
            GenericParam::Lifetime(parameter) => {
                let lifetime = &parameter.lifetime;
                dependency_generics
                    .make_where_clause()
                    .predicates
                    .push(syn::parse_quote!(#lifetime: 'static));
            }
            GenericParam::Const(_) => {}
        }
    }
    for input in extractors {
        dependency_generics
            .make_where_clause()
            .predicates
            .push(syn::parse_quote!(<#input as fastapi_core::FromRequest>::Error: 'static));
    }
    dependency_generics
}

pub(crate) fn expand(options: Options, mut function: ItemFn) -> syn::Result<TokenStream> {
    let mut provider_args = function.sig.inputs.clone();
    crate::route::strip_parameter_sources(&mut function.sig.inputs);
    let signature = &function.sig;
    if !signature.generics.params.is_empty() && options.provider.is_none() {
        return Err(syn::Error::new_spanned(
            &signature.generics,
            "generic dependency providers require provider = Name so each configuration has a concrete cache identity; an associated result projection cannot constrain generic impl parameters",
        ));
    }
    let output = ProviderOutput::new(&options, &signature.output)?;
    let (value, error) = (&output.value, &output.error);
    let plan = provider_inputs(&mut provider_args, &signature.ident)?;
    let inputs = plan.registration();
    let ProviderInputs {
        extraction,
        arguments,
        markers,
        extractors,
        ..
    } = plan;

    let mut provider_generics = signature.generics.clone();
    if !output.bounds.is_empty() {
        provider_generics
            .make_where_clause()
            .predicates
            .extend(output.bounds.iter().cloned());
    }
    let (_, type_generics, _) = provider_generics.split_for_impl();
    let cfg: Vec<_> = function
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .collect();
    let (declaration, provider_type) = if let Some(provider) = &options.provider {
        (
            named_provider(&function, provider, value, &provider_generics),
            quote! { #provider #type_generics },
        )
    } else {
        (TokenStream::new(), quote! { #value })
    };
    let (provider_trait, associated, method) =
        dependency_method(signature, &output, &options, &arguments, &extraction);
    let dependency_generics = dependency_impl_generics(&provider_generics, &output, &extractors);
    let (dependency_impl_generics, _, dependency_where_clause) =
        dependency_generics.split_for_impl();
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
    fn path_provider_arguments_preserve_direct_calls_and_typed_metadata() {
        let function = syn::parse_quote! {
            fn load(
                #[path(alias = "item_id")] id: u64,
                #[path] tenant: String,
            ) -> Result<u64, PathExtractError> { Ok(id) }
        };
        let expanded = expand(syn::parse_str("provider = Item").unwrap(), function).unwrap();
        let syntax = syn::parse2::<syn::File>(expanded.clone()).unwrap();
        let syn::Item::Fn(original) = &syntax.items[0] else {
            panic!("original function")
        };
        assert_eq!(original.sig.ident, "load");
        assert_eq!(original.sig.inputs.len(), 2);
        for (argument, expected) in original
            .sig
            .inputs
            .iter()
            .zip(["id : u64", "tenant : String"])
        {
            let FnArg::Typed(parameter) = argument else {
                panic!("named input")
            };
            assert!(parameter.attrs.is_empty());
            assert_eq!(quote!(#parameter).to_string(), expected);
        }
        let expansion = expanded.to_string();
        assert_eq!(
            expansion
                .matches("impl fastapi_core :: extract :: PathName")
                .count(),
            2
        );
        assert!(expansion.contains("\"item_id\""));
        assert!(expansion.contains("\"tenant\""));
        assert!(expansion.contains("PathParam < u64"));
        assert!(expansion.contains("PathParam < String"));
        assert_eq!(
            expansion
                .matches("register_other_parameter (__entry)")
                .count(),
            2
        );
        assert!(expansion.contains("register_provider_extractor"));
        assert!(expansion.contains("load (__input_0 . into_inner () , __input_1 . into_inner ())"));
    }

    #[test]
    fn query_provider_defaults_preserve_signatures_and_skip_dynamic_metadata() {
        let function = syn::parse_quote! {
            fn paging(
                #[query(alias = "page-size", default = 20)] size: PageSize,
                #[query(default = next_cursor())] cursor: u64,
            ) -> Result<(PageSize, u64), QueryExtractError> { Ok((size, cursor)) }
        };
        let expanded = expand(syn::parse_str("provider = Paging").unwrap(), function).unwrap();
        let syntax = syn::parse2::<syn::File>(expanded.clone()).unwrap();
        let syn::Item::Fn(original) = &syntax.items[0] else {
            panic!("original function")
        };
        for (argument, expected) in original
            .sig
            .inputs
            .iter()
            .zip(["size : PageSize", "cursor : u64"])
        {
            let FnArg::Typed(parameter) = argument else {
                panic!("plain input")
            };
            assert!(parameter.attrs.is_empty());
            assert_eq!(quote!(#parameter).to_string(), expected);
        }
        let expansion = expanded.to_string();
        assert_eq!(expansion.matches("unwrap_or_else").count(), 2);
        assert_eq!(expansion.matches("query_param_default").count(), 1);
        assert_eq!(expansion.matches("next_cursor ()").count(), 1);
        assert!(expansion.contains("serde_json :: to_value :: < PageSize > (20)"));
        assert!(expansion.contains("Option < fastapi_core :: extract :: QueryParam < PageSize"));
        assert!(expansion.contains("register_provider_extractor"));
    }

    #[test]
    fn body_provider_annotations_preserve_direct_calls_and_share_json_fields() {
        let function = syn::parse_quote! {
            fn choose(
                #[body(alias = "payload", validate)] item: Option<Model>,
                Json(count): Json<u128>,
            ) -> Result<String, InputError> { unreachable!() }
        };
        let expanded = expand(syn::parse_str("provider = Choice").unwrap(), function).unwrap();
        let syntax = syn::parse2::<syn::File>(expanded.clone()).unwrap();
        let syn::Item::Fn(original) = &syntax.items[0] else {
            panic!("original function")
        };
        let FnArg::Typed(first) = &original.sig.inputs[0] else {
            panic!("named input")
        };
        assert!(first.attrs.is_empty());
        assert_eq!(quote!(#first).to_string(), "item : Option < Model >");
        let expansion = expanded.to_string();
        assert!(expansion.contains("JsonBodyPlan :: new"));
        assert!(expansion.contains("validated_body_parameter"));
        assert!(expansion.contains("PhantomData :: < Option < Model > >"));
        assert!(
            expansion
                .contains("register_provider_json (__entry , & __json_plan , Some (\"payload\"))")
        );
        assert!(
            expansion
                .contains("register_provider_json (__entry , & __json_plan , Some (\"count\"))")
        );
        assert!(!expansion.contains("ProviderParameterSchema"));
    }

    #[test]
    fn single_json_and_existing_form_providers_keep_whole_body_extraction() {
        for function in [
            syn::parse_quote! {
                fn value(#[body] input: Option<u32>) -> Result<Option<u32>, JsonExtractError> { Ok(input) }
            },
            syn::parse_quote! {
                fn value(first: Form<First>, second: Form<Second>) -> Result<String, FormExtractError> { unreachable!() }
            },
        ] {
            let expansion = expand(syn::parse_str("provider = Value").unwrap(), function)
                .unwrap()
                .to_string();
            assert!(expansion.contains("extract (__ctx , __req , & mut __json_state"));
            assert!(expansion.contains("register_provider_extractor"));
            assert!(!expansion.contains("JsonBodyFields"));
            assert!(!expansion.contains("NamedFormFields"));
        }
    }

    #[test]
    fn named_form_providers_select_fields_without_requiring_scalar_extractors() {
        let function = syn::parse_quote! {
            async fn value(
                #[form(alias = "tag")] tags: Vec<String>,
                #[form] count: Option<u32>,
            ) -> Result<String, FormExtractError> { unreachable!() }
        };
        let expanded = expand(syn::parse_str("provider = Value, cleanup").unwrap(), syn::parse_quote! {
            async fn value(#[form] count: u32) -> Result<(u32, CleanupFn), FormExtractError> { unreachable!() }
        }).unwrap();
        syn::parse2::<syn::File>(expanded).unwrap();
        let expansion = expand(syn::parse_str("provider = Value").unwrap(), function)
            .unwrap()
            .to_string();
        assert!(expansion.contains("NamedFormFields :: read"));
        assert!(expansion.contains("required :: < Vec < String > > (\"tag\")"));
        assert!(expansion.contains("optional :: < u32 > (\"count\")"));
        assert!(expansion.contains("register_provider_form_field (__entry , \"count\" , false)"));
        assert!(!expansion.contains("FromRequest"));
        assert!(!expansion.contains("ProviderParameterSchema"));
    }

    #[test]
    fn multipart_provider_reads_once_before_selecting_named_files_and_text() {
        let function = syn::parse_quote! {
            async fn gather(
                #[file(alias = "docs")] documents: Option<Vec<Vec<u8>>>,
                #[form(alias = "tag")] tags: Vec<String>,
                thumbnail: Option<UploadFile>,
            ) -> Result<(usize, CleanupFn), InputError> { unreachable!() }
        };
        let expanded = expand(
            syn::parse_str("provider = Gather, cleanup").unwrap(),
            function,
        )
        .unwrap();
        let syntax = syn::parse2::<syn::File>(expanded.clone()).unwrap();
        let syn::Item::Fn(original) = &syntax.items[0] else {
            panic!("original provider")
        };
        assert!(
            original
                .sig
                .inputs
                .iter()
                .all(|arg| { matches!(arg, FnArg::Typed(param) if param.attrs.is_empty()) })
        );
        let output = expanded.to_string();
        assert_eq!(output.matches("from_request_optional").count(), 1);
        assert_eq!(output.matches("provider_files_schema").count(), 1);
        assert!(output.contains(
            &quote! { provider_files_schema(&[("docs", true, false), ("thumbnail", false, false)], true) }
                .to_string()
        ));
        assert!(output.contains("register_provider_multipart_field (__entry , \"tag\" , true)"));
        let text = output.find("NamedFormFields :: from_multipart").unwrap();
        let file = output.find("MultipartFileField").unwrap();
        assert!(text < file);
        assert_eq!(output.matches("optional (& mut __multipart").count(), 2);
        assert!(!output.contains("register_provider_form_field"));
        assert!(!output.contains("ProviderParameterSchema"));
    }

    #[test]
    fn multipart_model_providers_preserve_wrapped_validation_and_register_files_once() {
        let models: [Type; 2] = [
            syn::parse_quote!(Form<Meta>),
            syn::parse_quote!(Valid<Form<Meta>>),
        ];
        for ty in models {
            let function = syn::parse_quote! {
                fn gather(fields: #ty, files: Vec<UploadFile>) -> Result<usize, InputError> {
                    unreachable!()
                }
            };
            let expanded = expand(syn::parse_str("provider = Gather").unwrap(), function).unwrap();
            syn::parse2::<syn::File>(expanded.clone()).unwrap();
            let output = expanded.to_string();
            assert!(output.contains("from_request (__ctx , __req)"));
            assert!(
                output.contains(
                    &quote! { <#ty as fastapi_core::extract::MultipartTextFields>::from_multipart }
                        .to_string()
                )
            );
            assert!(output.contains(&quote! { validation_error_schema::<#ty>() }.to_string()));
            assert!(output.contains("PhantomData :: < Meta >"));
            assert!(output.contains(
                &quote! { register_provider_multipart_model(__entry, &[("files", true, true)]) }
                    .to_string()
            ));
            assert!(!output.contains("provider_files_schema"));
            assert!(!output.contains("register_provider_parameter"));
        }
    }

    #[test]
    fn dependency_bodies_share_route_conflict_diagnostics() {
        for (inputs, message) in [
            (
                syn::parse_quote! { #[body(alias = "same")] a: u32, #[body] same: String },
                "declared more than once",
            ),
            (
                syn::parse_quote! { first: Json<u32>, second: Form<Model> },
                "multiple body parameters",
            ),
            (
                syn::parse_quote! { #[form] first: u32, second: Json<Model> },
                "one form declaration style",
            ),
            (
                syn::parse_quote! { #[query] #[form] first: u32 },
                "choose one parameter source",
            ),
            (
                syn::parse_quote! { #[form(alias = "same")] first: String, #[form] same: u32 },
                "duplicate form field",
            ),
            (
                syn::parse_quote! { #[file] upload: String },
                "#[file] expects UploadFile or Vec<u8>",
            ),
            (
                syn::parse_quote! { #[file] upload: Vec<u8>, #[form(alias = "upload")] label: String },
                "duplicate form field",
            ),
            (
                syn::parse_quote! { upload: UploadFile, data: Json<Model> },
                "named uploads can share",
            ),
            (
                syn::parse_quote! { stream: MultipartStream, files: Vec<UploadFile> },
                "named uploads can share",
            ),
            (
                syn::parse_quote! { first: Form<A>, files: Vec<UploadFile>, second: Valid<Form<B>> },
                "use one Form model",
            ),
        ] {
            let mut inputs = inputs;
            let error = provider_inputs(&mut inputs, &syn::parse_quote!(provider))
                .err()
                .expect("invalid provider inputs");
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn typed_provider_outputs_accept_aliases_and_leave_pair_validation_to_rust() {
        for (options, function) in [
            (
                "provider = AliasedValue",
                syn::parse_quote! { fn value() -> AppReply { unreachable!() } },
            ),
            (
                "provider = Lease, cleanup",
                syn::parse_quote! { fn lease() -> LeaseReply { unreachable!() } },
            ),
            (
                "provider = Lease, cleanup, infallible",
                syn::parse_quote! { fn lease() -> LeasePair { unreachable!() } },
            ),
        ] {
            let expansion = expand(syn::parse_str(options).unwrap(), function).unwrap();
            syn::parse2::<syn::File>(expansion).unwrap();
        }
        assert!(syn::parse_str::<Options>("cleanup, cleanup").is_err());
        assert!(syn::parse_str::<Options>("provider = A, provider = B").is_err());
        assert!(syn::parse_str::<Options>("infallible, infallible").is_err());
        assert!(syn::parse_str::<Options>("error = Error").is_err());
        assert!(syn::parse_str::<Options>("infallible, error = A, error = B").is_err());
    }

    #[test]
    fn generic_providers_require_an_explicit_identity_and_preserve_direct_functions() {
        let function: ItemFn = syn::parse_quote! {
            fn limit<T: Limits, const N: usize>(request: &Request) -> Reply {
                Ok(T::limit() + N)
            }
        };
        let error = expand(Options::default(), function.clone()).unwrap_err();
        assert!(error.to_string().contains("provider = Name"));
        let expanded = expand(
            syn::parse_str("provider = Limit").unwrap(),
            function.clone(),
        )
        .unwrap();
        let syntax = syn::parse2::<syn::File>(expanded).unwrap();
        let syn::Item::Fn(original) = &syntax.items[0] else {
            panic!("original function")
        };
        assert_eq!(quote!(#original).to_string(), quote!(#function).to_string());
    }

    #[test]
    fn unnamed_provider_aliases_request_a_nominal_self_type() {
        for (options, function) in [
            (
                "",
                syn::parse_quote! { fn value() -> Reply { unreachable!() } },
            ),
            (
                "cleanup",
                syn::parse_quote! { fn value() -> Result<LeasePair, Error> { unreachable!() } },
            ),
        ] {
            let error = expand(syn::parse_str(options).unwrap(), function).unwrap_err();
            assert!(error.to_string().contains("provider = Name"));
        }
    }

    #[test]
    fn infallible_providers_allow_unit_or_an_explicit_extraction_error() {
        for (options, function) in [
            (
                "provider = Guard, infallible",
                syn::parse_quote! { fn guard(request: &Request) {} },
            ),
            (
                "provider = Limit, infallible, error = QueryExtractError",
                syn::parse_quote! { fn limit(#[query] limit: u32) -> u32 { limit } },
            ),
        ] {
            let expansion = expand(syn::parse_str(options).unwrap(), function).unwrap();
            syn::parse2::<syn::File>(expansion).unwrap();
        }
    }
}
