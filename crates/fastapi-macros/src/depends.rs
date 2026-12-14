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

#[derive(Default)]
struct ProviderInputs {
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
    let json_fields = crate::route::provider_json_body_parameters(inputs)?;
    let form = crate::route::form_inputs(inputs)?;
    let json_required = json_fields.iter().any(|field| field.info.required);
    let mut plan = ProviderInputs::default();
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
        plan.extractors.push(ty.clone());
        if let Some(field) = json_fields.iter().find(|field| field.index == index) {
            plan.field_schema = true;
            if json_fields
                .first()
                .is_some_and(|first| first.index == index)
            {
                plan.extraction.push(quote! {
                    let mut __json_fields = fastapi_core::extract::JsonBodyFields::from_request(
                        __ctx, __req, #json_required,
                    ).await?;
                });
            }
            let (name, model, required) = (&field.name, &field.info.ty, field.info.required);
            plan.extraction.push(quote! {
                let #local: #ty = __json_fields.take::<#ty>(#name)?;
            });
            plan.metadata.push(quote! {
                let __entry = (&&::core::marker::PhantomData::<#model>)
                    .register_provider_json_field(__entry, #name, #required);
            });
        } else {
            plan.parameter_schema = true;
            let default = lowered[index].as_ref().and_then(|input| input.default_schema.as_ref());
            plan.extraction.push(quote! {
                let #local = <#ty as fastapi_core::FromRequest>::from_request(__ctx, __req).await?;
            });
            plan.metadata.push(quote! {
                let __entry = (&&::core::marker::PhantomData::<#ty>)
                    .register_provider_parameter(__entry);
                #default
                let __entry = __entry.dependency_input_schema::<#ty>();
            });
        }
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

pub(crate) fn expand(options: Options, mut function: ItemFn) -> syn::Result<TokenStream> {
    let mut provider_args = function.sig.inputs.clone();
    crate::route::strip_parameter_sources(&mut function.sig.inputs);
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

    let ProviderInputs {
        extraction,
        metadata,
        arguments,
        markers,
        extractors,
        parameter_schema,
        field_schema,
    } = provider_inputs(&mut provider_args, &signature.ident)?;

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
    let parameter_schema = parameter_schema.then(|| {
        quote! {
            use fastapi_core::app::ProviderParameterSchema as _;
        }
    });
    let field_schema = field_schema.then(|| {
        quote! {
            use fastapi_core::app::ProviderBodyFieldSchema as _;
        }
    });
    let inputs = (!metadata.is_empty()).then(|| quote! {
        fn register_dependency_inputs(__entry: fastapi_core::RouteEntry) -> fastapi_core::RouteEntry {
            #parameter_schema
            #field_schema
            #(#metadata)*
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
    for input in &extractors {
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
                .matches("register_provider_parameter (__entry)")
                .count(),
            2
        );
        assert!(expansion.contains("dependency_input_schema"));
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
        assert!(expansion.contains("dependency_input_schema"));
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
        assert!(expansion.contains("JsonBodyFields :: from_request"));
        assert!(
            expansion.contains(
                "take :: < :: core :: option :: Option < fastapi_core :: extract :: Valid"
            )
        );
        assert!(expansion.contains("PhantomData :: < Model >"));
        assert!(expansion.contains("register_provider_json_field (__entry , \"payload\" , false)"));
        assert!(expansion.contains("register_provider_json_field (__entry , \"count\" , true)"));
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
            assert!(expansion.contains("FromRequest > :: from_request"));
            assert!(expansion.contains("register_provider_parameter"));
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
