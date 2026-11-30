//! OpenAPI/JSON Schema derive macro implementation.
//!
//! This module provides the `#[derive(JsonSchema)]` macro for generating
//! OpenAPI 3.1 JSON Schema from Rust types.
//!
//! # Supported Types
//!
//! - Primitive types: String, &str, i8-i64, u8-u64, f32, f64, bool
//! - Collections: `Vec<T>`, `Option<T>`, `HashMap<K, V>`
//! - Custom structs, flattened object/map fields, and transparent wrappers
//! - Serde enums: external, internal, adjacent, and untagged representations,
//!   including symmetric renames, skipped fields/variants, and ordered tuples.
//!
//! Enum options requiring separate input/output schemas or custom codecs are
//! rejected with a diagnostic instead of generating an incorrect wire schema.
//!
//! # Attributes
//!
//! - `#[schema(title = "...")]` - Set schema title
//! - `#[schema(description = "...")]` - Set schema description
//! - `#[schema(format = "...")]` - Override format (e.g., "email", "date-time")
//! - `#[schema(nullable)]` - Mark field as nullable
//! - `#[schema(skip)]` - Skip field in schema generation
//!
//! `#[validate(length(...))]`, numeric ranges, and portable regular expressions
//! are included in the generated schema. Email/URL validators add format hints;
//! Other regex syntax is retained as `x-validation-pattern` instead of being
//! mislabeled as an ECMAScript-compatible JSON Schema pattern.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::ext::IdentExt;
use syn::{
    Attribute, Data, DataEnum, DeriveInput, Expr, ExprLit, Fields, GenericArgument, Lit, Meta,
    MetaNameValue, PathArguments, Type, parse_macro_input,
};

/// Schema attributes parsed from `#[schema(...)]`.
#[derive(Default)]
struct SchemaAttrs {
    title: Option<String>,
    description: Option<String>,
    format: Option<String>,
    nullable: bool,
    skip: bool,
}

/// Serde enum representation options, validated together before expansion.
#[derive(Default)]
struct SerdeEnumTagging {
    tag: Option<String>,
    content: Option<String>,
    untagged: bool,
}

/// Symmetric serde field naming and defaults shared by input/output schemas.
// These independent Serde attributes may coexist; they are not exclusive states.
#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
struct SerdeSchemaAttrs {
    rename: Option<String>,
    rename_all: Option<String>,
    rename_all_fields: Option<String>,
    tagging: SerdeEnumTagging,
    deny_unknown_fields: bool,
    default: bool,
    skip: bool,
    flatten: bool,
    transparent: bool,
}

impl SerdeSchemaAttrs {
    fn from_attributes(attributes: &[Attribute]) -> Self {
        let mut result = Self::default();
        for attribute in attributes
            .iter()
            .filter(|attribute| attribute.path().is_ident("serde"))
        {
            let Ok(items) = attribute.parse_args_with(
                syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
            ) else {
                continue;
            };
            for item in items {
                match item {
                    Meta::Path(path) if path.is_ident("default") => result.default = true,
                    Meta::Path(path) if path.is_ident("skip") => result.skip = true,
                    Meta::Path(path) if path.is_ident("flatten") => result.flatten = true,
                    Meta::Path(path) if path.is_ident("transparent") => result.transparent = true,
                    Meta::Path(path) if path.is_ident("untagged") => result.tagging.untagged = true,
                    Meta::Path(path) if path.is_ident("deny_unknown_fields") => {
                        result.deny_unknown_fields = true;
                    }
                    Meta::NameValue(value) if value.path.is_ident("default") => {
                        result.default = true;
                    }
                    Meta::NameValue(value) => {
                        if let Expr::Lit(ExprLit {
                            lit: Lit::Str(name),
                            ..
                        }) = value.value
                        {
                            if value.path.is_ident("rename") {
                                result.rename = Some(name.value());
                            } else if value.path.is_ident("rename_all") {
                                result.rename_all = Some(name.value());
                            } else if value.path.is_ident("rename_all_fields") {
                                result.rename_all_fields = Some(name.value());
                            } else if value.path.is_ident("tag") {
                                result.tagging.tag = Some(name.value());
                            } else if value.path.is_ident("content") {
                                result.tagging.content = Some(name.value());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        result
    }
}

impl SchemaAttrs {
    fn from_attributes(attrs: &[Attribute]) -> Self {
        let mut result = Self::default();

        for attr in attrs {
            if !attr.path().is_ident("schema") {
                continue;
            }

            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("title") {
                    if let Ok(value) = meta.value()
                        && let Ok(Lit::Str(s)) = value.parse::<Lit>()
                    {
                        result.title = Some(s.value());
                    }
                } else if meta.path.is_ident("description") {
                    if let Ok(value) = meta.value()
                        && let Ok(Lit::Str(s)) = value.parse::<Lit>()
                    {
                        result.description = Some(s.value());
                    }
                } else if meta.path.is_ident("format") {
                    if let Ok(value) = meta.value()
                        && let Ok(Lit::Str(s)) = value.parse::<Lit>()
                    {
                        result.format = Some(s.value());
                    }
                } else if meta.path.is_ident("nullable") {
                    result.nullable = true;
                } else if meta.path.is_ident("skip") {
                    result.skip = true;
                }
                Ok(())
            });
        }

        // Also check doc comments for description
        if result.description.is_none() {
            result.description = extract_doc_comment(attrs);
        }

        result
    }
}

/// Extract doc comments from attributes.
fn extract_doc_comment(attrs: &[Attribute]) -> Option<String> {
    let docs: Vec<String> = attrs
        .iter()
        .filter_map(|attr| {
            if !attr.path().is_ident("doc") {
                return None;
            }
            match &attr.meta {
                Meta::NameValue(MetaNameValue {
                    value:
                        Expr::Lit(ExprLit {
                            lit: Lit::Str(s), ..
                        }),
                    ..
                }) => Some(s.value().trim().to_string()),
                _ => None,
            }
        })
        .collect();

    if docs.is_empty() {
        None
    } else {
        Some(docs.join("\n"))
    }
}

/// Information about a struct field.
struct FieldInfo {
    name: String,
    ty: Type,
    attrs: SchemaAttrs,
    validation: crate::validate::FieldValidation,
    is_optional: bool,
}

/// Analyze a type to determine if it's Option<T> and extract T if so.
fn unwrap_option_type(ty: &Type) -> Option<&Type> {
    if let Type::Path(type_path) = ty
        && let Some(segment) = type_path.path.segments.last()
        && segment.ident == "Option"
        && let PathArguments::AngleBracketed(args) = &segment.arguments
        && let Some(GenericArgument::Type(inner)) = args.args.first()
    {
        return Some(inner);
    }
    None
}

/// Generate schema code for a type.
#[allow(clippy::too_many_lines)]
fn generate_type_schema(ty: &Type) -> TokenStream2 {
    // Check if it's Option<T>
    if let Some(inner) = unwrap_option_type(ty) {
        let inner_schema = generate_type_schema(inner);
        return quote! {
            {
                let schema = #inner_schema;
                schema.nullable()
            }
        };
    }

    // Check for known types
    if let Type::Path(type_path) = ty
        && let Some(segment) = type_path.path.segments.last()
    {
        let ident_str = segment.ident.to_string();

        return match ident_str.as_str() {
            // String types
            "String" | "str" => quote! {
                fastapi_openapi::Schema::string()
            },

            // Integer types
            "i8" => quote! {
                fastapi_openapi::Schema::integer(Some("int8"))
            },
            "i16" => quote! {
                fastapi_openapi::Schema::integer(Some("int16"))
            },
            "i32" => quote! {
                fastapi_openapi::Schema::integer(Some("int32"))
            },
            "i64" | "isize" => quote! {
                fastapi_openapi::Schema::integer(Some("int64"))
            },
            "u8" => quote! {
                fastapi_openapi::Schema::integer(Some("uint8"))
            },
            "u16" => quote! {
                fastapi_openapi::Schema::integer(Some("uint16"))
            },
            "u32" => quote! {
                fastapi_openapi::Schema::integer(Some("uint32"))
            },
            "u64" | "usize" => quote! {
                fastapi_openapi::Schema::integer(Some("uint64"))
            },

            // Float types
            "f32" => quote! {
                fastapi_openapi::Schema::number(Some("float"))
            },
            "f64" => quote! {
                fastapi_openapi::Schema::number(Some("double"))
            },

            // Boolean
            "bool" => quote! {
                fastapi_openapi::Schema::boolean()
            },

            // Vec<T>
            "Vec" => {
                if let PathArguments::AngleBracketed(args) = &segment.arguments
                    && let Some(GenericArgument::Type(inner)) = args.args.first()
                {
                    let inner_schema = generate_type_schema(inner);
                    return quote! {
                        fastapi_openapi::Schema::array(#inner_schema)
                    };
                }
                // Fallback for Vec without type args
                quote! {
                    fastapi_openapi::Schema::array(fastapi_openapi::Schema::Boolean(true))
                }
            }

            // HashMap<K, V>
            "HashMap" | "BTreeMap" => {
                if let PathArguments::AngleBracketed(args) = &segment.arguments {
                    let mut args_iter = args.args.iter();
                    let _key = args_iter.next(); // Skip key type (assumed to be string)
                    if let Some(GenericArgument::Type(value_ty)) = args_iter.next() {
                        let value_schema = generate_type_schema(value_ty);
                        return quote! {
                            fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
                                title: None,
                                description: None,
                                properties: std::collections::HashMap::new(),
                                required: Vec::new(),
                                additional_properties: Some(Box::new(#value_schema)),
                            })
                        };
                    }
                }
                // Fallback
                quote! {
                    fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema::default())
                }
            }

            // Other types - use JsonSchema trait if implemented, otherwise reference
            _ => {
                // For custom types, try to call their JsonSchema implementation
                quote! {
                    __fastapi_schema_generator.subschema::<#ty>()
                }
            }
        };
    }

    // Fallback: preserve the shared graph for custom and compound types.
    quote! {
        __fastapi_schema_generator.subschema::<#ty>()
    }
}

/// Translate only the runtime's simple ASCII regex subset with identical
/// matching semantics. Groups, flags and class set operations are not supported
/// by the runtime matcher. `$` must mean the absolute end (including when the
/// input ends with a newline), so use an ECMAScript negative lookahead there.
fn portable_pattern(pattern: &str) -> Option<String> {
    if !pattern.is_ascii()
        || [
            "(", ")", "|", "{", "}", "&&", "--", "~~", "[:", "[^", "+?", "*?", "??",
        ]
        .iter()
        .any(|syntax| pattern.contains(syntax))
    {
        return None;
    }
    let mut output = String::with_capacity(pattern.len());
    let mut in_class = false;
    let mut class_start = false;
    let mut chars = pattern.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '\\' => {
                let (_, escaped) = chars.next()?;
                if in_class
                    || (escaped.is_ascii_alphanumeric() && escaped != 'd')
                    || (escaped == '$' && chars.peek().is_none())
                {
                    return None;
                }
                if escaped == 'd' {
                    output.push_str("[0-9]");
                } else {
                    output.push('\\');
                    output.push(escaped);
                }
            }
            '[' if in_class => return None,
            '[' => {
                in_class = true;
                class_start = true;
                output.push(ch);
            }
            ']' => {
                if !in_class || class_start {
                    return None;
                }
                in_class = false;
                output.push(ch);
            }
            '.' if !in_class => return None,
            '^' if !in_class && index != 0 => return None,
            '$' if !in_class => {
                if chars.peek().is_some() {
                    return None;
                }
                output.push_str("(?![\\s\\S])");
            }
            _ => {
                class_start = false;
                output.push(ch);
            }
        }
    }
    Some(output)
}

/// Use the same parsed validators as Validate, keeping their schema description
/// attached to the complete field type (including aliases and optional values).
fn generate_field_schema(
    ty: &Type,
    attrs: &SchemaAttrs,
    validation: &crate::validate::FieldValidation,
) -> TokenStream2 {
    fn option_tokens<T: quote::ToTokens>(value: Option<T>) -> TokenStream2 {
        value.map_or_else(|| quote! { None }, |value| quote! { Some(#value) })
    }

    let schema = generate_type_schema(ty);
    let minimum = option_tokens(validation.range_ge);
    let maximum = option_tokens(validation.range_le);
    let exclusive_minimum = option_tokens(validation.range_gt);
    let exclusive_maximum = option_tokens(validation.range_lt);
    let min_length = option_tokens(validation.length_min);
    let max_length = option_tokens(validation.length_max);
    let (pattern, validation_pattern) = validation.regex.as_ref().map_or_else(
        || (quote! { None }, quote! { None }),
        |pattern| {
            portable_pattern(pattern).map_or_else(
                || (quote! { None }, quote! { Some(#pattern.to_string()) }),
                |portable| (quote! { Some(#portable.to_string()) }, quote! { None }),
            )
        },
    );
    let format = attrs
        .format
        .as_deref()
        .or(if validation.email {
            Some("email")
        } else {
            None
        })
        .or(if validation.url { Some("uri") } else { None })
        .map(|format| quote! { .with_format(#format) });
    let nullable = attrs.nullable.then(|| quote! { .nullable() });

    quote! {
        (#schema)
            #format
            .with_constraints(fastapi_openapi::SchemaConstraints {
                minimum: #minimum,
                maximum: #maximum,
                exclusive_minimum: #exclusive_minimum,
                exclusive_maximum: #exclusive_maximum,
                pattern: #pattern,
                validation_pattern: #validation_pattern,
                ..fastapi_openapi::SchemaConstraints::default()
            })
            .with_length_bounds(#min_length, #max_length)
            #nullable
    }
}

/// Validate representations whose shape must be shared by input/output schemas.
/// Custom codecs and directional names require an explicit implementation.
fn serde_representation_attrs(
    attributes: &[Attribute],
    allow_struct_composition: bool,
) -> syn::Result<SerdeSchemaAttrs> {
    for attribute in attributes
        .iter()
        .filter(|attr| attr.path().is_ident("serde"))
    {
        let items = attribute.parse_args_with(
            syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
        )?;
        for item in items {
            let path = item.path();
            let unsupported = [
                "other",
                "skip_serializing",
                "skip_deserializing",
                "skip_serializing_if",
                "serialize_with",
                "deserialize_with",
                "with",
                "from",
                "try_from",
                "into",
                "field_identifier",
                "variant_identifier",
            ]
            .iter()
            .any(|name| path.is_ident(name));
            let directional = matches!(&item, Meta::List(_))
                && ["rename", "rename_all", "rename_all_fields"]
                    .iter()
                    .any(|name| path.is_ident(name));
            let incompatible_shape = if allow_struct_composition {
                ["tag", "content", "untagged"]
                    .iter()
                    .any(|name| path.is_ident(name))
            } else {
                path.is_ident("flatten") || path.is_ident("transparent")
            };
            if unsupported
                || directional
                || incompatible_shape
                || (!allow_struct_composition && path.is_ident("alias"))
            {
                return Err(syn::Error::new_spanned(
                    &item,
                    "JsonSchema cannot infer this Serde representation; implement JsonSchema explicitly",
                ));
            }
            if let Meta::NameValue(value) = &item
                && (path.is_ident("rename_all") || path.is_ident("rename_all_fields"))
                && let Expr::Lit(ExprLit {
                    lit: Lit::Str(rule),
                    ..
                }) = &value.value
                && !matches!(
                    rule.value().as_str(),
                    "lowercase"
                        | "UPPERCASE"
                        | "PascalCase"
                        | "camelCase"
                        | "snake_case"
                        | "SCREAMING_SNAKE_CASE"
                        | "kebab-case"
                        | "SCREAMING-KEBAB-CASE"
                )
            {
                return Err(syn::Error::new_spanned(
                    rule,
                    "unsupported Serde rename rule",
                ));
            }
        }
    }
    Ok(SerdeSchemaAttrs::from_attributes(attributes))
}

fn enum_serde_attrs(attributes: &[Attribute]) -> syn::Result<SerdeSchemaAttrs> {
    serde_representation_attrs(attributes, false)
}

/// Compose named object fields or delegate a transparent wrapper to its value.
/// Flattened fields retain their own required fields: Serde deserializes their
/// collected keys directly, even when the outer field/container has a default.
#[allow(clippy::too_many_lines)]
fn generate_struct_representation(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(input, "expected a struct"));
    };
    let container = serde_representation_attrs(&input.attrs, true)?;
    let mut fields = Vec::new();
    for field in &data.fields {
        let serde = SerdeSchemaAttrs::from_attributes(&field.attrs);
        let attrs = SchemaAttrs::from_attributes(&field.attrs);
        if !serde.skip && !attrs.skip {
            serde_representation_attrs(&field.attrs, true)?;
            let validation = crate::validate::parse_validation_attrs(&field.attrs)?;
            fields.push((field, serde, attrs, validation));
        }
    }

    if container.transparent {
        let [(field, serde, attrs, validation)] = fields.as_slice() else {
            return Err(syn::Error::new_spanned(
                &data.fields,
                "JsonSchema transparent structs require exactly one non-skipped field",
            ));
        };
        if serde.flatten {
            return Err(syn::Error::new_spanned(
                field,
                "JsonSchema cannot combine transparent and flatten; implement JsonSchema explicitly",
            ));
        }
        return Ok(generate_field_schema(&field.ty, attrs, validation));
    }

    if !matches!(&data.fields, Fields::Named(_)) {
        return Err(syn::Error::new_spanned(
            &data.fields,
            "Serde flatten requires a struct with named fields",
        ));
    }
    if container.deny_unknown_fields {
        return Err(syn::Error::new_spanned(
            input,
            "Serde flatten cannot be combined with deny_unknown_fields",
        ));
    }

    let mut properties = Vec::new();
    let mut required = Vec::new();
    let mut flattened = Vec::new();
    let mut names = std::collections::HashSet::new();
    for (field, serde, attrs, validation) in fields {
        if serde.flatten {
            if unwrap_option_type(&field.ty).is_some() {
                return Err(syn::Error::new_spanned(
                    field,
                    "optional flattened fields need separate input/output schemas; implement JsonSchema explicitly",
                ));
            }
            if attrs.nullable || attrs.format.is_some() {
                return Err(syn::Error::new_spanned(
                    field,
                    "flattened fields must retain their object schema",
                ));
            }
            if validation.length_min.is_some()
                || validation.length_max.is_some()
                || validation.range_ge.is_some()
                || validation.range_gt.is_some()
                || validation.range_le.is_some()
                || validation.range_lt.is_some()
                || validation.email
                || validation.url
                || validation.regex.is_some()
            {
                return Err(syn::Error::new_spanned(
                    field,
                    "schema constraints on a flattened field require an explicit JsonSchema implementation; validate its inner fields instead",
                ));
            }
            flattened.push(generate_field_schema(&field.ty, &attrs, &validation));
            continue;
        }
        let Some(ident) = &field.ident else {
            return Err(syn::Error::new_spanned(
                field,
                "Serde flatten requires a struct with named fields",
            ));
        };
        let rust_name = ident.unraw().to_string();
        let name = serde.rename.unwrap_or_else(|| {
            container.rename_all.as_ref().map_or_else(
                || rust_name.clone(),
                |rule| crate::response_model::apply_rename_all(rule, &rust_name),
            )
        });
        if !names.insert(name.clone()) {
            return Err(syn::Error::new_spanned(
                field,
                "duplicate serialized field name in flattened struct",
            ));
        }
        let schema = generate_field_schema(&field.ty, &attrs, &validation);
        properties.push(quote! { (#name.to_string(), #schema) });
        if unwrap_option_type(&field.ty).is_none() && !serde.default && !container.default {
            required.push(name);
        }
    }
    let attrs = SchemaAttrs::from_attributes(&input.attrs);
    let title = attrs.title.unwrap_or_else(|| input.ident.to_string());
    let description = attrs.description.map_or_else(
        || quote! { None },
        |description| quote! { Some(#description.to_string()) },
    );
    Ok(quote! {
        fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
            title: Some(#title.to_string()),
            description: #description,
            properties: std::collections::HashMap::from([#(#properties),*]),
            required: vec![#(#required.to_string()),*],
            additional_properties: None,
        })
        .with_flattened_fields(vec![#(#flattened),*])
    })
}

/// Enum variants start in PascalCase, unlike the snake_case field renamer.
fn rename_variant(name: &str, rule: Option<&str>) -> String {
    match rule {
        Some("lowercase") => name.to_ascii_lowercase(),
        Some("UPPERCASE") => name.to_ascii_uppercase(),
        Some("camelCase") => {
            let mut chars = name.chars();
            chars.next().map_or_else(String::new, |first| {
                format!("{}{}", first.to_ascii_lowercase(), chars.as_str())
            })
        }
        Some(
            rule @ ("snake_case" | "SCREAMING_SNAKE_CASE" | "kebab-case" | "SCREAMING-KEBAB-CASE"),
        ) => {
            let separator = if rule.contains("KEBAB") || rule == "kebab-case" {
                '-'
            } else {
                '_'
            };
            let uppercase = rule.starts_with("SCREAMING");
            let mut renamed = String::new();
            for (index, ch) in name.chars().enumerate() {
                if index > 0 && ch.is_uppercase() {
                    renamed.push(separator);
                }
                renamed.push(if uppercase {
                    ch.to_ascii_uppercase()
                } else {
                    ch.to_ascii_lowercase()
                });
            }
            renamed
        }
        _ => name.to_string(),
    }
}

fn enum_named_payload(
    fields: &syn::FieldsNamed,
    rename_all: Option<&str>,
    deny_unknown_fields: bool,
    tag: Option<&str>,
) -> syn::Result<TokenStream2> {
    let mut insertions = Vec::new();
    let mut required = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for field in &fields.named {
        let attrs = SchemaAttrs::from_attributes(&field.attrs);
        let serde = enum_serde_attrs(&field.attrs)?;
        if attrs.skip || serde.skip {
            continue;
        }
        let ident = field.ident.as_ref().expect("named field");
        let rust_name = ident.unraw().to_string();
        let name = serde.rename.unwrap_or_else(|| {
            rename_all.map_or_else(
                || rust_name.clone(),
                |rule| crate::response_model::apply_rename_all(rule, &rust_name),
            )
        });
        if tag == Some(name.as_str()) {
            return Err(syn::Error::new_spanned(
                field,
                "enum field conflicts with the internal Serde tag",
            ));
        }
        if !seen.insert(name.clone()) {
            return Err(syn::Error::new_spanned(
                field,
                "duplicate serialized field name in enum variant",
            ));
        }
        let validation = crate::validate::parse_validation_attrs(&field.attrs)?;
        let schema = generate_field_schema(&field.ty, &attrs, &validation);
        insertions.push(quote! { properties.insert(#name.to_string(), #schema); });
        if unwrap_option_type(&field.ty).is_none() && !serde.default {
            required.push(name);
        }
    }
    let additional = if deny_unknown_fields {
        quote! { Some(Box::new(fastapi_openapi::Schema::Boolean(false))) }
    } else {
        quote! { None }
    };
    Ok(quote! {
        fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
            properties: {
                let mut properties = std::collections::HashMap::new();
                #(#insertions)*
                properties
            },
            required: vec![#(#required.to_string()),*],
            additional_properties: #additional,
            ..fastapi_openapi::ObjectSchema::default()
        })
    })
}

/// The untagged payload and whether it is represented as a unit variant.
fn enum_payload(
    fields: &Fields,
    rename_all: Option<&str>,
    deny_unknown_fields: bool,
    tag: Option<&str>,
) -> syn::Result<(TokenStream2, bool)> {
    match fields {
        Fields::Unit => Ok((
            quote! { <() as fastapi_openapi::JsonSchema>::schema() },
            true,
        )),
        Fields::Named(fields) => Ok((
            enum_named_payload(fields, rename_all, deny_unknown_fields, tag)?,
            false,
        )),
        Fields::Unnamed(fields) => {
            let mut schemas = Vec::new();
            for field in &fields.unnamed {
                let attrs = SchemaAttrs::from_attributes(&field.attrs);
                let serde = enum_serde_attrs(&field.attrs)?;
                if !attrs.skip && !serde.skip {
                    let validation = crate::validate::parse_validation_attrs(&field.attrs)?;
                    schemas.push(generate_field_schema(&field.ty, &attrs, &validation));
                }
            }
            if fields.unnamed.len() == 1 {
                Ok(schemas.pop().map_or_else(
                    || {
                        (
                            quote! { <() as fastapi_openapi::JsonSchema>::schema() },
                            true,
                        )
                    },
                    |schema| (schema, false),
                ))
            } else {
                if tag.is_some() {
                    return Err(syn::Error::new_spanned(
                        fields,
                        "internally tagged Serde enums do not support tuple variants",
                    ));
                }
                Ok((
                    quote! { fastapi_openapi::Schema::tuple(vec![#(#schemas),*]) },
                    false,
                ))
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn generate_enum_schema(data: &DataEnum, attributes: &[Attribute]) -> syn::Result<TokenStream2> {
    let container = enum_serde_attrs(attributes)?;
    let tagging = &container.tagging;
    if tagging.untagged && (tagging.tag.is_some() || tagging.content.is_some()) {
        return Err(syn::Error::new_spanned(
            data.enum_token,
            "untagged cannot be combined with a Serde tag or content field",
        ));
    }
    if tagging.content.is_some() && tagging.tag.is_none() {
        return Err(syn::Error::new_spanned(
            data.enum_token,
            "a Serde content field requires a tag",
        ));
    }
    if tagging.tag.is_some() && tagging.tag == tagging.content {
        return Err(syn::Error::new_spanned(
            data.enum_token,
            "Serde tag and content fields must have different names",
        ));
    }
    let internal_tag = if tagging.content.is_none() {
        tagging.tag.as_deref()
    } else {
        None
    };
    let mut variants = Vec::new();
    let mut simple_names = Vec::new();
    let mut simple = tagging.tag.is_none() && !tagging.untagged;
    let mut has_untagged = tagging.untagged;
    let mut seen_names = std::collections::HashSet::new();
    for variant in &data.variants {
        let attrs = enum_serde_attrs(&variant.attrs)?;
        if attrs.skip || SchemaAttrs::from_attributes(&variant.attrs).skip {
            continue;
        }
        if has_untagged && !tagging.untagged && !attrs.tagging.untagged {
            return Err(syn::Error::new_spanned(
                variant,
                "untagged variants must be ordered last",
            ));
        }
        let untagged = tagging.untagged || attrs.tagging.untagged;
        has_untagged |= untagged;
        let name = attrs.rename.unwrap_or_else(|| {
            rename_variant(
                &variant.ident.unraw().to_string(),
                container.rename_all.as_deref(),
            )
        });
        if !untagged && !seen_names.insert(name.clone()) {
            return Err(syn::Error::new_spanned(
                variant,
                "duplicate serialized enum variant name",
            ));
        }
        let rename_fields = attrs
            .rename_all
            .as_deref()
            .or(container.rename_all_fields.as_deref());
        let (payload, unit) = enum_payload(
            &variant.fields,
            rename_fields,
            container.deny_unknown_fields,
            if untagged { None } else { internal_tag },
        )?;
        simple &= unit && !untagged;
        simple_names.push(name.clone());
        let schema = if untagged {
            payload
        } else if let Some(tag) = &tagging.tag {
            if let Some(content) = &tagging.content {
                let payload_property = (!unit).then(|| {
                    quote! {
                        properties.insert(#content.to_string(), #payload);
                    }
                });
                let additional = if container.deny_unknown_fields {
                    quote! { Some(Box::new(fastapi_openapi::Schema::Boolean(false))) }
                } else {
                    quote! { None }
                };
                quote! {
                    fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
                        properties: {
                            let mut properties = std::collections::HashMap::new();
                            properties.insert(#tag.to_string(), fastapi_openapi::Schema::string_enum(vec![#name.to_string()]));
                            #payload_property
                            properties
                        },
                        required: {
                            let mut required = vec![#tag.to_string()];
                            if !#unit { required.push(#content.to_string()); }
                            required
                        },
                        additional_properties: #additional,
                        ..fastapi_openapi::ObjectSchema::default()
                    })
                }
            } else if unit {
                let additional = if container.deny_unknown_fields {
                    quote! { Some(Box::new(fastapi_openapi::Schema::Boolean(false))) }
                } else {
                    quote! { None }
                };
                quote! {
                    fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
                        additional_properties: #additional,
                        ..fastapi_openapi::ObjectSchema::default()
                    }).with_discriminator(#tag, #name)
                }
            } else {
                quote! { __fastapi_schema_generator.tagged_schema(#payload, #tag, #name) }
            }
        } else if unit {
            quote! { fastapi_openapi::Schema::string_enum(vec![#name.to_string()]) }
        } else {
            quote! {
                fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
                    properties: std::collections::HashMap::from([(#name.to_string(), #payload)]),
                    required: vec![#name.to_string()],
                    additional_properties: Some(Box::new(fastapi_openapi::Schema::Boolean(false))),
                    ..fastapi_openapi::ObjectSchema::default()
                })
            }
        };
        variants.push(schema);
    }
    if variants.is_empty() {
        Ok(quote! { fastapi_openapi::Schema::Boolean(false) })
    } else if simple {
        Ok(quote! { fastapi_openapi::Schema::string_enum(vec![#(#simple_names.to_string()),*]) })
    } else if has_untagged {
        Ok(quote! { fastapi_openapi::Schema::any_of(vec![#(#variants),*]) })
    } else {
        Ok(quote! { fastapi_openapi::Schema::one_of(vec![#(#variants),*]) })
    }
}

fn schema_impl(input: &DeriveInput, body: &TokenStream2) -> TokenStream {
    let name = &input.ident;
    let name_str = name.to_string();
    let mut generics = input.generics.clone();
    for param in generics.type_params_mut() {
        param
            .bounds
            .push(syn::parse_quote!(fastapi_openapi::JsonSchema));
    }
    // A single component named Page would conflate Page<User> and Page<u64>.
    // Inline each concrete instantiation in the enclosing operation or model.
    let component_name =
        if generics.type_params().next().is_some() || generics.const_params().next().is_some() {
            quote! { None }
        } else {
            quote! { Some(#name_str) }
        };
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    quote! {
        impl #impl_generics fastapi_openapi::JsonSchema for #name #ty_generics #where_clause {
            fn schema() -> fastapi_openapi::Schema {
                fastapi_openapi::SchemaGenerator::json_schema::<Self>()
            }

            fn schema_with(
                __fastapi_schema_generator: &fastapi_openapi::SchemaGenerator,
            ) -> fastapi_openapi::Schema {
                #body
            }

            fn schema_name() -> Option<&'static str> { #component_name }
        }
    }
    .into()
}

#[allow(clippy::too_many_lines)]
pub fn derive_json_schema_impl(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let name = &input.ident;
    let name_str = name.to_string();

    // Parse struct-level attributes
    let struct_attrs = SchemaAttrs::from_attributes(&input.attrs);
    let serde_attrs = SerdeSchemaAttrs::from_attributes(&input.attrs);
    let title = struct_attrs.title.as_ref().map_or_else(
        || quote! { Some(#name_str.to_string()) },
        |t| quote! { Some(#t.to_string()) },
    );
    let description = struct_attrs
        .description
        .as_ref()
        .map_or_else(|| quote! { None }, |d| quote! { Some(#d.to_string()) });

    // Composition changes the wire shape, so handle it before named fields are
    // turned into ordinary nested properties.
    if let Data::Struct(data) = &input.data
        && (serde_attrs.transparent
            || data.fields.iter().any(|field| {
                let attrs = SerdeSchemaAttrs::from_attributes(&field.attrs);
                attrs.flatten && !attrs.skip && !SchemaAttrs::from_attributes(&field.attrs).skip
            }))
    {
        return match generate_struct_representation(&input) {
            Ok(schema) => schema_impl(&input, &schema),
            Err(error) => error.to_compile_error().into(),
        };
    }

    // Handle struct data
    let fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(fields) => {
                let mut result = Vec::new();
                for f in &fields.named {
                    let attrs = SchemaAttrs::from_attributes(&f.attrs);
                    let field_serde = SerdeSchemaAttrs::from_attributes(&f.attrs);
                    if attrs.skip || field_serde.skip {
                        continue;
                    }
                    let validation = match crate::validate::parse_validation_attrs(&f.attrs) {
                        Ok(validation) => validation,
                        Err(error) => return error.to_compile_error().into(),
                    };
                    let field_name = f.ident.as_ref().expect("named field").unraw().to_string();
                    let field_name = field_serde.rename.unwrap_or_else(|| {
                        serde_attrs.rename_all.as_ref().map_or_else(
                            || field_name.clone(),
                            |rule| crate::response_model::apply_rename_all(rule, &field_name),
                        )
                    });
                    let is_optional = unwrap_option_type(&f.ty).is_some()
                        || field_serde.default
                        || serde_attrs.default;
                    result.push(FieldInfo {
                        name: field_name,
                        ty: f.ty.clone(),
                        attrs,
                        validation,
                        is_optional,
                    });
                }
                result
            }
            Fields::Unnamed(_) | Fields::Unit => {
                return match enum_payload(&data.fields, None, false, None) {
                    Ok((payload, _)) => schema_impl(&input, &payload),
                    Err(error) => error.to_compile_error().into(),
                };
            }
        },
        Data::Enum(data) => {
            let schema = match generate_enum_schema(data, &input.attrs) {
                Ok(schema) => schema,
                Err(error) => return error.to_compile_error().into(),
            };
            return schema_impl(&input, &schema);
        }
        Data::Union(_) => {
            return quote! {
                compile_error!("JsonSchema derive does not support unions");
            }
            .into();
        }
    };

    // Generate property insertions
    let property_insertions: Vec<TokenStream2> = fields
        .iter()
        .map(|field| {
            let field_name = &field.name;
            let schema_code = generate_field_schema(&field.ty, &field.attrs, &field.validation);
            quote! {
                properties.insert(#field_name.to_string(), #schema_code);
            }
        })
        .collect();

    // Generate required field names (non-optional fields)
    let required_fields: Vec<&str> = fields
        .iter()
        .filter(|f| !f.is_optional)
        .map(|f| f.name.as_str())
        .collect();

    let additional = if serde_attrs.deny_unknown_fields {
        quote! { Some(Box::new(fastapi_openapi::Schema::Boolean(false))) }
    } else {
        quote! { None }
    };
    schema_impl(
        &input,
        &quote! {
            let mut properties = std::collections::HashMap::new();
            #(#property_insertions)*
            fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
                title: #title,
                description: #description,
                properties,
                required: vec![#(#required_fields.to_string()),*],
                additional_properties: #additional,
            })
        },
    )
}

#[cfg(test)]
mod enum_tests {
    use super::*;

    fn struct_error_for(source: &str) -> String {
        let input: DeriveInput = syn::parse_str(source).unwrap();
        generate_struct_representation(&input)
            .expect_err("representation must not produce a misleading schema")
            .to_string()
    }

    #[test]
    fn rejects_ambiguous_flattened_struct_representations() {
        assert!(
            struct_error_for("struct S { #[serde(flatten)] inner: Option<T> }")
                .contains("separate input/output schemas")
        );
        assert!(
            struct_error_for(
                "#[serde(deny_unknown_fields)] struct S { #[serde(flatten)] inner: T }"
            )
            .contains("deny_unknown_fields")
        );
        assert!(
            struct_error_for(r#"struct S { #[serde(flatten, with = "codec")] inner: T }"#)
                .contains("implement JsonSchema explicitly")
        );
        assert!(struct_error_for("struct S(#[serde(flatten)] T);").contains("named fields"));
        assert!(
            struct_error_for(
                "struct S { #[serde(flatten)] #[validate(length(min = 1))] extra: HashMap<String, u32> }"
            )
            .contains("schema constraints on a flattened field")
        );
    }

    #[test]
    fn rejects_uninferable_sibling_fields_in_flattened_structs() {
        for source in [
            r#"struct S { #[serde(flatten)] inner: T, #[serde(with = "codec")] sibling: String }"#,
            r#"struct S { #[serde(flatten)] inner: T, #[serde(rename(serialize = "out", deserialize = "in"))] sibling: String }"#,
        ] {
            assert!(struct_error_for(source).contains("implement JsonSchema explicitly"));
        }
    }

    #[test]
    fn transparent_struct_requires_one_unambiguous_wire_field() {
        assert!(
            struct_error_for("#[serde(transparent)] struct S { a: u32, b: String }")
                .contains("exactly one non-skipped field")
        );
        assert!(
            struct_error_for("#[serde(transparent)] struct S { #[serde(flatten)] a: T }")
                .contains("cannot combine transparent and flatten")
        );
        assert!(
            struct_error_for(
                r#"#[serde(transparent)] struct S { #[serde(serialize_with = "codec")] a: T }"#
            )
            .contains("implement JsonSchema explicitly")
        );
    }

    #[test]
    fn regex_metadata_preserves_runtime_anchor_and_digit_semantics() {
        assert_eq!(
            portable_pattern(r"^[A-Z]+$"),
            Some(r"^[A-Z]+(?![\s\S])".to_string())
        );
        assert_eq!(portable_pattern(r"\d+"), Some("[0-9]+".to_string()));
        assert_eq!(
            portable_pattern(r"[a-z0-9_]+"),
            Some("[a-z0-9_]+".to_string())
        );
        for pattern in [
            r"(?i)name",
            r"\p{L}+",
            r"\w+",
            r"(one|two)",
            r"[^x]",
            r"a{2,3}",
            r"\$",
            r"a+?",
            r".*",
            "[]]",
            "[]a]",
        ] {
            assert!(portable_pattern(pattern).is_none(), "{pattern}");
        }
    }

    #[test]
    fn schema_derivation_uses_the_shared_validator_diagnostics() {
        for (source, message) in [
            (
                r"struct Invalid { #[validate(range(ge = 1e999))] value: f64 }",
                "finite",
            ),
            (
                r#"struct Invalid { #[validate(regex = "[")] value: String }"#,
                "invalid validation regex",
            ),
            (
                r"struct Invalid { #[validate(range(unknown = 1))] value: u32 }",
                "unsupported range",
            ),
        ] {
            let input: DeriveInput = syn::parse_str(source).unwrap();
            let Data::Struct(data) = input.data else {
                panic!("struct fixture required")
            };
            let field = data.fields.iter().next().unwrap();
            let error = crate::validate::parse_validation_attrs(&field.attrs)
                .err()
                .expect("invalid validator");
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    fn error_for(source: &str) -> String {
        let input: DeriveInput = syn::parse_str(source).unwrap();
        let Data::Enum(data) = input.data else {
            panic!("enum fixture required");
        };
        generate_enum_schema(&data, &input.attrs)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn rejects_conflicting_enum_tag_configuration() {
        assert!(error_for(r#"#[serde(content = "data")] enum E { A }"#).contains("requires a tag"));
        assert!(
            error_for(r#"#[serde(tag = "kind", content = "kind")] enum E { A }"#)
                .contains("different names")
        );
        assert!(
            error_for(r#"#[serde(untagged, tag = "kind")] enum E { A }"#)
                .contains("cannot be combined")
        );
    }

    #[test]
    fn rejects_internal_tuple_and_tag_field_conflict() {
        assert!(
            error_for(r#"#[serde(tag = "kind")] enum E { A(u32, String) }"#)
                .contains("do not support tuple")
        );
        assert!(
            error_for(r#"#[serde(tag = "kind")] enum E { A { kind: String } }"#)
                .contains("conflicts with")
        );
        assert!(
            error_for(
                r#"#[serde(tag = "kind")] enum E { A { #[serde(rename = "kind")] field: String } }"#
            )
            .contains("conflicts with")
        );
    }

    #[test]
    fn rejects_ambiguous_names_and_nonterminal_untagged_variants() {
        assert!(
            error_for(r#"enum E { #[serde(rename = "same")] A, #[serde(rename = "same")] B }"#)
                .contains("duplicate serialized")
        );
        assert!(error_for(r"enum E { #[serde(untagged)] A(String), B }").contains("ordered last"));
    }

    #[test]
    fn rejects_uninferable_custom_or_directional_representations() {
        for source in [
            r#"enum E { #[serde(rename(serialize = "out", deserialize = "in"))] A }"#,
            r"enum E { A { #[serde(flatten)] field: String } }",
            r#"enum E { A { #[serde(with = "codec")] field: String } }"#,
            r"enum E { #[serde(skip_serializing)] A }",
        ] {
            assert!(error_for(source).contains("implement JsonSchema explicitly"));
        }
    }
}
