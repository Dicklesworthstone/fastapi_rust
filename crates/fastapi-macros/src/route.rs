//! Route attribute macro implementation.
//!
//! Provides compile-time validation that:
//! - Handler function is async
//! - All parameters implement FromRequest
//! - Return type implements IntoResponse
//! - Type compatibility between route and handler
//!
//! Path binding contracts are checked when the application is built, after
//! router prefixes and the complete dependency graph are available.

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use syn::ext::IdentExt;
use syn::{
    FnArg, GenericArgument, ItemFn, LitStr, PathArguments, ReturnType, Token, Type, parse::Parse,
    parse::ParseStream, parse_macro_input, punctuated::Punctuated,
};

/// A declared response type for OpenAPI documentation.
struct ResponseDecl {
    /// HTTP status code (e.g., 200, 201, 404).
    status: u16,
    /// The response type name.
    type_name: String,
    /// The full type path for compile-time checking.
    type_path: Type,
    /// Optional description for the response.
    description: Option<String>,
}

/// A flat field list uses the per-model include/exclude rules, including for
/// root collections. A selector expression can target nested fields or indices.
enum ModelFields {
    Flat(Vec<LitStr>),
    Selection(Box<syn::Expr>),
}

impl Parse for ModelFields {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(syn::token::Bracket) {
            let fields;
            syn::bracketed!(fields in input);
            let names = Punctuated::<LitStr, Token![,]>::parse_terminated(&fields)?;
            Ok(Self::Flat(names.into_iter().collect()))
        } else {
            Ok(Self::Selection(Box::new(input.parse()?)))
        }
    }
}

impl ModelFields {
    fn configure(&self, option: &str) -> proc_macro2::TokenStream {
        match self {
            Self::Flat(names) => {
                let method = quote::format_ident!("{option}");
                quote! {
                    .#method(::std::collections::HashSet::from([#(::std::string::String::from(#names)),*]))
                }
            }
            Self::Selection(value) => {
                let method = quote::format_ident!("{option}_selection");
                quote! { .#method(#value) }
            }
        }
    }
}

/// Parsed route attributes from `#[get("/path", summary = "...", ...)]`.
struct RouteAttrs {
    /// The route path (required).
    path: LitStr,
    /// OpenAPI summary (short description).
    summary: Option<String>,
    /// OpenAPI description (detailed explanation).
    description: Option<String>,
    /// Custom operation ID.
    operation_id: Option<String>,
    /// Tags for grouping routes.
    tags: Vec<String>,
    /// Whether the route is deprecated.
    deprecated: bool,
    /// Default status for successfully converted handler values.
    status_code: Option<u16>,
    /// Public JSON model used to project and validate the successful result.
    response_model: Option<Type>,
    response_model_include: Option<ModelFields>,
    response_model_exclude: Option<ModelFields>,
    response_model_exclude_none: Option<bool>,
    response_model_by_alias: Option<bool>,
    response_model_exclude_defaults: Option<bool>,
    /// Declared response types for compile-time checking and OpenAPI.
    responses: Vec<ResponseDecl>,
}

impl Parse for RouteAttrs {
    #[allow(clippy::too_many_lines)]
    fn parse(input: ParseStream) -> syn::Result<Self> {
        // First argument must be the path string
        let path: LitStr = input.parse()?;
        fastapi_router::validate_route_path(&path.value())
            .map_err(|error| syn::Error::new(path.span(), error.to_string()))?;

        let mut attrs = RouteAttrs {
            path,
            summary: None,
            description: None,
            operation_id: None,
            tags: Vec::new(),
            deprecated: false,
            status_code: None,
            response_model: None,
            response_model_include: None,
            response_model_exclude: None,
            response_model_exclude_none: None,
            response_model_by_alias: None,
            response_model_exclude_defaults: None,
            responses: Vec::new(),
        };

        // Parse optional comma-separated key=value pairs
        while input.peek(Token![,]) {
            input.parse::<Token![,]>()?;

            // Handle trailing comma
            if input.is_empty() {
                break;
            }

            let ident: syn::Ident = input.parse()?;
            let ident_str = ident.to_string();

            match ident_str.as_str() {
                "deprecated" => {
                    // `deprecated` is a flag, no value needed
                    attrs.deprecated = true;
                }
                "response_model" => {
                    input.parse::<Token![=]>()?;
                    if attrs.response_model.replace(input.parse()?).is_some() {
                        return Err(syn::Error::new(ident.span(), "duplicate response_model"));
                    }
                }
                "response_model_include" | "response_model_exclude" => {
                    input.parse::<Token![=]>()?;
                    let target = if ident_str == "response_model_include" {
                        &mut attrs.response_model_include
                    } else {
                        &mut attrs.response_model_exclude
                    };
                    if target.replace(input.parse()?).is_some() {
                        return Err(syn::Error::new(ident.span(), format!("duplicate {ident}")));
                    }
                }
                "response_model_exclude_none"
                | "response_model_by_alias"
                | "response_model_exclude_defaults" => {
                    let enabled = if input.peek(Token![=]) {
                        input.parse::<Token![=]>()?;
                        input.parse::<syn::LitBool>()?.value
                    } else {
                        true
                    };
                    let target = match ident_str.as_str() {
                        "response_model_by_alias" => &mut attrs.response_model_by_alias,
                        "response_model_exclude_defaults" => {
                            &mut attrs.response_model_exclude_defaults
                        }
                        _ => &mut attrs.response_model_exclude_none,
                    };
                    if target.replace(enabled).is_some() {
                        return Err(syn::Error::new(ident.span(), format!("duplicate {ident}")));
                    }
                }
                "status_code" => {
                    input.parse::<Token![=]>()?;
                    let value: syn::LitInt = input.parse()?;
                    let status: u16 = value.base10_parse()?;
                    if !(200..=599).contains(&status) {
                        return Err(syn::Error::new(
                            value.span(),
                            "status_code must be a final HTTP response code between 200 and 599",
                        ));
                    }
                    if attrs.status_code.replace(status).is_some() {
                        return Err(syn::Error::new(
                            ident.span(),
                            "status_code may only be specified once",
                        ));
                    }
                }
                "summary" | "description" | "operation_id" => {
                    input.parse::<Token![=]>()?;
                    let value: LitStr = input.parse()?;
                    match ident_str.as_str() {
                        "summary" => attrs.summary = Some(value.value()),
                        "description" => attrs.description = Some(value.value()),
                        "operation_id" => attrs.operation_id = Some(value.value()),
                        _ => unreachable!(),
                    }
                }
                "tags" => {
                    input.parse::<Token![=]>()?;
                    // Parse as either a single string or an array of strings
                    if input.peek(syn::token::Bracket) {
                        let content;
                        syn::bracketed!(content in input);
                        let tags: Punctuated<LitStr, Token![,]> =
                            Punctuated::parse_terminated(&content)?;
                        attrs.tags = tags.into_iter().map(|s| s.value()).collect();
                    } else {
                        let tag: LitStr = input.parse()?;
                        attrs.tags.push(tag.value());
                    }
                }
                "response" => {
                    // Parse response(status, Type) or response(status, Type, "description")
                    let content;
                    syn::parenthesized!(content in input);

                    // Parse status code
                    let status_lit: syn::LitInt = content.parse()?;
                    let status: u16 = status_lit.base10_parse().map_err(|_| {
                        syn::Error::new(status_lit.span(), "expected HTTP status code (e.g., 200)")
                    })?;

                    content.parse::<Token![,]>()?;

                    // Parse the response type
                    let type_path: Type = content.parse()?;
                    let type_name = extract_type_name(&type_path);

                    // Parse optional description
                    let description = if content.peek(Token![,]) {
                        content.parse::<Token![,]>()?;
                        let desc: LitStr = content.parse()?;
                        Some(desc.value())
                    } else {
                        None
                    };

                    attrs.responses.push(ResponseDecl {
                        status,
                        type_name,
                        type_path,
                        description,
                    });
                }
                _ => {
                    return Err(syn::Error::new(
                        ident.span(),
                        format!(
                            "unknown route attribute `{ident_str}`.\n\
                             Valid attributes: summary, description, operation_id, tags, deprecated, status_code, response_model, response_model_include, response_model_exclude, response_model_exclude_none, response_model_by_alias, response_model_exclude_defaults, response"
                        ),
                    ));
                }
            }
        }

        if attrs.response_model.is_none()
            && (attrs.response_model_include.is_some()
                || attrs.response_model_exclude.is_some()
                || attrs.response_model_exclude_none.is_some()
                || attrs.response_model_by_alias.is_some()
                || attrs.response_model_exclude_defaults.is_some())
        {
            return Err(syn::Error::new(
                attrs.path.span(),
                "response projection options require an explicit response_model",
            ));
        }
        Ok(attrs)
    }
}

/// Extract path parameter names from a route pattern.
///
/// Examples:
/// - "/users/{id}" -> ["id"]
/// - "/users/{user_id}/posts/{post_id}" -> ["user_id", "post_id"]
/// - "/items/{id:int}" -> ["id"]
fn extract_path_params(path: &str) -> Vec<String> {
    let mut params = Vec::new();

    for segment in path.split('/').filter(|s| !s.is_empty()) {
        if segment.starts_with('{') && segment.ends_with('}') {
            let inner = &segment[1..segment.len() - 1];
            // Handle type hints like {id:int}
            let name = if let Some(pos) = inner.find(':') {
                &inner[..pos]
            } else {
                inner
            };
            params.push(name.strip_prefix('*').unwrap_or(name).to_string());
        }
    }

    params
}

/// Check if a type is a Path extractor and extract its inner type.
fn is_path_extractor(ty: &Type) -> bool {
    path_inner_type(ty).is_some()
}

/// Read through wrappers that preserve an extractor's request source.
///
/// Optional extraction changes requiredness; validation does not. Keep this
/// shared by signature checks and schema generation so adding validation cannot
/// make a path disappear or a JSON body lose its documentation.
fn unwrap_extractor(mut ty: &Type) -> (&Type, bool) {
    let mut required = true;
    loop {
        if let Some(inner) = generic_types(ty, "Option").and_then(|types| types.first().copied()) {
            required = false;
            ty = inner;
        } else if let Some(inner) =
            generic_types(ty, "Valid").and_then(|types| types.first().copied())
        {
            ty = inner;
        } else {
            return (ty, required);
        }
    }
}

/// Read a Path model, including optional and validated extractor wrappers.
fn path_inner_type(ty: &Type) -> Option<&Type> {
    let (extractor, _) = unwrap_extractor(ty);
    generic_types(extractor, "Path").and_then(|types| types.first().copied())
}

/// Analyze function arguments to find Path extractors.
///
/// Returns the count of Path extractors found.
fn count_path_extractors(inputs: &syn::punctuated::Punctuated<FnArg, syn::token::Comma>) -> usize {
    inputs
        .iter()
        .filter(|arg| {
            if let FnArg::Typed(pat_type) = arg {
                is_path_extractor(&pat_type.ty)
            } else {
                false
            }
        })
        .count()
}

/// Count tuple elements in a Path<(T1, T2, ...)> type.
fn count_tuple_elements(ty: &Type) -> Option<usize> {
    let Type::Tuple(tuple) = path_inner_type(ty)? else {
        return None;
    };
    Some(tuple.elems.len())
}

/// Check if a type is one of the context types that don't require FromRequest.
/// These are: &Cx, &RequestContext, &mut Request
fn is_context_type(ty: &Type) -> bool {
    if let Type::Reference(ref_type) = ty
        && let Type::Path(type_path) = &*ref_type.elem
        && let Some(segment) = type_path.path.segments.last()
    {
        let name = segment.ident.to_string();
        return matches!(name.as_str(), "Cx" | "RequestContext" | "Request");
    }
    false
}

fn is_mut_request_ref(ty: &Type) -> bool {
    let Type::Reference(ref_type) = ty else {
        return false;
    };
    if ref_type.mutability.is_none() {
        return false;
    }
    let Type::Path(type_path) = &*ref_type.elem else {
        return false;
    };
    let Some(segment) = type_path.path.segments.last() else {
        return false;
    };
    segment.ident == "Request"
}

/// Extract the type from a function argument, excluding pattern binding.
fn extract_param_type(arg: &FnArg) -> Option<&Type> {
    match arg {
        FnArg::Typed(pat_type) => Some(&pat_type.ty),
        FnArg::Receiver(_) => None, // `self` parameter
    }
}

/// Extract types from function arguments that should implement FromRequest.
/// Excludes context types (&Cx, &RequestContext) which are handled specially.
fn get_extractable_types<'a>(
    inputs: &'a syn::punctuated::Punctuated<FnArg, syn::token::Comma>,
    scalars: &[Option<ScalarParameter<'_>>],
) -> Vec<&'a Type> {
    inputs
        .iter()
        .zip(scalars)
        .filter_map(|(arg, scalar)| {
            let ty = extract_param_type(arg)?;
            // Skip reference types (context types like &Cx, &RequestContext)
            if has_form_source(arg) || matches!(arg, FnArg::Typed(param) if param.attrs.iter().any(|a| a.path().is_ident("file") || a.path().is_ident("body"))) || scalar.is_some() || is_context_type(ty) || upload_type(ty).is_some() {
                return None;
            }
            Some(ty)
        })
        .collect()
}

/// A plain Rust scalar is selected by binding name. Wrappers and custom
/// extractors continue to control their own request source.
struct ScalarParameter<'a> {
    ty: &'a Type,
    name: String,
    required: bool,
    // Named query extraction and OpenAPI both use the same QueryName marker.
    query_key: Option<syn::Ident>,
}

fn scalar_parameters<'a>(
    inputs: &'a Punctuated<FnArg, Token![,]>,
    path_names: &[String],
) -> syn::Result<Vec<Option<ScalarParameter<'a>>>> {
    inputs
        .iter()
        .enumerate()
        .map(|(index, arg)| {
            if has_form_source(arg) || matches!(arg, FnArg::Typed(param) if param.attrs.iter().any(|a| a.path().is_ident("body"))) {
                return Ok(None);
            }
            let FnArg::Typed(parameter) = arg else {
                return Ok(None);
            };
            let optional =
                generic_types(&parameter.ty, "Option").and_then(|args| args.first().copied());
            let ty = optional.unwrap_or(&parameter.ty);
            let Type::Path(path) = ty else {
                return Ok(None);
            };
            if path.qself.is_some() {
                return Ok(None);
            }
            let mut segments = path.path.segments.iter();
            let Some(last) = segments.next_back() else {
                return Ok(None);
            };
            if !matches!(last.arguments, PathArguments::None) {
                return Ok(None);
            }
            let prefix: Vec<_> = segments.map(|seg| seg.ident.to_string()).collect();
            let scalar = match last.ident.to_string().as_str() {
                "String" => {
                    prefix.is_empty()
                        || prefix == ["std", "string"]
                        || prefix == ["alloc", "string"]
                }
                "bool" | "char" | "u8" | "u16" | "u32" | "u64" | "u128" | "usize" | "i8"
                | "i16" | "i32" | "i64" | "i128" | "isize" | "f32" | "f64" => {
                    prefix.is_empty()
                        || prefix == ["std", "primitive"]
                        || prefix == ["core", "primitive"]
                }
                _ => false,
            };
            if !scalar {
                return Ok(None);
            }
            let syn::Pat::Ident(binding) = &*parameter.pat else {
                return Err(syn::Error::new_spanned(
                    &parameter.pat,
                    "give each scalar argument its path or query parameter name",
                ));
            };
            let name = binding.ident.unraw().to_string();
            let is_path = path_names.contains(&name);
            if is_path && optional.is_some() {
                return Err(syn::Error::new_spanned(
                    &parameter.ty,
                    "a path parameter is required; remove Option from the scalar type",
                ));
            }
            Ok(Some(ScalarParameter {
                name,
                ty,
                required: optional.is_none(),
                query_key: (!is_path).then(|| quote::format_ident!("__FastapiQueryKey{index}")),
            }))
        })
        .collect()
}

/// Read type arguments while preserving qualification and nested generic types.
fn generic_types<'a>(ty: &'a Type, name: &str) -> Option<Vec<&'a Type>> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != name {
        return None;
    }
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    Some(
        arguments
            .args
            .iter()
            .filter_map(|argument| {
                if let GenericArgument::Type(ty) = argument {
                    Some(ty)
                } else {
                    None
                }
            })
            .collect(),
    )
}

const MULTIPART_CONTENT_TYPE: &str = "multipart/form-data";

fn plain_type(ty: &Type, name: &str) -> bool {
    matches!(ty, Type::Path(path) if path.path.segments.last().is_some_and(|last| {
        last.ident == name && matches!(last.arguments, PathArguments::None)
    }))
}

/// File bindings use the Rust parameter name as their multipart field name.
pub(super) struct UploadParameter<'a> {
    pub(super) index: usize,
    name: String,
    present_ty: &'a Type,
    required: bool,
    multiple: bool,
}

impl UploadParameter<'_> {
    pub(super) fn extract(&self) -> proc_macro2::TokenStream {
        let name = &self.name;
        let present_ty = self.present_ty;
        let select = if self.required {
            quote! { required }
        } else {
            quote! { optional }
        };
        quote! {
            <#present_ty as fastapi_core::multipart::MultipartFileField>::#select(&mut __multipart, #name)
        }
    }
}

fn upload_type(ty: &Type) -> Option<(&Type, bool, bool)> {
    let optional = generic_types(ty, "Option").and_then(|types| types.first().copied());
    let present = optional.unwrap_or(ty);
    let list = generic_types(present, "Vec").and_then(|types| types.first().copied());
    plain_type(list.unwrap_or(present), "UploadFile").then_some((
        present,
        optional.is_none(),
        list.is_some(),
    ))
}

fn file_bytes_type(ty: &Type) -> Option<(&Type, bool, bool)> {
    let optional = generic_types(ty, "Option").and_then(|types| types.first().copied());
    let present = optional.unwrap_or(ty);
    let item = generic_types(present, "Vec")?.first().copied()?;
    if plain_type(item, "u8") {
        Some((present, optional.is_none(), false))
    } else {
        let byte = generic_types(item, "Vec")?.first().copied()?;
        plain_type(byte, "u8").then_some((present, optional.is_none(), true))
    }
}

fn upload_parameters(
    inputs: &Punctuated<FnArg, Token![,]>,
) -> syn::Result<Vec<UploadParameter<'_>>> {
    let mut files = Vec::<UploadParameter>::new();
    for (index, arg) in inputs.iter().enumerate() {
        let FnArg::Typed(param) = arg else { continue };
        let mut attrs = param.attrs.iter().filter(|a| a.path().is_ident("file"));
        let source = attrs.next();
        let shape = if let Some(source) = source {
            if attrs.next().is_some()
                || param.attrs.iter().any(|a| {
                    is_named_input(a) || a.path().is_ident("body") || a.path().is_ident("form")
                })
            {
                return Err(syn::Error::new_spanned(
                    source,
                    "choose one parameter source",
                ));
            }
            Some(upload_type(&param.ty).or_else(|| file_bytes_type(&param.ty))
                .ok_or_else(|| syn::Error::new_spanned(&param.ty,
                    "#[file] expects UploadFile or Vec<u8>, optionally repeated or wrapped in Option"))?)
        } else {
            upload_type(&param.ty)
        };
        let Some((present_ty, required, multiple)) = shape else {
            continue;
        };
        let name = if let Some(source) = source {
            parameter_wire_name(param, source)?
        } else if let syn::Pat::Ident(binding) = &*param.pat {
            binding.ident.unraw().to_string()
        } else {
            return Err(syn::Error::new_spanned(
                &param.pat,
                "give each uploaded file parameter its multipart field name",
            ));
        };
        if files.iter().any(|file| file.name == name) {
            return Err(syn::Error::new_spanned(
                param,
                format!("duplicate multipart file field '{name}'"),
            ));
        }
        files.push(UploadParameter {
            index,
            name,
            present_ty,
            required,
            multiple,
        });
    }
    Ok(files)
}

/// Each annotated text argument consumes one property of the shared form.
pub(super) struct FormParameter<'a> {
    pub(super) index: usize,
    pub(super) name: String,
    pub(super) value: &'a Type,
    pub(super) required: bool,
}

fn has_form_source(arg: &FnArg) -> bool {
    matches!(arg, FnArg::Typed(arg) if arg.attrs.iter().any(|a| a.path().is_ident("form")))
}

fn form_parameters<'a>(
    inputs: &'a Punctuated<FnArg, Token![,]>,
    files: &[UploadParameter<'_>],
) -> syn::Result<Vec<FormParameter<'a>>> {
    let mut fields = Vec::<FormParameter>::new();
    for (index, arg) in inputs.iter().enumerate() {
        let FnArg::Typed(param) = arg else { continue };
        let mut attrs = param.attrs.iter().filter(|a| a.path().is_ident("form"));
        let Some(source) = attrs.next() else { continue };
        if attrs.next().is_some()
            || param
                .attrs
                .iter()
                .any(|a| is_named_input(a) || a.path().is_ident("body"))
        {
            return Err(syn::Error::new_spanned(
                source,
                "choose one parameter source",
            ));
        }
        if extract_body_info(&param.ty).is_some() || upload_type(&param.ty).is_some() {
            return Err(syn::Error::new_spanned(
                &param.ty,
                "#[form] expects a text field value",
            ));
        }
        let name = parameter_wire_name(param, source)?;
        if name.ends_with("[]") {
            return Err(syn::Error::new_spanned(
                source,
                "use the base form field name without a [] suffix",
            ));
        }
        if files.iter().any(|f| f.name == name) || fields.iter().any(|f| f.name == name) {
            return Err(syn::Error::new_spanned(
                param,
                format!("duplicate form field '{name}'"),
            ));
        }
        let optional = generic_types(&param.ty, "Option").and_then(|args| args.first().copied());
        fields.push(FormParameter {
            index,
            name,
            value: optional.unwrap_or(&param.ty),
            required: optional.is_none(),
        });
    }
    if !fields.is_empty()
        && let Some(ty) = inputs
            .iter()
            .filter_map(extract_param_type)
            .find(|ty| extract_body_info(ty).is_some())
    {
        return Err(syn::Error::new_spanned(
            ty,
            "named form fields can share a body with uploaded files; use one form declaration style",
        ));
    }
    Ok(fields)
}

/// A handler or provider reads the form at its first participating argument.
/// Named text fields must see the form before any file binding removes parts.
pub(super) struct FormInputs<'a> {
    pub(super) files: Vec<UploadParameter<'a>>,
    pub(super) fields: Vec<FormParameter<'a>>,
    pub(super) model: Option<(usize, &'a Type)>,
    pub(super) first: Option<usize>,
    pub(super) required: bool,
}

pub(super) fn form_inputs(inputs: &Punctuated<FnArg, Token![,]>) -> syn::Result<FormInputs<'_>> {
    let files = upload_parameters(inputs)?;
    let fields = form_parameters(inputs, &files)?;
    let mut model = None;
    if !files.is_empty() {
        for (index, arg) in inputs.iter().enumerate() {
            let Some(ty) = extract_param_type(arg) else {
                continue;
            };
            if extract_body_info(ty).is_none() {
                continue;
            }
            let extractor = generic_types(ty, "Valid")
                .and_then(|types| types.first().copied())
                .unwrap_or(ty);
            let Some(inner) =
                generic_types(extractor, "Form").and_then(|types| types.first().copied())
            else {
                return Err(syn::Error::new_spanned(
                    ty,
                    "named uploads can share a multipart body with Form<T> or Valid<Form<T>>",
                ));
            };
            if model.replace((index, inner)).is_some() {
                return Err(syn::Error::new_spanned(
                    ty,
                    "use one Form model containing all the multipart text fields",
                ));
            }
        }
    }
    let first = [
        files.first().map(|file| file.index),
        fields.first().map(|field| field.index),
        model.map(|(index, _)| index),
    ]
    .into_iter()
    .flatten()
    .min();
    let required = model.is_some()
        || fields.iter().any(|field| field.required)
        || files.iter().any(|file| file.required);
    Ok(FormInputs {
        files,
        fields,
        model,
        first,
        required,
    })
}

impl FormInputs<'_> {
    pub(super) fn file_schema(&self) -> proc_macro2::TokenStream {
        let files = self.files.iter().map(|file| {
            let (name, multiple, required) = (&file.name, file.multiple, file.required);
            quote! { (#name, #multiple, #required) }
        });
        quote! { &[#(#files),*] }
    }

    pub(super) fn read_multipart(
        &self,
        args: &proc_macro2::TokenStream,
    ) -> proc_macro2::TokenStream {
        let form = quote! { <fastapi_core::MultipartForm as fastapi_core::FromRequest> };
        if self.model.is_some() {
            quote! { #form::from_request(#args).await }
        } else {
            // Absence is checked by each binding so missing fields retain their names.
            quote! {
                #form::from_request_optional(#args).await
                    .map(|form| form.unwrap_or_else(fastapi_core::MultipartForm::new))
            }
        }
    }

    pub(super) fn read_fields(&self, args: &proc_macro2::TokenStream) -> proc_macro2::TokenStream {
        if self.files.is_empty() {
            quote! { fastapi_core::extract::NamedFormFields::read(#args).await }
        } else {
            let names = self.files.iter().map(|file| &file.name);
            quote! {
                fastapi_core::extract::NamedFormFields::from_multipart(&__multipart, &[#(#names),*])
            }
        }
    }

    pub(super) fn read_model(&self, ty: &Type) -> proc_macro2::TokenStream {
        let names = self.files.iter().map(|file| &file.name);
        quote! {
            <#ty as fastapi_core::extract::MultipartTextFields>::from_multipart(
                &__multipart, &[#(#names),*]
            )
        }
    }
}

/// Body extractor information for OpenAPI request body generation.
pub(super) struct BodyExtractorInfo {
    /// The inner type name (e.g., "CreateUser" from Json<CreateUser>).
    type_name: String,
    /// The complete inner type, preserving generic arguments and qualification.
    pub(super) ty: Type,
    /// The content type (e.g., "application/json").
    content_type: &'static str,
    /// Whether the body is required (not Option<Json<T>>).
    pub(super) required: bool,
}

const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";

/// Extract the model and media type of a required or optional request body.
fn extract_body_info(ty: &Type) -> Option<BodyExtractorInfo> {
    let (extractor, required) = unwrap_extractor(ty);
    let mut info = extract_json_info(extractor)
        .or_else(|| extract_model_info(extractor, "Form", FORM_CONTENT_TYPE))
        .or_else(|| extract_oauth2_form_info(extractor))
        .or_else(|| {
            (plain_type(extractor, "MultipartForm") || plain_type(extractor, "MultipartStream"))
                .then(|| BodyExtractorInfo {
                    type_name: extract_type_name(extractor),
                    ty: extractor.clone(),
                    content_type: MULTIPART_CONTENT_TYPE,
                    required: true,
                })
        })?;
    info.required = required;
    Some(info)
}

/// OAuth2 token forms are themselves extractors and describe their wire fields.
fn extract_oauth2_form_info(ty: &Type) -> Option<BodyExtractorInfo> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if !matches!(
        segment.ident.to_string().as_str(),
        "OAuth2PasswordRequestForm" | "OAuth2PasswordRequestFormStrict"
    ) || !matches!(segment.arguments, PathArguments::None)
    {
        return None;
    }
    Some(BodyExtractorInfo {
        type_name: extract_type_name(ty),
        ty: ty.clone(),
        content_type: FORM_CONTENT_TYPE,
        required: true,
    })
}

fn extract_json_info(ty: &Type) -> Option<BodyExtractorInfo> {
    extract_model_info(ty, "Json", "application/json")
}

fn extract_model_info(
    ty: &Type,
    extractor: &str,
    content_type: &'static str,
) -> Option<BodyExtractorInfo> {
    let inner = generic_types(ty, extractor)?.first().copied()?;
    Some(BodyExtractorInfo {
        type_name: extract_type_name(inner),
        ty: inner.clone(),
        content_type,
        required: true,
    })
}

/// Extract a simple type name from a Type.
///
/// For complex types like `Vec<Item>`, returns the full string representation.
fn extract_type_name(ty: &Type) -> String {
    match ty {
        Type::Path(type_path) => {
            if let Some(segment) = type_path.path.segments.last() {
                segment.ident.to_string()
            } else {
                quote::quote!(#ty).to_string()
            }
        }
        _ => quote::quote!(#ty).to_string(),
    }
}

/// Find the first body extractor in function arguments and return its info.
fn find_body_extractor(
    inputs: &syn::punctuated::Punctuated<FnArg, syn::token::Comma>,
) -> Option<BodyExtractorInfo> {
    for arg in inputs {
        if let Some(ty) = extract_param_type(arg)
            && let Some(info) = extract_body_info(ty)
        {
            return Some(info);
        }
    }
    None
}

/// One field in the JSON object shared by multiple body parameters.
#[cfg(test)]
pub(super) struct JsonBodyParameter {
    pub(super) index: usize,
    pub(super) name: String,
    pub(super) info: BodyExtractorInfo,
}

/// Preserve the usual `Json(value)`/`Valid(Json(value))` handler patterns while
/// requiring an unambiguous wire field name for a shared body.
#[cfg(test)]
fn json_body_binding(pattern: &syn::Pat) -> Option<String> {
    match pattern {
        syn::Pat::Ident(binding) => Some(binding.ident.unraw().to_string()),
        syn::Pat::Paren(paren) => json_body_binding(&paren.pat),
        syn::Pat::TupleStruct(wrapper)
            if wrapper.elems.len() == 1
                && wrapper.path.segments.last().is_some_and(|segment| {
                    matches!(segment.ident.to_string().as_str(), "Json" | "Valid")
                }) =>
        {
            json_body_binding(wrapper.elems.first()?)
        }
        _ => None,
    }
}

/// A body attribute opts a JSON parameter into an object envelope, optionally
/// selecting a wire name independent of its binding pattern.
#[derive(Default)]
struct BodyOptions {
    embed: bool,
    alias: Option<String>,
    validate: bool,
}

fn body_options(attribute: &syn::Attribute) -> syn::Result<BodyOptions> {
    let mut options = BodyOptions::default();
    if matches!(attribute.meta, syn::Meta::Path(_)) {
        return Ok(options);
    }
    attribute.parse_nested_meta(|meta| {
        if meta.path.is_ident("embed") && !options.embed {
            options.embed = true;
        } else if meta.path.is_ident("alias") && options.alias.is_none() {
            options.alias = Some(meta.value()?.parse::<LitStr>()?.value());
        } else if meta.path.is_ident("validate") && !options.validate {
            options.validate = true;
        } else {
            return Err(
                meta.error("expected embed, validate, or alias = \"field\", each at most once")
            );
        }
        Ok(())
    })?;
    if !options.embed && options.alias.is_none() && !options.validate {
        return Err(syn::Error::new_spanned(
            attribute,
            "use #[body(embed)] or #[body(alias = \"field\")]",
        ));
    }
    Ok(options)
}

/// Multiple JSON parameters share an object. With one JSON parameter the
/// envelope is opt-in, preserving whole-body extraction by default.
#[cfg(test)]
pub(super) fn json_body_parameters(
    inputs: &Punctuated<FnArg, Token![,]>,
) -> syn::Result<Vec<JsonBodyParameter>> {
    let mut bodies = Vec::new();
    let mut embedded = false;
    for (index, arg) in inputs.iter().enumerate() {
        let FnArg::Typed(parameter) = arg else {
            continue;
        };
        let mut attributes = parameter
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("body"));
        let info = extract_body_info(&parameter.ty);
        let alias = if let Some(attribute) = attributes.next() {
            if let Some(duplicate) = attributes.next() {
                return Err(syn::Error::new_spanned(
                    duplicate,
                    "use one #[body(...)] attribute per JSON parameter",
                ));
            }
            if info
                .as_ref()
                .is_none_or(|info| info.content_type != "application/json")
            {
                return Err(syn::Error::new_spanned(
                    attribute,
                    "#[body(...)] requires a Json<T> extractor",
                ));
            }
            let options = body_options(attribute)?;
            embedded |= options.embed || options.alias.is_some();
            options.alias
        } else {
            None
        };
        if let Some(info) = info {
            bodies.push((index, parameter, info, alias));
        }
    }
    if bodies.len() < 2 && !embedded {
        return Ok(Vec::new());
    }

    let mut fields = Vec::<JsonBodyParameter>::with_capacity(bodies.len());
    for (index, parameter, info, alias) in bodies {
        if info.content_type != "application/json" {
            return Err(syn::Error::new_spanned(
                &parameter.ty,
                "multiple body parameters must all use Json<T>; a request has one body encoding, so use one Form model for form fields",
            ));
        }
        let name = alias.or_else(|| json_body_binding(&parameter.pat)).ok_or_else(|| {
            syn::Error::new_spanned(
                &parameter.pat,
                "give each JSON body parameter a field name, such as item: Json<Item> or Json(item): Json<Item>",
            )
        })?;
        if fields.iter().any(|field| field.name == name) {
            return Err(syn::Error::new_spanned(
                &parameter.pat,
                format!("JSON body field '{name}' is declared more than once"),
            ));
        }
        fields.push(JsonBodyParameter { index, name, info });
    }
    Ok(fields)
}

/// Opaque types can occur inside a Result or another return type. Such types
/// cannot name a generic argument in the generated standalone route factory.
fn has_opaque_type(tokens: proc_macro2::TokenStream) -> bool {
    tokens.into_iter().any(|token| match token {
        proc_macro2::TokenTree::Ident(ident) => ident == "impl",
        proc_macro2::TokenTree::Group(group) => has_opaque_type(group.stream()),
        _ => false,
    })
}

pub(super) struct TypedParameter {
    pub(super) index: usize,
    pub(super) local: syn::Ident,
    name: Option<String>,
    embed: bool,
    factory: proc_macro2::TokenStream,
}

impl TypedParameter {
    pub(super) fn name(&self) -> proc_macro2::TokenStream {
        self.name
            .as_ref()
            .map_or_else(|| quote! { None }, |name| quote! { Some(#name) })
    }
}

/// Binding patterns supply names; concrete Rust types decide which ones are JSON.
fn typed_body_binding(pattern: &syn::Pat) -> Option<String> {
    match pattern {
        syn::Pat::Ident(binding) => Some(binding.ident.unraw().to_string()),
        syn::Pat::Paren(paren) => typed_body_binding(&paren.pat),
        syn::Pat::TupleStruct(wrapper) if wrapper.elems.len() == 1 => {
            typed_body_binding(wrapper.elems.first()?)
        }
        _ => None,
    }
}

pub(super) fn typed_parameters(
    inputs: &Punctuated<FnArg, Token![,]>,
    lowered: &[Option<LoweredInput>],
    skipped: &[bool],
) -> syn::Result<Vec<TypedParameter>> {
    validate_declared_bodies(inputs)?;
    inputs.iter().enumerate().filter_map(|(index, argument)| {
        let FnArg::Typed(parameter) = argument else { return None };
        let ty = &parameter.ty;
        if skipped.get(index) == Some(&true) || matches!(ty.as_ref(), Type::Reference(_))
            || has_form_source(argument) || upload_type(ty).is_some()
            || parameter.attrs.iter().any(|attribute| attribute.path().is_ident("file")) {
            return None;
        }
        Some((|| {
            let mut attrs = parameter.attrs.iter().filter(|attribute| attribute.path().is_ident("body"));
            let options = attrs.next().map(body_options).transpose()?.unwrap_or_default();
            if let Some(duplicate) = attrs.next() {
                return Err(syn::Error::new_spanned(duplicate, "use one #[body(...)] attribute per JSON parameter"));
            }
            let embed = options.embed || options.alias.is_some();
            let name = options.alias.or_else(|| typed_body_binding(&parameter.pat));
            let factory = lowered[index].as_ref().and_then(|input| input.body_factory.clone())
                .unwrap_or_else(|| quote! { fastapi_core::extract::json_body::Parameter::<#ty, #ty>::extractor() });
            Ok(TypedParameter { index, local: quote::format_ident!("__fastapi_parameter_{index}"), name, embed, factory })
        })())
    }).collect()
}

/// Preserve early diagnostics for explicit body declarations. Hidden extractor
/// contracts are checked by the same typed runtime plan before registration.
fn validate_declared_bodies(inputs: &Punctuated<FnArg, Token![,]>) -> syn::Result<()> {
    let mut json = Vec::new();
    let mut other = None;
    let mut embedded = false;
    for argument in inputs {
        let FnArg::Typed(parameter) = argument else {
            continue;
        };
        let attribute = parameter
            .attrs
            .iter()
            .find(|attribute| attribute.path().is_ident("body"));
        let known = extract_body_info(&parameter.ty);
        if attribute.is_some()
            || known
                .as_ref()
                .is_some_and(|info| info.content_type == "application/json")
        {
            let options = attribute.map(body_options).transpose()?.unwrap_or_default();
            embedded |= options.embed || options.alias.is_some();
            json.push((
                parameter,
                options.alias.or_else(|| typed_body_binding(&parameter.pat)),
            ));
        } else if known.is_some() {
            other = Some(parameter);
        }
    }
    if !json.is_empty()
        && let Some(parameter) = other
    {
        return Err(syn::Error::new_spanned(
            &parameter.ty,
            "multiple body parameters must all use JSON; a request has one body encoding",
        ));
    }
    if json.len() > 1 || embedded {
        let mut names = std::collections::HashSet::new();
        for (parameter, name) in &json {
            let Some(name) = name else {
                return Err(syn::Error::new_spanned(
                    &parameter.pat,
                    "give each JSON body parameter a field name or wire alias",
                ));
            };
            if !names.insert(name) {
                return Err(syn::Error::new_spanned(
                    &parameter.pat,
                    format!("JSON body field '{name}' is declared more than once"),
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn typed_json_plan(
    parameters: &[TypedParameter],
    form_media: Option<&str>,
) -> proc_macro2::TokenStream {
    let definitions = parameters.iter().map(|parameter| {
        let (local, factory) = (&parameter.local, &parameter.factory);
        quote! { let #local = #factory; }
    });
    let infos = parameters.iter().map(|parameter| {
        let local = &parameter.local;
        let name = parameter.name();
        let embed = parameter.embed;
        quote! { #local.info(#name, #embed) }
    });
    let form = form_media.map(|media| quote! {
        fastapi_core::extract::json_body::ParameterInfo { name: None, embed: false, json: None, media_type: Some(#media) },
    });
    quote! {
        #(#definitions)*
        let __json_plan = fastapi_core::extract::json_body::JsonBodyPlan::new(&[#(#infos,)* #form]);
    }
}

/// Return the type if the route factory can name it.
fn get_return_type(output: &ReturnType) -> Option<proc_macro2::TokenStream> {
    match output {
        ReturnType::Default => {
            // () return type - this implements IntoResponse
            Some(quote! { () })
        }
        ReturnType::Type(_, ty) => {
            let tokens = quote! { #ty };
            (!has_opaque_type(tokens.clone())).then_some(tokens)
        }
    }
}

pub(super) fn is_named_input(attr: &syn::Attribute) -> bool {
    ["path", "query", "header", "cookie"]
        .iter()
        .any(|name| attr.path().is_ident(*name))
}

/// Parameter source attributes belong to macro analysis, not the emitted Rust
/// function. Routes and function providers keep the same direct-call signature.
pub(super) fn strip_parameter_sources(inputs: &mut Punctuated<FnArg, Token![,]>) {
    for argument in inputs {
        if let FnArg::Typed(parameter) = argument {
            parameter.attrs.retain(|attribute| {
                !is_named_input(attribute)
                    && !["body", "form", "file"]
                        .iter()
                        .any(|name| attribute.path().is_ident(*name))
            });
        }
    }
}

/// The handler accepts the inner value while all registration and extraction
/// operates on the canonical extractor type.
#[derive(Debug)]
pub(super) struct LoweredInput {
    pub(super) marker: Option<proc_macro2::TokenStream>,
    pub(super) default_schema: Option<proc_macro2::TokenStream>,
    default: Option<proc_macro2::TokenStream>,
    optional: bool,
    validated_body: bool,
    pub(super) body_factory: Option<proc_macro2::TokenStream>,
}

impl LoweredInput {
    pub(super) fn argument(&self, ident: &syn::Ident) -> proc_macro2::TokenStream {
        if self.body_factory.is_some() {
            return quote! { #ident };
        }
        let inner = if self.validated_body {
            quote! { .into_inner().into_inner() }
        } else {
            quote! { .into_inner() }
        };
        if let Some(default) = &self.default {
            quote! { #ident.map(|parameter| parameter #inner).unwrap_or_else(|| #default) }
        } else if self.optional {
            quote! { #ident.map(|parameter| parameter #inner) }
        } else {
            quote! { #ident #inner }
        }
    }
}

/// Lower explicit body values before scalar inference so a primitive body
/// parameter never becomes a query or path parameter.
fn lower_body_parameter(parameter: &mut syn::PatType) -> syn::Result<Option<LoweredInput>> {
    let Some(attribute) = parameter
        .attrs
        .iter()
        .find(|attr| attr.path().is_ident("body"))
    else {
        return Ok(None);
    };
    let options = body_options(attribute)?;
    if let Some(info) = extract_body_info(&parameter.ty) {
        if options.validate {
            return Err(syn::Error::new_spanned(
                attribute,
                "use #[body(validate)] on the model type, or use Valid<Json<T>>",
            ));
        }
        // Explicit extractors keep their own public argument types. The shared
        // parameter pass also rejects incompatible media types.
        if info.content_type != "application/json" {
            return Err(syn::Error::new_spanned(
                attribute,
                "a JSON body cannot use another body encoding",
            ));
        }
    }
    let ty = &parameter.ty;
    let factory = if options.validate {
        quote! {{
            use fastapi_core::extract::json_body::ValidatedBodyParameterFactory as _;
            (&&::core::marker::PhantomData::<#ty>).validated_body_parameter()
        }}
    } else {
        quote! {{
            use fastapi_core::extract::json_body::BodyParameterFactory as _;
            (&&&::core::marker::PhantomData::<#ty>).body_parameter()
        }}
    };
    Ok(Some(LoweredInput {
        marker: None,
        default_schema: None,
        default: None,
        optional: false,
        validated_body: false,
        body_factory: Some(factory),
    }))
}

fn parameter_wire_name(parameter: &syn::PatType, source: &syn::Attribute) -> syn::Result<String> {
    parameter_options(parameter, source).map(|(name, _)| name)
}

fn parameter_options(
    parameter: &syn::PatType,
    source: &syn::Attribute,
) -> syn::Result<(String, Option<syn::Expr>)> {
    let header = source.path().is_ident("header");
    let mut alias = None;
    let mut default = None;
    if !matches!(source.meta, syn::Meta::Path(_)) {
        source.parse_nested_meta(|meta| {
            if meta.path.is_ident("default") {
                if !source.path().is_ident("query") {
                    return Err(meta.error("default is supported only on query parameters"));
                }
                if default.is_some() {
                    return Err(meta.error("expected one default = expression"));
                }
                default = Some(meta.value()?.parse::<syn::Expr>()?);
                return Ok(());
            }
            if !meta.path.is_ident("alias") || alias.is_some() {
                return Err(meta.error("expected one alias = \"name\""));
            }
            let literal = meta.value()?.parse::<LitStr>()?;
            if literal.value().is_empty() {
                return Err(syn::Error::new_spanned(
                    literal,
                    "parameter alias must not be empty",
                ));
            }
            alias = Some(literal.value());
            Ok(())
        })?;
    }
    let name = if let Some(alias) = alias {
        alias
    } else if let syn::Pat::Ident(binding) = &*parameter.pat {
        let name = binding.ident.unraw().to_string();
        if header { name.replace('_', "-") } else { name }
    } else {
        return Err(syn::Error::new_spanned(
            &parameter.pat,
            "provide a binding name or a wire alias for this parameter",
        ));
    };
    Ok((name, default))
}

/// Static metadata must neither invoke user code nor add a schema requirement
/// to a schema-less provider. Nonempty literal arrays have primitive leaves;
/// empty arrays can have arbitrary element types. Even literal string method
/// calls can dispatch to a user-defined trait, so keep them lazy at runtime.
fn static_query_default(expression: &syn::Expr) -> bool {
    match expression {
        syn::Expr::Lit(literal) => matches!(
            literal.lit,
            syn::Lit::Bool(_) | syn::Lit::Int(_) | syn::Lit::Float(_) | syn::Lit::Str(_)
        ),
        syn::Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Neg(_)) => {
            matches!(unary.expr.as_ref(), syn::Expr::Lit(literal)
                if matches!(literal.lit, syn::Lit::Int(_) | syn::Lit::Float(_)))
        }
        syn::Expr::Array(array) => {
            !array.elems.is_empty() && array.elems.iter().all(static_query_default)
        }
        syn::Expr::Paren(parenthesized) => static_query_default(&parenthesized.expr),
        syn::Expr::Group(group) => static_query_default(&group.expr),
        _ => false,
    }
}

/// Lower a named argument to an ordinary extractor for route analysis. The
/// handler keeps its declared type, so direct Rust calls need no wrappers.
pub(super) fn lower_named_parameter(
    arg: &mut FnArg,
    handler: &syn::Ident,
    index: usize,
) -> syn::Result<Option<LoweredInput>> {
    let FnArg::Typed(parameter) = arg else {
        return Ok(None);
    };
    let mut sources = parameter.attrs.iter().filter(|attr| is_named_input(attr));
    let Some(source) = sources.next() else {
        return lower_body_parameter(parameter);
    };
    if let Some(other) = sources.next() {
        return Err(syn::Error::new_spanned(
            other,
            "choose one parameter source",
        ));
    }
    if parameter
        .attrs
        .iter()
        .any(|attr| attr.path().is_ident("body"))
    {
        return Err(syn::Error::new_spanned(
            source,
            "a body parameter cannot also have a named input source",
        ));
    }
    let header = source.path().is_ident("header");
    let (name, default) = parameter_options(parameter, source)?;
    let key = quote::format_ident!("__FastapiParam_{}_{}", handler.unraw(), index);
    let optional = generic_types(&parameter.ty, "Option").and_then(|args| args.first().copied());
    if source.path().is_ident("path") && optional.is_some() {
        return Err(syn::Error::new_spanned(
            &parameter.ty,
            "a path parameter is required; remove Option from the parameter type",
        ));
    }
    if default.is_some() && optional.is_some() {
        return Err(syn::Error::new_spanned(
            &parameter.ty,
            "a query default supplies a value; remove Option from the parameter type",
        ));
    }
    let value = optional.unwrap_or(&parameter.ty);
    let default_schema = default
        .as_ref()
        .filter(|value| static_query_default(value))
        .map(|default| {
            quote! {
                let __entry = match serde_json::to_value::<#value>(#default) {
                    Ok(__default) => __entry.query_param_default::<#key>(__default),
                    Err(_) => __entry,
                };
            }
        });
    let (marker, extractor) = if header {
        let extractor = if let Some(element) =
            generic_types(value, "Vec").and_then(|args| args.first().copied())
        {
            quote! { fastapi_core::extract::HeaderValues<#element, #key> }
        } else {
            quote! { fastapi_core::extract::NamedHeader<#value, #key> }
        };
        (quote! { fastapi_core::extract::HeaderName }, extractor)
    } else if source.path().is_ident("cookie") {
        (
            quote! { fastapi_core::extract::CookieName },
            quote! { fastapi_core::extract::Cookie<#value, #key> },
        )
    } else if source.path().is_ident("path") {
        (
            quote! { fastapi_core::extract::PathName },
            quote! { fastapi_core::extract::PathParam<#value, #key> },
        )
    } else {
        (
            quote! { fastapi_core::extract::QueryName },
            quote! { fastapi_core::extract::QueryParam<#value, #key> },
        )
    };
    let optional = optional.is_some() || default.is_some();
    *parameter.ty = if optional {
        syn::parse_quote! { ::core::option::Option<#extractor> }
    } else {
        syn::parse_quote! { #extractor }
    };
    let marker = quote! {
        #[doc(hidden)]
        #[allow(non_camel_case_types)]
        struct #key;
        impl #marker for #key {
            const NAME: &'static str = #name;
        }
    };
    Ok(Some(LoweredInput {
        marker: Some(marker),
        default_schema,
        default: default.map(|expression| quote! { #expression }),
        optional,
        validated_body: false,
        body_factory: None,
    }))
}

pub(crate) fn route_collection(
    input: proc_macro2::TokenStream,
) -> syn::Result<proc_macro2::TokenStream> {
    use syn::parse::Parser;

    let handlers = Punctuated::<syn::Path, Token![,]>::parse_terminated.parse2(input)?;
    let count = handlers.len();
    let mut factories = Vec::with_capacity(count);
    for mut path in handlers {
        for segment in &path.segments {
            if !matches!(segment.arguments, PathArguments::None) {
                return Err(syn::Error::new_spanned(
                    &segment.arguments,
                    "routes! expects handler paths without generic arguments",
                ));
            }
        }
        let handler = path
            .segments
            .last_mut()
            .ok_or_else(|| syn::Error::new(Span::call_site(), "routes! expects a handler path"))?;
        handler.ident = quote::format_ident!("{}_route", handler.ident.unraw());
        factories.push(path);
    }
    Ok(quote! {{
        let __fastapi_routes: [fastapi_core::RouteEntry; #count] = [#(#factories()),*];
        __fastapi_routes
    }})
}

#[allow(clippy::too_many_lines)]
pub fn route_impl(method: &str, attr: TokenStream, item: TokenStream) -> TokenStream {
    let attrs = parse_macro_input!(attr as RouteAttrs);
    let mut input_fn = parse_macro_input!(item as ItemFn);
    // Analyze named parameters as their canonical extractors, while preserving
    // the user's Rust signature and ordinary attributes on the emitted handler.
    let mut route_inputs = input_fn.sig.inputs.clone();
    let mut lowered_inputs = Vec::with_capacity(route_inputs.len());
    for (index, parameter) in route_inputs.iter_mut().enumerate() {
        match lower_named_parameter(parameter, &input_fn.sig.ident, index) {
            Ok(input) => lowered_inputs.push(input),
            Err(error) => return error.to_compile_error().into(),
        }
    }
    let parameter_keys = lowered_inputs
        .iter()
        .flatten()
        .filter_map(|input| input.marker.as_ref());
    strip_parameter_sources(&mut input_fn.sig.inputs);

    let fn_name = &input_fn.sig.ident;
    let fn_vis = &input_fn.vis;
    let fn_block = &input_fn.block;
    let handler_inputs = &input_fn.sig.inputs;
    let fn_inputs = &route_inputs;
    let fn_output = &input_fn.sig.output;
    let fn_asyncness = &input_fn.sig.asyncness;
    let fn_attrs = &input_fn.attrs;

    let plain_fn_name = fn_name.unraw();
    let route_fn_name = syn::Ident::new(&format!("__route_{plain_fn_name}"), fn_name.span());
    let route_entry_fn_name = syn::Ident::new(&format!("{plain_fn_name}_route"), fn_name.span());

    let method_ident = syn::Ident::new(method, proc_macro2::Span::call_site());
    let path = &attrs.path;
    let path_str = path.value();

    // =========================================================================
    // COMPILE-TIME HANDLER SIGNATURE VALIDATION
    // =========================================================================

    // Validation 0: Handler must be async
    if fn_asyncness.is_none() {
        let error_msg = format!(
            "handler '{fn_name}' must be async.\n\
             Route handlers must be async functions to work with asupersync.\n\n\
             Change:\n  fn {fn_name}(...) -> ...\n\nTo:\n  async fn {fn_name}(...) -> ..."
        );
        return syn::Error::new(fn_name.span(), error_msg)
            .to_compile_error()
            .into();
    }

    // Validation 0b: If the handler requests `&mut Request`, require it to be last.
    for (idx, arg) in fn_inputs.iter().enumerate() {
        let Some(ty) = extract_param_type(arg) else {
            continue;
        };
        if is_mut_request_ref(ty) && idx != fn_inputs.len().saturating_sub(1) {
            return syn::Error::new_spanned(
                ty,
                "`&mut Request` parameters must be the last handler argument",
            )
            .to_compile_error()
            .into();
        }
    }

    // =========================================================================
    // PATH PARAMETER CONTRACTS
    // =========================================================================

    let path_params = extract_path_params(&path_str);
    let path_param_count = path_params.len();
    let path_extractor_count = count_path_extractors(fn_inputs);
    let scalars = match scalar_parameters(fn_inputs, &path_params) {
        Ok(parameters) => parameters,
        Err(error) => return error.to_compile_error().into(),
    };
    let form = match form_inputs(fn_inputs) {
        Ok(form) => form,
        Err(error) => return error.to_compile_error().into(),
    };
    let parameters = match typed_parameters(
        fn_inputs,
        &lowered_inputs,
        &scalars.iter().map(Option::is_some).collect::<Vec<_>>(),
    ) {
        Ok(parameters) => parameters,
        Err(error) => return error.to_compile_error().into(),
    };
    let form_media = if !form.files.is_empty() {
        Some(MULTIPART_CONTENT_TYPE)
    } else if !form.fields.is_empty() {
        Some(FORM_CONTENT_TYPE)
    } else {
        None
    };
    let json_plan = typed_json_plan(&parameters, form_media);
    if path_extractor_count != 0
        && let Some(scalar) = scalars
            .iter()
            .flatten()
            .find(|scalar| scalar.query_key.is_none())
    {
        return syn::Error::new_spanned(scalar.ty, "use named scalar path arguments or a grouped Path<_> extractor; both would describe the same capture")
            .to_compile_error().into();
    }

    // The finalized dependency graph may bind captures without a handler
    // argument: nested providers and app/router dependencies are valid owners.
    // Validate those bindings when the application is built, after router
    // prefixes and global dependencies are known. Scalar captures are already
    // proven here; grouped Path extractors register their own typed contract.
    let deferred_path_names: Vec<_> = path_params
        .iter()
        .filter(|name| {
            path_extractor_count == 0
                && !scalars
                    .iter()
                    .flatten()
                    .any(|scalar| scalar.query_key.is_none() && &scalar.name == *name)
        })
        .collect();
    let path_requirements = (!deferred_path_names.is_empty()).then(|| {
        quote! { .require_path_parameters(&[#(#deferred_path_names),*]) }
    });

    // Each Path extractor receives the complete parameter set. Multiple scalar
    // extractors would therefore read the first value repeatedly.
    if path_extractor_count > 1 {
        let error_msg = format!(
            "handler '{fn_name}' has multiple Path extractors. Use one grouped Path tuple or named struct; separate scalar extractors each read the first parameter."
        );
        return syn::Error::new(fn_name.span(), error_msg)
            .to_compile_error()
            .into();
    }

    // A router prefix can add captures before these local ones. Reject only a
    // tuple already too short here; exact arity is checked on the final route.
    for arg in fn_inputs {
        if let FnArg::Typed(pat_type) = arg
            && let Some(tuple_count) = count_tuple_elements(&pat_type.ty)
            && tuple_count < path_param_count
        {
            let error_msg = format!(
                "Path tuple has {} element(s) but route '{}' has {} path parameter(s) [{}].\n\
                         The tuple must contain at least the local path parameters; router prefixes may add more.",
                tuple_count,
                path_str,
                path_param_count,
                path_params.join(", ")
            );
            return syn::Error::new(Span::call_site(), error_msg)
                .to_compile_error()
                .into();
        }
    }

    // =========================================================================
    // COMPILE-TIME TRAIT BOUND ASSERTIONS
    // =========================================================================

    // Collect types that need FromRequest validation
    let extractable_types = get_extractable_types(fn_inputs, &scalars);

    let query_keys = scalars.iter().flatten().filter_map(|scalar| {
        let key = scalar.query_key.as_ref()?;
        let name = &scalar.name;
        Some(quote! {
            struct #key;
            impl fastapi_core::extract::QueryName for #key {
                const NAME: &'static str = #name;
            }
        })
    });

    let extractor_metadata_calls: Vec<_> = parameters
        .iter()
        .map(|parameter| {
            let local = &parameter.local;
            let name = parameter.name();
            quote! {
                let __entry = #local.register_extractor(__entry, __json_plan.embedded);
                let __entry = {
                    use fastapi_core::extract::json_body::RouteJsonParameterSchema as _;
                    (&&#local).register_route_json(__entry, &__json_plan, #name)
                };
            }
        })
        .collect();

    // A type alias hides the extractor's spelling, but rustc can still resolve
    // its trait implementation. Do not register a second whole-body schema
    // for inputs already lowered into a shared JSON or multipart object.
    let alias_metadata = extractable_types.iter().filter_map(|ty| {
        let (extractor, _) = unwrap_extractor(ty);
        if extract_body_info(ty).is_some()
            || [
                "Path",
                "Query",
                "QueryParam",
                "NamedHeader",
                "HeaderValues",
                "Cookie",
            ]
            .iter()
            .any(|name| generic_types(extractor, name).is_some())
        {
            return None;
        }
        Some(quote! {
            let __entry = if <#ty as fastapi_core::FromRequest>::json_body_contract().is_none() {
                use fastapi_core::app::ProviderParameterSchema as _;
                (&&::core::marker::PhantomData::<#ty>).register_provider_parameter(__entry)
            } else { __entry };
        })
    });

    // Generate compile-time assertions for FromRequest
    // These assertions will fail to compile if a type doesn't implement FromRequest
    let from_request_checks: Vec<proc_macro2::TokenStream> = extractable_types
        .iter()
        .enumerate()
        .map(|(idx, ty)| {
            let check_fn_name = syn::Ident::new(
                &format!("__assert_from_request_{plain_fn_name}_{idx}"),
                Span::call_site(),
            );
            quote! {
                #[doc(hidden)]
                #[allow(dead_code)]
                const _: () = {
                    // This function will fail to compile if the type doesn't implement FromRequest.
                    // The error message will point to the handler function, making it clear which
                    // parameter is problematic.
                    fn #check_fn_name<T: fastapi_core::FromRequest>() {}

                    // Instantiate the check for the concrete type
                    fn __trigger_check() {
                        #check_fn_name::<#ty>();
                    }
                };
            }
        })
        .collect();

    // Generate compile-time assertion for IntoResponse
    // After model projection only the converted result must implement IntoResponse.
    let response_model = attrs.response_model.as_ref();
    let into_response_check = if let Some(return_ty) = get_return_type(fn_output)
        && response_model.is_none()
    {
        let check_fn_name = syn::Ident::new(
            &format!("__assert_into_response_{plain_fn_name}"),
            Span::call_site(),
        );
        Some(quote! {
            #[doc(hidden)]
            #[allow(dead_code)]
            const _: () = {
                // This function will fail to compile if the return type doesn't implement
                // IntoResponse. For Result<T, E>, both T and E must implement IntoResponse.
                fn #check_fn_name<T: fastapi_core::IntoResponse>() {}

                fn __trigger_check() {
                    #check_fn_name::<#return_ty>();
                }
            };
        })
    } else {
        None // impl IntoResponse or similar - compiler will validate
    };

    // Generate metadata builder calls
    let summary_call = attrs.summary.as_ref().map(|s| {
        quote! { .summary(#s) }
    });

    let description_call = attrs.description.as_ref().map(|d| {
        quote! { .description(#d) }
    });

    let operation_id_call = attrs.operation_id.as_ref().map(|id| {
        quote! { .operation_id(#id) }
    });

    let tags = &attrs.tags;
    let tags_call = if tags.is_empty() {
        None
    } else {
        Some(quote! { .tags([#(#tags),*]) })
    };

    let deprecated_call = if attrs.deprecated {
        Some(quote! { .deprecated() })
    } else {
        None
    };

    // Generate request body builder call if a body extractor is present
    let body_info = find_body_extractor(fn_inputs);
    let upload_fields = &form.files;
    let form_fields = &form.fields;
    let upload_body_required = form.required;
    let form_media_type = if upload_fields.is_empty() {
        FORM_CONTENT_TYPE
    } else {
        MULTIPART_CONTENT_TYPE
    };
    let request_body_call = if !form_fields.is_empty() {
        Some(quote! { .request_body("Form", #form_media_type, #upload_body_required) })
    } else if upload_fields.is_empty() {
        body_info.as_ref().map(|info| {
            let schema = &info.type_name;
            let content_type = info.content_type;
            let required = info.required;
            quote! { .request_body(#schema, #content_type, #required) }
        })
    } else {
        Some(
            quote! { .request_body("MultipartForm", #MULTIPART_CONTENT_TYPE, #upload_body_required) },
        )
    };
    let request_schema_call = if !form_fields.is_empty() {
        let multipart = (!upload_fields.is_empty()).then(|| {
            let files = form.file_schema();
            quote! { .multipart_schema(#files, #upload_body_required) }
        });
        let props = form_fields.iter().map(|field| {
            let (name, value, required) = (&field.name, field.value, field.required);
            quote! { .form_field_schema::<#value>(#name, #form_media_type, #required) }
        });
        Some(quote! { let __entry = __entry #multipart #(#props)*; })
    } else if upload_fields.is_empty() {
        body_info
            .as_ref()
            .filter(|info| info.content_type != "application/json")
            .map(|info| {
                let ty = &info.ty;
                let required = info.required;
                if info.content_type == MULTIPART_CONTENT_TYPE {
                    quote! { let __entry = __entry.multipart_schema(&[], #required); }
                } else if info.content_type == FORM_CONTENT_TYPE {
                    quote! {
                        use fastapi_core::app::FormRequestSchema as _;
                        let __entry = (&&::core::marker::PhantomData::<#ty>)
                            .register_form(__entry, #required);
                    }
                } else if required {
                    quote! { let __entry = __entry.request_schema::<#ty>(#required); }
                } else {
                    quote! { let __entry = __entry.optional_json_request_schema::<#ty>(); }
                }
            })
    } else {
        let files = form.file_schema();
        Some(if let Some((_, model)) = form.model {
            quote! { let __entry = __entry.multipart_form_schema::<#model>(#files); }
        } else {
            quote! { let __entry = __entry.multipart_schema(#files, #upload_body_required); }
        })
    };

    let return_ty = response_model
        .map(|model| quote! { fastapi_core::ValidatedResponse<#model> })
        .or_else(|| get_return_type(fn_output));
    let return_type_call = return_ty
        .as_ref()
        .map(|ty| quote! { .return_type::<#ty>() });
    let success_status = attrs.status_code.unwrap_or(200);
    let status_schema_call = attrs.status_code.map(|status| {
        quote! { .default_response_status_schema(fastapi_core::StatusCode::from_u16(#status)) }
    });
    let mut typed_response_calls: Vec<proc_macro2::TokenStream> = attrs
        .responses
        .iter()
        .map(|resp| {
            let status = resp.status;
            let ty = &resp.type_path;
            let description = resp.description.as_deref().unwrap_or("Successful response");
            quote! { .response_schema::<#ty>(#status, #description) }
        })
        .collect();
    if let Some(model) = response_model
        && !attrs.responses.iter().any(|r| r.status == success_status)
    {
        typed_response_calls
            .push(quote! { .response_schema::<#model>(#success_status, "Successful response") });
    }
    let inferred_response_schema = return_ty.as_ref().and_then(|ty| {
        (response_model.is_none()
            && !attrs
                .responses
                .iter()
                .any(|response| response.status == success_status))
        .then(|| {
            quote! {
                use fastapi_core::app::JsonResponseSchema as _;
                let __entry = (&&::core::marker::PhantomData::<#ty>)
                    .register_json_response(__entry, #success_status);
            }
        })
    });

    let parameter_calls: Vec<_> = fn_inputs
        .iter()
        .zip(&scalars)
        .map(|(arg, scalar)| {
            let ty = extract_param_type(arg)?;
            if let Some(scalar) = scalar {
                let value = scalar.ty;
                return Some(if let Some(key) = &scalar.query_key {
                    let required = scalar.required;
                    quote! {
                        .query_param_schema::<#value, #key>(#required)
                        .validation_error_schema::<fastapi_core::extract::QueryParam<#value, #key>>()
                    }
                } else {
                    let name = &scalar.name;
                    quote! {
                        .path_schema::<#value>(&[#name])
                        .validation_error_schema::<fastapi_core::extract::Path<#value>>()
                    }
                });
            }
            let (extractor, required) = unwrap_extractor(ty);
            if let Some(model) = path_inner_type(ty) {
                Some(quote! { .provider_path_schema::<#model>() })
            } else if let Some(types) = generic_types(extractor, "Query") {
                let model = types.first()?;
                Some(quote! { .query_schema::<#model>(#required) })
            } else if let Some(types) = generic_types(extractor, "QueryParam") {
                let value = types.first()?;
                let name = types.get(1)?;
                Some(quote! { .query_param_schema::<#value, #name>(#required) })
            } else if let Some(types) = generic_types(extractor, "NamedHeader") {
                let value = types.first()?;
                let name = types.get(1)?;
                Some(quote! { .header_schema::<#value, #name>(#required) })
            } else if let Some(types) = generic_types(extractor, "HeaderValues") {
                let value = types.first()?;
                let name = types.get(1)?;
                Some(quote! { .header_schema::<::std::vec::Vec<#value>, #name>(#required) })
            } else if let Some(types) = generic_types(extractor, "Cookie") {
                let value = types.first()?;
                let name = types.get(1)?;
                Some(quote! { .cookie_schema::<#value, #name>(#required) })
            } else {
                None
            }
        })
        .zip(&lowered_inputs)
        .filter_map(|(schema, input)| {
            let schema = schema?;
            let default = input.as_ref().and_then(|input| input.default_schema.as_ref());
            Some(quote! {
                let __entry = __entry #schema;
                #default
            })
        })
        .collect();

    // Generate compile-time assertions for declared response types
    // Each declared response type must implement JsonSchema
    let response_schema_checks: Vec<proc_macro2::TokenStream> = attrs
        .responses
        .iter()
        .enumerate()
        .map(|(idx, resp)| {
            let check_fn_name = syn::Ident::new(
                &format!("__assert_response_schema_{plain_fn_name}_{idx}"),
                Span::call_site(),
            );
            let ty = &resp.type_path;
            let status = resp.status;
            quote! {
                #[doc(hidden)]
                #[allow(dead_code)]
                const _: () = {
                    // This function will fail to compile if the response type doesn't implement
                    // JsonSchema. This ensures the declared response type can be used in OpenAPI.
                    fn #check_fn_name<T: fastapi_openapi::JsonSchema>() {}

                    fn __trigger_check() {
                        // Assert that the declared response type implements JsonSchema
                        #check_fn_name::<#ty>();
                    }

                    // Store the status code and type name for debugging
                    const _STATUS: u16 = #status;
                };
            }
        })
        .collect();

    // Generate response type verification (compile-time check that return matches declared)
    // This uses a marker trait to verify the handler's return type can produce the declared schema
    let response_type_checks: Vec<proc_macro2::TokenStream> = if let Some(return_ty) = return_ty {
        // The declared default schema describes the successful branch, while
        // errors retain their own status and response conversion.
        let return_ty = response_model.map_or(return_ty, |model| quote! { #model });
        attrs
            .responses
            .iter()
            .filter(|r| r.status == success_status)
            .map(|resp| {
                let resp_ty = &resp.type_path;
                quote! {
                    #[doc(hidden)]
                    #[allow(dead_code)]
                    const _: () = {
                        fn __assert_response_type<R, T, Kind>()
                        where
                            R: fastapi_core::response::ResponseTypeCheck<T, Kind>,
                        {}

                        fn __trigger_check() {
                            __assert_response_type::<#return_ty, #resp_ty, _>();
                        }
                    };
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    // Generate response metadata builder calls
    let mut response_calls: Vec<proc_macro2::TokenStream> = attrs
        .responses
        .iter()
        .map(|resp| {
            let status = resp.status;
            let type_name = &resp.type_name;
            let description = resp.description.as_deref().unwrap_or("Successful response");
            quote! { .response(#status, #type_name, #description) }
        })
        .collect();

    if let Some(model) = response_model
        && !attrs.responses.iter().any(|r| r.status == success_status)
    {
        let name = extract_type_name(model);
        response_calls.push(quote! { .response(#success_status, #name, "Successful response") });
    }

    // Generate extraction + invocation wrapper for runtime routing.
    let mut arg_extracts: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut call_args: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut extracted_args = Vec::new();

    for (i, arg) in fn_inputs.iter().enumerate() {
        let Some(ty) = extract_param_type(arg) else {
            continue;
        };

        // Context injections are passed directly.
        if is_context_type(ty)
            && let Type::Reference(ref_type) = ty
            && let Type::Path(type_path) = &*ref_type.elem
            && let Some(segment) = type_path.path.segments.last()
        {
            let name = segment.ident.to_string();
            match name.as_str() {
                "Cx" => {
                    call_args.push(quote! { ctx.cx() });
                    continue;
                }
                "RequestContext" => {
                    call_args.push(quote! { ctx });
                    continue;
                }
                "Request" => {
                    call_args.push(quote! { req });
                    continue;
                }
                _ => {}
            }
        }

        let ident = syn::Ident::new(&format!("__fastapi_arg_{i}"), Span::call_site());
        extracted_args.push(ident.clone());
        let argument = lowered_inputs[i]
            .as_ref()
            .map_or_else(|| quote! { #ident }, |input| input.argument(&ident));
        if let Some(scalar) = &scalars[i] {
            let value = scalar.ty;
            let extract = if let Some(key) = &scalar.query_key {
                let extractor = quote! { fastapi_core::extract::QueryParam<#value, #key> };
                if scalar.required {
                    quote! { <#extractor as fastapi_core::FromRequest>::from_request(ctx, req).await.map(|p| p.into_inner()) }
                } else {
                    quote! { <#extractor as fastapi_core::FromRequest>::from_request_optional(ctx, req).await.map(|p| p.map(|p| p.into_inner())) }
                }
            } else {
                let name = &scalar.name;
                quote! { fastapi_core::extract::PathParams::extract_named::<#value>(req, #name) }
            };
            arg_extracts.push(quote! {
                let #ident: ::core::option::Option<#ty> = match __extract_or_collect(
                    #extract, ctx, req, &mut __validation_errors,
                ) {
                    Ok(value) => value,
                    Err(response) => return response,
                };
            });
            call_args.push(quote! { #ident });
            continue;
        }
        if !upload_fields.is_empty() && form.first == Some(i) {
            let read = form.read_multipart(&quote! { ctx, req });
            arg_extracts.push(quote! {
                let mut __multipart = match __extract_or_response(#read, ctx, req) {
                    Ok(form) => form,
                    Err(response) => return response,
                };
            });
        }
        if !form_fields.is_empty() && form.first == Some(i) {
            let read = form.read_fields(&quote! { ctx, req });
            arg_extracts.push(quote! {
                let mut __form_fields = match __extract_or_response(#read, ctx, req) {
                    Ok(fields) => fields,
                    Err(response) => return response,
                };
            });
        }
        if let Some(field) = form_fields.iter().find(|field| field.index == i) {
            let (name, value) = (&field.name, field.value);
            let select = if field.required {
                quote! {required}
            } else {
                quote! {optional}
            };
            arg_extracts.push(quote! {
                let #ident: ::core::option::Option<#ty> = match __extract_or_collect(
                    __form_fields.#select::<#value>(#name), ctx, req, &mut __validation_errors,
                ) {
                    Ok(value) => value,
                    Err(response) => return response,
                };
            });
            call_args.push(quote! { #ident });
            continue;
        }
        if form.model.is_some_and(|(index, _)| index == i) {
            let read = form.read_model(ty);
            arg_extracts.push(quote! {
                let #ident: ::core::option::Option<#ty> = match __extract_or_collect(
                    #read,
                    ctx, req, &mut __validation_errors,
                ) {
                    Ok(fields) => fields,
                    Err(response) => return response,
                };
            });
            call_args.push(quote! { #ident });
            continue;
        }
        if let Some(field) = upload_fields.iter().find(|field| field.index == i) {
            let read = field.extract();
            arg_extracts.push(quote! {
                let #ident: ::core::option::Option<#ty> = match __extract_or_collect(
                    #read,
                    ctx,
                    req,
                    &mut __validation_errors,
                ) {
                    Ok(file) => file,
                    Err(response) => return response,
                };
            });
            call_args.push(quote! { #ident });
            continue;
        }
        let parameter = parameters
            .iter()
            .find(|parameter| parameter.index == i)
            .expect("owned extractor has a typed parameter");
        let local = &parameter.local;
        let name = parameter.name();
        arg_extracts.push(quote! {
            let #ident: ::core::option::Option<#ty> = match fastapi_core::extract::json_body::collect_parameter(
                #local.extract(ctx, req, &mut __json_state, &__json_plan, #name).await,
                ctx, req, &mut __validation_errors,
            ) {
                Ok(value) => value,
                Err(response) => return response,
            };
        });
        call_args.push(argument);
    }

    let extract_arguments = if extracted_args.is_empty() {
        quote! {}
    } else {
        quote! {
            #json_plan
            let mut __json_state = fastapi_core::extract::json_body::JsonBodyState::default();
            let mut __validation_errors = fastapi_core::ValidationErrors::new();
            #(#arg_extracts)*
            // Slots distinguish successful optional absence from failed extraction.
            // Match the slots rather than checking the error count: even a custom
            // validator returning an empty error list must not invoke the handler.
            let (#(Some(#extracted_args),)*) = (#(#extracted_args,)*) else {
                return fastapi_core::IntoResponse::into_response(__validation_errors);
            };
        }
    };

    let call_handler = if fn_asyncness.is_some() {
        quote! { #fn_name(#(#call_args),*).await }
    } else {
        quote! { #fn_name(#(#call_args),*) }
    };
    let project_model = response_model.map(|model| {
        let include = attrs.response_model_include.as_ref().map(|fields| fields.configure("include"));
        let exclude = attrs.response_model_exclude.as_ref().map(|fields| fields.configure("exclude"));
        let exclude_none = attrs.response_model_exclude_none.map(|enabled| quote! { .exclude_none(#enabled) });
        let by_alias = attrs.response_model_by_alias.map(|enabled| quote! {
            .with_aliases_from::<#model>().by_alias(#enabled)
        });
        let exclude_defaults = attrs.response_model_exclude_defaults.map(|enabled| {
            if enabled {
                quote! { .with_model_defaults_from::<#model>().exclude_defaults(true) }
            } else {
                quote! { .exclude_defaults(false) }
            }
        });
        let configure = (include.is_some() || exclude.is_some() || exclude_none.is_some()
            || by_alias.is_some() || exclude_defaults.is_some()).then(|| quote! {
            let out = fastapi_core::response::ConfigureModelResponse::configure_model_response(out, || {
                fastapi_core::ResponseModelConfig::new() #include #exclude #exclude_none #by_alias #exclude_defaults
            });
        });
        quote! {
            let out = fastapi_core::response::IntoModelResponse::<#model>::into_model_response(out);
            #configure
        }
    });
    let convert_handler_response = attrs.status_code.map_or_else(
        || quote! { v.into_response_with_context(ctx, req) },
        |status| {
            quote! {
                v.into_response_with_status(
                    ctx, req, fastapi_core::StatusCode::from_u16(#status)
                )
            }
        },
    );

    // Generate the expanded code
    let expanded = quote! {
        // Original function preserved for direct calling
        #(#fn_attrs)*
        #fn_vis #fn_asyncness fn #fn_name(#handler_inputs) #fn_output #fn_block

        // Compile-time assertion: return type must implement IntoResponse
        #into_response_check

        // Compile-time assertions: declared response types must implement JsonSchema
        #(#response_schema_checks)*

        // Compile-time assertion: return type matches the declared default response
        #(#response_type_checks)*

        #[doc(hidden)]
        #[allow(non_snake_case)]
        pub fn #route_fn_name() -> fastapi_router::Route {
            fastapi_router::Route::new(
                fastapi_core::Method::#method_ident,
                #path_str,
            )
            #summary_call
            #description_call
            #operation_id_call
            #tags_call
            #deprecated_call
            #request_body_call
            #(#response_calls)*
        }

        /// Build a runtime [`fastapi_core::RouteEntry`] for this handler.
        ///
        /// This wraps the handler with extractor evaluation (`FromRequest`) and converts
        /// both extractor errors and handler return values into a [`fastapi_core::Response`].
        #[allow(non_snake_case)]
        pub fn #route_entry_fn_name() -> fastapi_core::RouteEntry {
            #(#parameter_keys)*
            #(#query_keys)*
            // Keep generated input markers and their bounds local to this factory.
            #(#from_request_checks)*
            fn __into_response_with_context<T: fastapi_core::IntoResponse>(
                ctx: &fastapi_core::RequestContext,
                req: &fastapi_core::Request,
                v: T,
            ) -> fastapi_core::Response {
                #convert_handler_response
            }

            #[allow(dead_code)]
            fn __extract_or_response<T, E: fastapi_core::IntoResponse + 'static>(
                result: Result<T, E>,
                ctx: &fastapi_core::RequestContext,
                req: &fastapi_core::Request,
            ) -> Result<T, fastapi_core::Response> {
                result.map_err(|err| {
                    fastapi_core::app::resolve_exception_or_into_response(ctx, req, err)
                })
            }

            #[allow(dead_code)]
            fn __extract_or_collect<T, E: fastapi_core::IntoResponse + 'static>(
                result: Result<T, E>,
                ctx: &fastapi_core::RequestContext,
                req: &fastapi_core::Request,
                errors: &mut fastapi_core::ValidationErrors,
            ) -> Result<Option<T>, fastapi_core::Response> {
                match result {
                    Ok(value) => Ok(Some(value)),
                    Err(error) => {
                        let validation = fastapi_core::app::resolve_extraction_error(ctx, req, error)?;
                        errors.merge(validation);
                        Ok(None)
                    }
                }
            }

            #json_plan
            let __route = #route_fn_name();
            let __entry = fastapi_core::RouteEntry::from_route(__route, |ctx, req| {
                Box::pin(async move {
                    #extract_arguments
                    let out = #call_handler;
                    #project_model
                    __into_response_with_context(ctx, req, out)
                }) as fastapi_core::BoxFuture<'_, fastapi_core::Response>
            });
            #request_schema_call
            let __entry = __entry
            #path_requirements
            #return_type_call
            #status_schema_call
            #(#typed_response_calls)*;
            #(#parameter_calls)*
            #(#extractor_metadata_calls)*
            #(#alias_metadata)*
            #inferred_response_schema
            __entry
        }
    };

    TokenStream::from(expanded)
}

#[cfg(test)]
mod tests {
    #[test]
    fn route_collection_keeps_explicit_order_and_qualified_handler_paths() {
        let output = super::route_collection(quote::quote! {
            list, crate::admin::create, self::nested::r#type,
        })
        .unwrap();
        let block: syn::ExprBlock = syn::parse2(output).unwrap();
        let syn::Stmt::Local(local) = &block.block.stmts[0] else {
            panic!("collection must declare its concrete array type")
        };
        let syn::Pat::Type(typed) = &local.pat else {
            panic!("collection must have an explicit type even when empty")
        };
        let syn::Type::Array(array) = typed.ty.as_ref() else {
            panic!("collection must be an array")
        };
        assert_eq!(
            quote::quote!(#array).to_string(),
            "[fastapi_core :: RouteEntry ; 3usize]"
        );
        let syn::Expr::Array(entries) = local.init.as_ref().unwrap().expr.as_ref() else {
            panic!("collection must invoke the explicit factories")
        };
        let calls: Vec<_> = entries
            .elems
            .iter()
            .map(|entry| quote::quote!(#entry).to_string())
            .collect();
        assert_eq!(
            calls,
            [
                "list_route ()",
                "crate :: admin :: create_route ()",
                "self :: nested :: type_route ()",
            ]
        );
        let empty = super::route_collection(quote::quote! {}).unwrap();
        assert!(syn::parse2::<syn::ExprBlock>(empty).is_ok());
    }

    #[test]
    fn route_collection_rejects_invocations_expressions_and_generic_handlers() {
        for input in [
            quote::quote! { handler() },
            quote::quote! { || handler },
            quote::quote! { [handler] },
            quote::quote! { "handler" },
            quote::quote! { handler::<Item> },
            quote::quote! { module::<Item>::handler },
        ] {
            assert!(super::route_collection(input).is_err());
        }
    }

    #[test]
    fn route_status_accepts_final_codes_and_preserves_explicit_responses() {
        let attrs: super::RouteAttrs = syn::parse_quote! {
            "/items", status_code = 201, response(201, Item, "Created item"),
            response(409, Conflict, "Already exists")
        };
        assert_eq!(attrs.status_code, Some(201));
        assert_eq!(attrs.responses.len(), 2);
        assert_eq!(attrs.responses[0].status, 201);
        assert_eq!(
            attrs.responses[0].description.as_deref(),
            Some("Created item")
        );

        for status in [200_u16, 204, 205, 299, 304, 404, 599] {
            let attrs: super::RouteAttrs =
                syn::parse2(quote::quote! { "/items", status_code = #status }).unwrap();
            assert_eq!(attrs.status_code, Some(status));
        }
        let attrs: super::RouteAttrs = syn::parse_quote! { "/items" };
        assert_eq!(attrs.status_code, None);
    }

    #[test]
    fn byte_uploads_require_a_file_source_and_use_binary_cardinality() {
        let args = syn::parse_quote! {
            ordinary: Vec<u8>, #[file(alias = "data-file")] data: Option<Vec<u8>>,
            #[file] documents: Vec<Vec<u8>>, #[file(alias = "thumbnail")] thumb: UploadFile
        };
        let files = upload_parameters(&args).unwrap();
        assert_eq!(
            files
                .iter()
                .map(|f| (f.name.as_str(), f.required, f.multiple))
                .collect::<Vec<_>>(),
            [
                ("data-file", false, false),
                ("documents", true, true),
                ("thumbnail", true, false)
            ]
        );
        for args in [
            syn::parse_quote!(#[file] a: String),
            syn::parse_quote!(#[file] #[query] a: Vec<u8>),
            syn::parse_quote!(#[file(alias = "a")] b: Vec<u8>, a: UploadFile),
        ] {
            assert!(upload_parameters(&args).is_err());
        }
    }

    #[test]
    fn form_binding_uses_first_body_argument_and_combined_requiredness() {
        let args = syn::parse_quote! {
            other: Query<Filter>, #[form] caption: Option<String>, file: Option<UploadFile>
        };
        let form = form_inputs(&args).unwrap();
        assert_eq!(form.first, Some(1));
        assert!(!form.required);
        assert!(form.model.is_none());
        let args = syn::parse_quote! {
            file: Option<UploadFile>, fields: Valid<Form<Metadata>>
        };
        let form = form_inputs(&args).unwrap();
        assert_eq!(form.first, Some(0));
        assert!(form.required);
        let (index, model) = form.model.unwrap();
        assert_eq!(index, 1);
        assert_eq!(quote!(#model).to_string(), "Metadata");
    }

    #[test]
    fn form_arguments_reject_ambiguous_wire_names_and_mixed_body_owners() {
        for inputs in [
            syn::parse_quote!(#[form] file: String, file: UploadFile),
            syn::parse_quote!(#[form(alias = "tag")] a: String, #[form] tag: u16),
            syn::parse_quote!(#[form] one: u16, other: Json<Order>),
            syn::parse_quote!(#[form] one: String, other: Form<Order>),
            syn::parse_quote!(#[query] #[form] one: u16),
        ] {
            assert!(form_parameters(&inputs, &upload_parameters(&inputs).unwrap()).is_err());
        }
    }

    #[test]
    fn direct_bodies_use_typed_extractors_before_scalar_and_envelope_inference() {
        let mut inputs: Punctuated<FnArg, Token![,]> = syn::parse_quote! {
            #[body(validate, alias = "line")] order: Option<Order>,
            #[body] count: u32,
            label: Json<String>,
        };
        let handler = syn::parse_quote!(handler);
        let mut lowered = Vec::new();
        for (index, input) in inputs.iter_mut().enumerate() {
            lowered.push(lower_named_parameter(input, &handler, index).unwrap());
        }
        let order = lowered[0].as_ref().unwrap();
        assert!(
            order
                .body_factory
                .as_ref()
                .unwrap()
                .to_string()
                .contains("validated_body_parameter")
        );
        assert!(!lowered[1].as_ref().unwrap().optional);
        assert!(lowered[2].is_none());
        assert!(
            scalar_parameters(&inputs, &[])
                .unwrap()
                .iter()
                .all(Option::is_none)
        );
        let fields = typed_parameters(&inputs, &lowered, &[]).unwrap();
        assert_eq!(
            fields.iter().map(|f| f.name.as_deref()).collect::<Vec<_>>(),
            [Some("line"), Some("count"), Some("label")]
        );

        let mut single: Punctuated<FnArg, Token![,]> =
            syn::parse_quote!(#[body] amount: Option<u64>);
        let lowered = lower_named_parameter(single.first_mut().unwrap(), &handler, 0).unwrap();
        let fields = typed_parameters(&single, &[lowered], &[]).unwrap();
        assert!(!fields[0].embed);
        assert_eq!(fields[0].name.as_deref(), Some("amount"));
    }

    #[test]
    fn named_parameters_reject_ambiguous_sources_and_aliases() {
        let handler = syn::parse_quote!(route);
        for (mut argument, expected) in [
            (
                syn::parse_quote!(#[query] #[header] key: String),
                "choose one",
            ),
            (syn::parse_quote!(#[path] #[query] key: u64), "choose one"),
            (
                syn::parse_quote!(#[path] key: Option<u64>),
                "a path parameter is required",
            ),
            (
                syn::parse_quote!(#[body(embed)] #[query] key: Json<String>),
                "body parameter",
            ),
            (
                syn::parse_quote!(#[query(alias = "")] key: u32),
                "must not be empty",
            ),
            (
                syn::parse_quote!(#[header(alias = "a", alias = "b")] key: String),
                "expected one alias",
            ),
            (syn::parse_quote!(#[cookie] _: String), "binding name"),
        ] {
            let error = super::lower_named_parameter(&mut argument, &handler, 0).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn query_defaults_lower_to_optional_extraction_and_lazy_plain_values() {
        let handler = syn::parse_quote!(lookup);
        let mut inputs: Punctuated<FnArg, Token![,]> = syn::parse_quote! {
            #[query(default = 20, alias = "page-size")] size: PageSize,
            #[query(default = next_cursor())] cursor: u64,
            #[query(default = "guest".to_owned())] name: String,
        };
        for (index, input) in inputs.iter_mut().enumerate() {
            let lowered = lower_named_parameter(input, &handler, index)
                .unwrap()
                .unwrap();
            assert!(lowered.optional);
            let ty = extract_param_type(input).unwrap();
            let (extractor, required) = unwrap_extractor(ty);
            assert!(!required);
            assert!(generic_types(extractor, "QueryParam").is_some());
            let expression: syn::Expr =
                syn::parse2(lowered.argument(&syn::parse_quote!(value))).unwrap();
            let syn::Expr::MethodCall(call) = expression else {
                panic!("defaulted arguments must unwrap optional values lazily")
            };
            assert_eq!(call.method, "unwrap_or_else");
            assert!(matches!(call.args.first(), Some(syn::Expr::Closure(_))));
            if index != 0 {
                assert!(lowered.default_schema.is_none());
            } else {
                let metadata = lowered.default_schema.as_ref().unwrap().to_string();
                assert!(metadata.contains("query_param_default"));
                assert!(metadata.contains("serde_json :: to_value :: < PageSize > (20)"));
            }
            if index == 0 {
                assert!(
                    lowered
                        .marker
                        .unwrap()
                        .to_string()
                        .contains("\"page-size\"")
                );
            }
        }
        assert!(
            scalar_parameters(&inputs, &[])
                .unwrap()
                .iter()
                .all(Option::is_none)
        );
    }

    #[test]
    fn query_default_metadata_accepts_only_literal_forms() {
        for source in [
            "10",
            "18446744073709551615u64",
            "-4",
            "0.1",
            "-0.1f32",
            "true",
            "\"guest\"",
            "[1, 2, -3]",
            "([false, true])",
        ] {
            let expression = syn::parse_str(source).unwrap();
            assert!(static_query_default(&expression), "{source}");
        }
        for source in [
            "next_limit()",
            "DEFAULT_LIMIT",
            "value.to_string()",
            "10.to_string()",
            "\"guest\".to_owned()",
            "\"guest\".to_string()",
            "[]",
            "[[]]",
            "\"guest\".replace(\"g\", \"b\")",
            "[next_limit(), 2]",
            "vec![1, 2]",
            "{ calls.fetch_add(1, Ordering::Relaxed); 20 }",
            "-next_limit()",
        ] {
            let expression = syn::parse_str(source).unwrap();
            assert!(!static_query_default(&expression), "{source}");
        }
    }

    #[test]
    fn query_defaults_reject_ambiguous_optional_and_other_source_contracts() {
        let handler = syn::parse_quote!(lookup);
        for (mut argument, expected) in [
            (
                syn::parse_quote!(#[query(default = 10)] size: Option<u64>),
                "remove Option",
            ),
            (
                syn::parse_quote!(#[path(default = 10)] size: u64),
                "only on query",
            ),
            (
                syn::parse_quote!(#[header(default = 10)] size: u64),
                "only on query",
            ),
            (
                syn::parse_quote!(#[cookie(default = 10)] size: u64),
                "only on query",
            ),
            (
                syn::parse_quote!(#[query(default = 10, default = 20)] size: u64),
                "one default",
            ),
            (
                syn::parse_quote!(#[query(default)] size: u64),
                "expected `=`",
            ),
        ] {
            let error = lower_named_parameter(&mut argument, &handler, 0).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn named_path_arguments_select_wire_names_before_scalar_query_inference() {
        let handler = syn::parse_quote!(lookup);
        let mut inputs: Punctuated<FnArg, Token![,]> = syn::parse_quote! {
            #[path(alias = "item_id")] id: u64,
            #[path] r#type: String,
        };
        for (index, input) in inputs.iter_mut().enumerate() {
            let lowered = lower_named_parameter(input, &handler, index)
                .unwrap()
                .expect("named path lowering");
            assert!(!lowered.optional);
            let marker = lowered.marker.unwrap().to_string();
            assert!(marker.contains("fastapi_core :: extract :: PathName"));
            assert!(marker.contains(if index == 0 {
                "\"item_id\""
            } else {
                "\"type\""
            }));
            let ty = extract_param_type(input).unwrap();
            assert!(quote!(#ty).to_string().contains("PathParam"));
        }
        assert!(
            scalar_parameters(&inputs, &[])
                .unwrap()
                .iter()
                .all(Option::is_none)
        );
        strip_parameter_sources(&mut inputs);
        assert!(inputs.iter().all(|input| {
            matches!(input, FnArg::Typed(parameter) if parameter.attrs.is_empty())
        }));
    }

    #[test]
    fn projection_options_require_a_model_and_reject_duplicates() {
        for source in [
            r#""/x", response_model_exclude_none"#,
            r#""/x", response_model_by_alias = false"#,
            r#""/x", response_model_exclude_defaults"#,
            r#""/x", response_model_exclude = ["secret"]"#,
            r#""/x", response_model_include = []"#,
            r#""/x", response_model = Model, response_model_include = [], response_model_include = []"#,
            r#""/x", response_model = Model, response_model_exclude = [], response_model_exclude = []"#,
            r#""/x", response_model = Model, response_model_exclude_none, response_model_exclude_none = false"#,
            r#""/x", response_model = Model, response_model_by_alias, response_model_by_alias = false"#,
            r#""/x", response_model = Model, response_model_exclude_defaults = false, response_model_exclude_defaults"#,
            r#""/x", response_model = Model, response_model_by_alias = 1"#,
            r#""/x", response_model = Model, response_model_exclude_defaults = default_policy()"#,
            r#""/x", response_model = Model, response_model_include = [1]"#,
        ] {
            assert!(
                syn::parse_str::<super::RouteAttrs>(source).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn response_alias_and_default_options_accept_flags_and_explicit_booleans() {
        let implicit: RouteAttrs = syn::parse_quote! {
            "/items", response_model = Item, response_model_by_alias, response_model_exclude_defaults,
        };
        assert_eq!(implicit.response_model_by_alias, Some(true));
        assert_eq!(implicit.response_model_exclude_defaults, Some(true));
        let explicit: RouteAttrs = syn::parse_quote! {
            "/items", response_model_by_alias = false, response_model = Item,
            response_model_exclude_defaults = false,
        };
        assert_eq!(explicit.response_model_by_alias, Some(false));
        assert_eq!(explicit.response_model_exclude_defaults, Some(false));
        let omitted: RouteAttrs = syn::parse_quote! { "/items", response_model = Item };
        assert_eq!(omitted.response_model_by_alias, None);
        assert_eq!(omitted.response_model_exclude_defaults, None);
    }

    #[test]
    fn route_status_rejects_informational_invalid_and_duplicate_codes() {
        for status in [0_u16, 99, 100, 101, 199, 600, 999] {
            let error =
                syn::parse2::<super::RouteAttrs>(quote::quote! { "/items", status_code = #status })
                    .err()
                    .expect("invalid final response status");
            assert!(error.to_string().contains("between 200 and 599"));
        }
        let error = syn::parse2::<super::RouteAttrs>(
            quote::quote! { "/items", status_code = 201, status_code = 202 },
        )
        .err()
        .expect("duplicate status");
        assert!(error.to_string().contains("only be specified once"));
    }

    #[test]
    fn multiple_json_parameters_keep_names_models_and_requiredness() {
        let inputs = syn::parse_quote! {
            ctx: &Cx,
            Valid(Json(item)): Valid<Json<Item>>,
            actor: fastapi_rust::Json<Actor>,
            note: Option<Valid<Json<String>>>,
            r#type: Json<u64>
        };
        let fields = json_body_parameters(&inputs).unwrap();
        assert_eq!(fields.len(), 4);
        assert_eq!(
            fields
                .iter()
                .map(|field| (field.index, field.name.as_str(), field.info.required))
                .collect::<Vec<_>>(),
            [
                (1, "item", true),
                (2, "actor", true),
                (3, "note", false),
                (4, "type", true)
            ]
        );
        assert_eq!(fields[0].info.type_name, "Item");
        assert_eq!(fields[1].info.type_name, "Actor");
        assert_eq!(fields[2].info.type_name, "String");
        assert_eq!(fields[3].info.type_name, "u64");
    }

    #[test]
    fn embedded_json_uses_the_wire_name_for_single_or_shared_fields() {
        let single = syn::parse_quote! { #[body(embed)] r#type: Option<Json<i64>> };
        let fields = json_body_parameters(&single).unwrap();
        assert_eq!(fields[0].name, "type");
        assert!(!fields[0].info.required);

        let mixed = syn::parse_quote! {
            #[body(embed, alias = "pair-values")] Json((a, b)): Json<(u8, u8)>,
            #[body(alias = "ITEM")] item: Valid<Json<Item>>,
            note: Json<String>
        };
        let fields = json_body_parameters(&mixed).unwrap();
        assert_eq!(
            fields
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            ["pair-values", "ITEM", "note"]
        );
    }

    #[test]
    fn invalid_json_envelopes_have_compile_time_diagnostics() {
        for (inputs, diagnostic) in [
            (
                syn::parse_quote! { #[body(embed)] q: Query<Fields> },
                "requires a Json<T>",
            ),
            (
                syn::parse_quote! { #[body(embed)] f: Form<Fields> },
                "requires a Json<T>",
            ),
            (
                syn::parse_quote! { #[body(alias = "value")] a: Json<u8>, value: Json<u8> },
                "declared more than once",
            ),
            (
                syn::parse_quote! { #[body(embed)] _: Json<u8> },
                "give each JSON body parameter a field name",
            ),
            (
                syn::parse_quote! { #[body()] a: Json<u8> },
                "use #[body(embed)]",
            ),
            (
                syn::parse_quote! { #[body(embed, embed)] a: Json<u8> },
                "each at most once",
            ),
            (
                syn::parse_quote! { #[body(alias = "a", alias = "b")] a: Json<u8> },
                "each at most once",
            ),
            (
                syn::parse_quote! { #[body(embed)] #[body(alias = "a")] a: Json<u8> },
                "use one #[body",
            ),
        ] {
            assert!(
                json_body_parameters(&inputs)
                    .err()
                    .expect("invalid body parameter")
                    .to_string()
                    .contains(diagnostic)
            );
        }
    }

    #[test]
    fn multiple_body_parameters_reject_incompatible_encodings() {
        for inputs in [
            syn::parse_quote! { item: Json<Item>, form: Form<Fields> },
            syn::parse_quote! { first: Form<Fields>, second: Valid<Form<Fields>> },
            syn::parse_quote! { item: Json<Item>, form: OAuth2PasswordRequestForm },
            syn::parse_quote! { form: MultipartForm, item: Option<Json<Item>> },
            syn::parse_quote! { stream: MultipartStream, item: Json<Item> },
            syn::parse_quote! { stream: Option<MultipartStream>, form: MultipartForm },
        ] {
            let error = json_body_parameters(&inputs).err().expect("body conflict");
            assert!(
                error
                    .to_string()
                    .contains("multiple body parameters must all use Json<T>")
            );
        }
    }

    #[test]
    fn shared_json_body_requires_unique_unambiguous_field_bindings() {
        for inputs in [
            syn::parse_quote! { _: Json<Item>, actor: Json<Actor> },
            syn::parse_quote! { Json((first, second)): Json<(u64, u64)>, actor: Json<Actor> },
        ] {
            let error = json_body_parameters(&inputs)
                .err()
                .expect("ambiguous field");
            assert!(
                error
                    .to_string()
                    .contains("give each JSON body parameter a field name")
            );
        }
        let duplicate = syn::parse_quote! { item: Json<Item>, Json(item): Json<Actor> };
        let error = json_body_parameters(&duplicate)
            .err()
            .expect("duplicate field");
        assert!(
            error
                .to_string()
                .contains("field 'item' is declared more than once")
        );

        // A sole body still consumes the whole JSON document and can freely destructure it.
        let single = syn::parse_quote! { Json((first, second)): Json<(u64, u64)> };
        assert!(json_body_parameters(&single).unwrap().is_empty());
        let multipart = syn::parse_quote! { fields: Form<Fields>, file: UploadFile };
        assert!(json_body_parameters(&multipart).unwrap().is_empty());
    }

    #[test]
    fn oauth2_token_forms_describe_their_wire_body() {
        for ty in [
            syn::parse_quote! { OAuth2PasswordRequestForm },
            syn::parse_quote! { fastapi_rust::OAuth2PasswordRequestFormStrict },
        ] {
            let info = extract_body_info(&ty).expect("OAuth2 form body metadata");
            assert_eq!(info.content_type, FORM_CONTENT_TYPE);
            assert!(info.required);
            assert_eq!(quote! { #ty }.to_string(), {
                let model = info.ty;
                quote! { #model }.to_string()
            });
        }
        let ty = syn::parse_quote! { Option<fastapi_rust::OAuth2PasswordRequestForm> };
        let info = extract_body_info(&ty).expect("optional OAuth2 form metadata");
        assert!(!info.required);
        assert_eq!(info.type_name, "OAuth2PasswordRequestForm");
        assert_eq!(info.content_type, FORM_CONTENT_TYPE);

        let unrelated = syn::parse_quote! { OAuth2PasswordBearer };
        assert!(extract_body_info(&unrelated).is_none());
    }
    use super::*;

    #[test]
    fn test_extract_path_params_empty() {
        assert!(extract_path_params("/users").is_empty());
        assert!(extract_path_params("/api/v1/items").is_empty());
        assert!(extract_path_params("/").is_empty());
    }

    #[test]
    fn test_extract_path_params_single() {
        assert_eq!(extract_path_params("/users/{id}"), vec!["id"]);
        assert_eq!(extract_path_params("/items/{item_id}"), vec!["item_id"]);
    }

    #[test]
    fn test_extract_path_params_multiple() {
        assert_eq!(
            extract_path_params("/users/{user_id}/posts/{post_id}"),
            vec!["user_id", "post_id"]
        );
        assert_eq!(
            extract_path_params("/api/v1/{org}/{repo}/issues/{id}"),
            vec!["org", "repo", "id"]
        );
    }

    #[test]
    fn test_extract_path_params_with_type_hints() {
        assert_eq!(extract_path_params("/items/{id:int}"), vec!["id"]);
        assert_eq!(
            extract_path_params("/users/{uuid:uuid}/files/{path:path}"),
            vec!["uuid", "path"]
        );
        assert_eq!(extract_path_params("/values/{val:float}"), vec!["val"]);
    }

    #[test]
    fn test_extract_path_params_mixed() {
        assert_eq!(
            extract_path_params("/api/{version}/users/{id:int}/profile"),
            vec!["version", "id"]
        );
    }

    #[test]
    fn test_is_context_type_cx() {
        // Test &Cx is recognized as context type
        let ty: Type = syn::parse_quote! { &Cx };
        assert!(is_context_type(&ty));
    }

    #[test]
    fn test_is_context_type_request_context() {
        // Test &RequestContext is recognized as context type
        let ty: Type = syn::parse_quote! { &RequestContext };
        assert!(is_context_type(&ty));
    }

    #[test]
    fn test_is_context_type_request() {
        // Test &mut Request is recognized as context type
        let ty: Type = syn::parse_quote! { &mut Request };
        assert!(is_context_type(&ty));
    }

    #[test]
    fn test_is_context_type_non_context() {
        // Test Path<i64> is not a context type
        let ty: Type = syn::parse_quote! { Path<i64> };
        assert!(!is_context_type(&ty));

        // Test Json<T> is not a context type
        let ty: Type = syn::parse_quote! { Json<User> };
        assert!(!is_context_type(&ty));
    }

    #[test]
    fn test_get_return_type_unit() {
        use syn::ReturnType;

        let ret: ReturnType = syn::parse_quote! {};
        let result = get_return_type(&ret);
        assert!(result.is_some());
    }

    #[test]
    fn test_get_return_type_concrete() {
        use syn::ReturnType;

        let ret: ReturnType = syn::parse_quote! { -> Response };
        let result = get_return_type(&ret);
        assert!(result.is_some());
    }

    #[test]
    fn test_get_return_type_impl_trait() {
        use syn::ReturnType;

        let ret: ReturnType = syn::parse_quote! { -> impl IntoResponse };
        let result = get_return_type(&ret);
        // impl Trait should return None (compiler validates)
        assert!(result.is_none());
    }

    #[test]
    fn test_route_attrs_path_only() {
        let attrs: RouteAttrs = syn::parse_quote! { "/users" };
        assert_eq!(attrs.path.value(), "/users");
        assert!(attrs.summary.is_none());
        assert!(attrs.description.is_none());
        assert!(attrs.operation_id.is_none());
        assert!(attrs.tags.is_empty());
        assert!(!attrs.deprecated);
    }

    #[test]
    fn test_route_attrs_reject_invalid_path_grammar() {
        for path in [
            "users",
            "/users/{id",
            "/users/id}",
            "/users/prefix{id}",
            "/users/{id}suffix",
            "/users/{{id}}",
            "/users/{}",
            "/users/{1id}",
            "/users/{user-id}",
            "/users/{id}/{id}",
            "/users/{id:unknown}",
            "/users/{id:int:float}",
            "/files/{*tail}/more",
            "/files/{tail:path}/more",
            "/files/{*tail}/",
            "/files/{tail:path}/",
        ] {
            let literal = LitStr::new(path, Span::call_site());
            assert!(
                syn::parse2::<RouteAttrs>(quote! { #literal }).is_err(),
                "invalid route pattern was accepted: {path}"
            );
        }
    }

    #[test]
    fn test_route_attrs_accept_supported_path_grammar() {
        for path in [
            "",
            "/",
            "/users/",
            "/café/日本語",
            "/users//{id}",
            "/users/{id}",
            "/users/{name:str}",
            "/users/{id:int}",
            "/measurements/{value:float}",
            "/users/{id:uuid}",
            "/files/{tail:path}",
            "/files/{*tail}",
        ] {
            let literal = LitStr::new(path, Span::call_site());
            let attrs = syn::parse2::<RouteAttrs>(quote! { #literal })
                .unwrap_or_else(|error| panic!("valid route pattern rejected: {path}: {error}"));
            assert_eq!(attrs.path.value(), path);
        }
    }

    #[test]
    fn test_route_attrs_with_summary() {
        let attrs: RouteAttrs = syn::parse_quote! { "/users", summary = "List all users" };
        assert_eq!(attrs.path.value(), "/users");
        assert_eq!(attrs.summary.as_deref(), Some("List all users"));
    }

    #[test]
    fn test_route_attrs_with_description() {
        let attrs: RouteAttrs =
            syn::parse_quote! { "/users", description = "A detailed description" };
        assert_eq!(attrs.path.value(), "/users");
        assert_eq!(attrs.description.as_deref(), Some("A detailed description"));
    }

    #[test]
    fn test_route_attrs_with_operation_id() {
        let attrs: RouteAttrs = syn::parse_quote! { "/users", operation_id = "getUsers" };
        assert_eq!(attrs.path.value(), "/users");
        assert_eq!(attrs.operation_id.as_deref(), Some("getUsers"));
    }

    #[test]
    fn test_route_attrs_with_single_tag() {
        let attrs: RouteAttrs = syn::parse_quote! { "/users", tags = "users" };
        assert_eq!(attrs.path.value(), "/users");
        assert_eq!(attrs.tags, vec!["users"]);
    }

    #[test]
    fn test_route_attrs_with_multiple_tags() {
        let attrs: RouteAttrs = syn::parse_quote! { "/users", tags = ["users", "api", "v1"] };
        assert_eq!(attrs.path.value(), "/users");
        assert_eq!(attrs.tags, vec!["users", "api", "v1"]);
    }

    #[test]
    fn test_route_attrs_deprecated() {
        let attrs: RouteAttrs = syn::parse_quote! { "/users", deprecated };
        assert_eq!(attrs.path.value(), "/users");
        assert!(attrs.deprecated);
    }

    #[test]
    fn test_route_attrs_all_options() {
        let attrs: RouteAttrs = syn::parse_quote! {
            "/items/{id}",
            summary = "Get an item",
            description = "Retrieves an item by its unique identifier",
            operation_id = "getItemById",
            tags = ["items", "crud"],
            deprecated
        };
        assert_eq!(attrs.path.value(), "/items/{id}");
        assert_eq!(attrs.summary.as_deref(), Some("Get an item"));
        assert_eq!(
            attrs.description.as_deref(),
            Some("Retrieves an item by its unique identifier")
        );
        assert_eq!(attrs.operation_id.as_deref(), Some("getItemById"));
        assert_eq!(attrs.tags, vec!["items", "crud"]);
        assert!(attrs.deprecated);
    }

    #[test]
    fn test_route_attrs_trailing_comma() {
        let attrs: RouteAttrs = syn::parse_quote! { "/users", summary = "Test", };
        assert_eq!(attrs.path.value(), "/users");
        assert_eq!(attrs.summary.as_deref(), Some("Test"));
    }

    #[test]
    fn test_extract_body_info_json() {
        let ty: Type = syn::parse_quote! { Json<CreateUser> };
        let info = extract_body_info(&ty);
        assert!(info.is_some());
        let info = info.unwrap();
        assert_eq!(info.type_name, "CreateUser");
        assert_eq!(info.content_type, "application/json");
        assert!(info.required);
    }

    #[test]
    fn test_extract_body_info_optional_json() {
        let ty: Type = syn::parse_quote! { Option<Json<UpdateUser>> };
        let info = extract_body_info(&ty);
        assert!(info.is_some());
        let info = info.unwrap();
        assert_eq!(info.type_name, "UpdateUser");
        assert_eq!(info.content_type, "application/json");
        assert!(!info.required); // Optional body is not required
    }

    #[test]
    fn test_extract_body_info_non_body() {
        // Path extractor is not a body extractor
        let ty: Type = syn::parse_quote! { Path<i64> };
        assert!(extract_body_info(&ty).is_none());

        // Query extractor is not a body extractor
        let ty: Type = syn::parse_quote! { Query<Params> };
        assert!(extract_body_info(&ty).is_none());

        // Header extractor is not a body extractor
        let ty: Type = syn::parse_quote! { Header<ContentType> };
        assert!(extract_body_info(&ty).is_none());
    }

    #[test]
    fn streaming_multipart_declares_its_media_type_and_optional_body() {
        for (ty, required) in [
            (syn::parse_quote! { MultipartStream }, true),
            (
                syn::parse_quote! { Option<fastapi_rust::MultipartStream> },
                false,
            ),
        ] {
            let info = extract_body_info(&ty).expect("streaming multipart body metadata");
            assert_eq!(info.type_name, "MultipartStream");
            assert_eq!(info.content_type, MULTIPART_CONTENT_TYPE);
            assert_eq!(info.required, required);
        }
    }

    #[test]
    fn test_extract_type_name_simple() {
        let ty: Type = syn::parse_quote! { User };
        assert_eq!(extract_type_name(&ty), "User");

        let ty: Type = syn::parse_quote! { CreateUserRequest };
        assert_eq!(extract_type_name(&ty), "CreateUserRequest");
    }

    #[test]
    fn test_extract_type_name_vec() {
        let ty: Type = syn::parse_quote! { Vec<Item> };
        // For generic types, we just get the outer type name
        assert_eq!(extract_type_name(&ty), "Vec");
    }
}
