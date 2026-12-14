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
//!   including directional renames, flattened objects and maps in named variants,
//!   skipped fields/variants, and ordered tuples.
//!
//! Input schemas describe deserialization; output schemas describe serialization.
//! Nested models retain the same direction through the shared schema generator.
//! Named input fields retain their Serde aliases, including requiredness and
//! duplicate-spelling rejection; output fields use only their serialized name.
//! Custom codecs can declare shared or direction-specific wire types. Conditional tuple/transparent
//! fields and optional flattened fields require an explicit schema.
//!
//! # Attributes
//!
//! - `#[schema(title = "...")]` - Set schema title
//! - `#[schema(description = "...")]` - Set schema description
//! - `#[schema(format = "...")]` - Override format (e.g., "email", "date-time")
//! - `#[schema(value_type = WireType)]` - Declare a shared wire type for a Serde codec
//! - `#[schema(input_type = ReadType, output_type = WriteType)]` - Declare wire types per direction
//! - `#[schema(bound = "...")]` - Supply model-specific `JsonSchema` predicates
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

type SchemaBounds = syn::punctuated::Punctuated<syn::WherePredicate, syn::Token![,]>;

/// Schema attributes parsed from `#[schema(...)]`.
#[derive(Default)]
struct SchemaAttrs {
    title: Option<String>,
    description: Option<String>,
    format: Option<String>,
    value_type: Option<Type>,
    bounds: Option<SchemaBounds>,
    nullable: bool,
    skip: bool,
}

/// Serde enum representation options, validated together before expansion.
#[derive(Default)]
pub(crate) struct SerdeEnumTagging {
    pub(crate) tag: Option<String>,
    pub(crate) content: Option<String>,
    pub(crate) untagged: bool,
    pub(crate) other: bool,
}

/// The direction being expanded by the derive. The generated implementation
/// selects the matching branch using its shared SchemaGenerator.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchemaDirection {
    Input,
    Output,
}

/// Serde field naming, omission and defaults for one wire direction.
// These independent Serde attributes may coexist; they are not exclusive states.
#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
pub(crate) struct SerdeSchemaAttrs {
    pub(crate) rename: Option<String>,
    pub(crate) aliases: Vec<String>,
    pub(crate) rename_all: Option<String>,
    pub(crate) rename_all_fields: Option<String>,
    pub(crate) tagging: SerdeEnumTagging,
    deny_unknown_fields: bool,
    default: bool,
    pub(crate) skip: bool,
    skip_serializing_if: bool,
    pub(crate) flatten: bool,
    pub(crate) transparent: bool,
    custom_deserializer: bool,
    conversion_type: Option<Type>,
    infallible_from: bool,
}

impl SerdeSchemaAttrs {
    fn required_property(
        &self,
        name: &str,
        ty: &Type,
        explicit_wire_type: bool,
        container_default: bool,
        direction: SchemaDirection,
    ) -> TokenStream2 {
        let required = if direction == SchemaDirection::Output {
            !self.skip_serializing_if
        } else if self.default || container_default {
            false
        } else if self.custom_deserializer {
            // Serde cannot synthesize a missing value for a field adapter.
            true
        } else if explicit_wire_type {
            // The model may intentionally hide a domain type without JsonSchema.
            unwrap_option_type(ty).is_none()
        } else {
            return quote! {
                (!<#ty as fastapi_openapi::JsonSchema>::ACCEPTS_MISSING).then_some(#name)
            };
        };
        quote! { (#required).then_some(#name) }
    }

    fn set_conversion_type(&mut self, value: &MetaNameValue) -> syn::Result<()> {
        let Expr::Lit(ExprLit {
            lit: Lit::Str(ty), ..
        }) = &value.value
        else {
            return Err(syn::Error::new_spanned(
                value,
                "expected a Serde conversion type string",
            ));
        };
        if self.conversion_type.is_some() {
            return Err(syn::Error::new_spanned(
                value,
                "multiple Serde conversions for the same direction",
            ));
        }
        self.infallible_from = value.path.is_ident("from");
        self.conversion_type = Some(ty.parse()?);
        Ok(())
    }

    pub(crate) fn from_attributes(
        attributes: &[Attribute],
        direction: SchemaDirection,
    ) -> syn::Result<Self> {
        let mut result = Self::default();
        for attribute in attributes
            .iter()
            .filter(|attribute| attribute.path().is_ident("serde"))
        {
            let items = attribute.parse_args_with(
                syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
            )?;
            for item in items {
                let path = item.path();
                if path.is_ident("rename")
                    || path.is_ident("rename_all")
                    || path.is_ident("rename_all_fields")
                {
                    let name = serde_directional_name(&item, direction, !path.is_ident("rename"))?;
                    let target = if path.is_ident("rename") {
                        &mut result.rename
                    } else if path.is_ident("rename_all") {
                        &mut result.rename_all
                    } else {
                        &mut result.rename_all_fields
                    };
                    if name.is_some() {
                        if target.is_some() {
                            return Err(syn::Error::new_spanned(
                                &item,
                                "duplicate Serde name for the same schema direction",
                            ));
                        }
                        *target = name;
                    }
                    continue;
                }
                match item {
                    Meta::Path(path) if path.is_ident("default") => result.default = true,
                    Meta::Path(path) if path.is_ident("skip") => result.skip = true,
                    Meta::Path(path)
                        if (path.is_ident("skip_serializing")
                            && direction == SchemaDirection::Output)
                            || (path.is_ident("skip_deserializing")
                                && direction == SchemaDirection::Input) =>
                    {
                        result.skip = true;
                    }
                    Meta::Path(path) if path.is_ident("flatten") => result.flatten = true,
                    Meta::Path(path) if path.is_ident("transparent") => result.transparent = true,
                    Meta::Path(path) if path.is_ident("other") => result.tagging.other = true,
                    Meta::Path(path) if path.is_ident("untagged") => result.tagging.untagged = true,
                    Meta::Path(path) if path.is_ident("deny_unknown_fields") => {
                        result.deny_unknown_fields = true;
                    }
                    Meta::NameValue(value)
                        if (direction == SchemaDirection::Input
                            && (value.path.is_ident("from")
                                || value.path.is_ident("try_from")))
                            || (direction == SchemaDirection::Output
                                && value.path.is_ident("into")) =>
                    {
                        result.set_conversion_type(&value)?;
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
                            if value.path.is_ident("with")
                                || value.path.is_ident("deserialize_with")
                            {
                                result.custom_deserializer = true;
                            } else if value.path.is_ident("alias")
                                && direction == SchemaDirection::Input
                            {
                                let alias = name.value();
                                if !result.aliases.contains(&alias) {
                                    result.aliases.push(alias);
                                }
                            } else if value.path.is_ident("skip_serializing_if") {
                                result.skip_serializing_if = true;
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
        Ok(result)
    }
}

fn serde_directional_name(
    item: &Meta,
    direction: SchemaDirection,
    is_rule: bool,
) -> syn::Result<Option<String>> {
    fn name(value: &MetaNameValue, is_rule: bool) -> syn::Result<String> {
        let Expr::Lit(ExprLit {
            lit: Lit::Str(name),
            ..
        }) = &value.value
        else {
            return Err(syn::Error::new_spanned(
                value,
                "Serde names must be string literals",
            ));
        };
        let name_value = name.value();
        if is_rule
            && !matches!(
                name_value.as_str(),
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
                name,
                "unsupported Serde rename rule",
            ));
        }
        Ok(name_value)
    }

    match item {
        Meta::NameValue(value) => name(value, is_rule).map(Some),
        Meta::List(list) => {
            let values = list.parse_args_with(
                syn::punctuated::Punctuated::<MetaNameValue, syn::Token![,]>::parse_terminated,
            )?;
            if values.is_empty() {
                return Err(syn::Error::new_spanned(
                    list,
                    "expected serialize or deserialize name",
                ));
            }
            let mut input = None;
            let mut output = None;
            for value in values {
                let target = if value.path.is_ident("serialize") {
                    &mut output
                } else if value.path.is_ident("deserialize") {
                    &mut input
                } else {
                    return Err(syn::Error::new_spanned(
                        value,
                        "expected serialize or deserialize",
                    ));
                };
                if target.is_some() {
                    return Err(syn::Error::new_spanned(
                        value,
                        "duplicate directional Serde name",
                    ));
                }
                *target = Some(name(&value, is_rule)?);
            }
            Ok(match direction {
                SchemaDirection::Input => input,
                SchemaDirection::Output => output,
            })
        }
        Meta::Path(_) => Err(syn::Error::new_spanned(item, "expected a Serde name")),
    }
}

impl SchemaAttrs {
    fn wire_schema(&self) -> Option<TokenStream2> {
        self.value_type
            .as_ref()
            .map(|ty| self.schema_for_wire_type(ty))
    }

    fn schema_for_wire_type(&self, wire_type: &Type) -> TokenStream2 {
        // Validators run after decoding. A codec may change type, units, or
        // length, so carry only explicit hints onto its declared wire schema.
        let format = self.format.as_ref().map(|s| quote! { .with_format(#s) });
        let nullable = self.nullable.then(|| quote! { .nullable() });
        quote! { __fastapi_schema_generator.subschema::<#wire_type>() #format #nullable }
    }

    fn from_attributes(
        attrs: &[Attribute],
        direction: SchemaDirection,
        on_model: bool,
    ) -> syn::Result<Self> {
        let mut result = Self::default();
        let mut input_type = None;
        let mut output_type = None;
        for attr in attrs.iter().filter(|attr| attr.path().is_ident("schema")) {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("value_type") {
                    if result.value_type.is_some() || input_type.is_some() || output_type.is_some()
                    {
                        return Err(meta.error("overlapping wire type declarations"));
                    }
                    result.value_type = Some(meta.value()?.parse()?);
                } else if meta.path.is_ident("input_type") || meta.path.is_ident("output_type") {
                    let slot = if meta.path.is_ident("input_type") {
                        &mut input_type
                    } else {
                        &mut output_type
                    };
                    if result.value_type.is_some() || slot.is_some() {
                        return Err(meta.error("duplicate wire type for this schema direction"));
                    }
                    *slot = Some(meta.value()?.parse()?);
                } else if meta.path.is_ident("bound") {
                    if !on_model {
                        return Err(meta.error("schema bounds belong on the model"));
                    }
                    if result.bounds.is_some() {
                        return Err(meta.error("duplicate schema bound"));
                    }
                    let value: syn::LitStr = meta.value()?.parse()?;
                    result.bounds = Some(value.parse_with(SchemaBounds::parse_terminated)?);
                } else if meta.path.is_ident("title") {
                    result.title = Some(meta.value()?.parse::<syn::LitStr>()?.value());
                } else if meta.path.is_ident("description") {
                    result.description = Some(meta.value()?.parse::<syn::LitStr>()?.value());
                } else if meta.path.is_ident("format") {
                    result.format = Some(meta.value()?.parse::<syn::LitStr>()?.value());
                } else if meta.path.is_ident("nullable") {
                    result.nullable = true;
                } else if meta.path.is_ident("skip") {
                    result.skip = true;
                } else if meta.input.peek(syn::Token![=]) {
                    // Keep accepting schema hints that this generator does not use.
                    let _: Expr = meta.value()?.parse()?;
                } else if meta.input.peek(syn::token::Paren) {
                    let content;
                    syn::parenthesized!(content in meta.input);
                    let _: TokenStream2 = content.parse()?;
                }
                Ok(())
            })?;
        }
        result.value_type = result.value_type.or(match direction {
            SchemaDirection::Input => input_type,
            SchemaDirection::Output => output_type,
        });
        if result.description.is_none() {
            result.description = extract_doc_comment(attrs);
        }
        Ok(result)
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
    aliases: Vec<String>,
    ty: Type,
    attrs: SchemaAttrs,
    validation: crate::validate::FieldValidation,
    required: TokenStream2,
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

/// Build the required list after Rust has resolved aliases and type parameters.
fn required_names<'a>(properties: impl IntoIterator<Item = &'a TokenStream2>) -> TokenStream2 {
    let properties = properties.into_iter();
    quote! {
        [#(#properties),*].into_iter()
            .filter_map(|name: ::core::option::Option<&str>| name.map(str::to_owned))
            .collect()
    }
}

/// A property's input spellings must not claim another property's key or an
/// enclosing discriminator. Repeating the same spelling on one field is benign.
fn register_field_names(
    names: &mut std::collections::HashSet<String>,
    name: &str,
    aliases: &[String],
    field: &syn::Field,
    tag: Option<&str>,
) -> syn::Result<()> {
    for spelling in std::iter::once(name).chain(
        aliases
            .iter()
            .map(String::as_str)
            .filter(|alias| *alias != name),
    ) {
        if tag == Some(spelling) {
            return Err(syn::Error::new_spanned(
                field,
                "enum field or input alias conflicts with the internal Serde tag",
            ));
        }
        if !names.insert(spelling.to_string()) {
            return Err(syn::Error::new_spanned(
                field,
                format!("duplicate serialized field name or input alias: {spelling}"),
            ));
        }
    }
    Ok(())
}

fn property_aliases(name: &str, aliases: &[String]) -> Option<TokenStream2> {
    (!aliases.is_empty()).then(|| quote! { (#name, &[#(#aliases),*]) })
}

/// Translate the subset of Rust regex syntax with equivalent ECMAScript
/// matching semantics. Rust character classes such as `\d` are Unicode-aware.
/// Translate the absolute end anchor using an ECMAScript negative lookahead.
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
                    || escaped.is_ascii_alphanumeric()
                    || (escaped == '$' && chars.peek().is_none())
                {
                    return None;
                }
                output.push('\\');
                output.push(escaped);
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

    if let Some(schema) = attrs.wire_schema() {
        return schema;
    }
    let schema = quote! { __fastapi_schema_generator.subschema::<#ty>() };
    let range_tokens = |bound: &Option<crate::validate::RangeBound>| {
        bound.as_ref().map_or_else(
            || quote! { None },
            crate::validate::RangeBound::schema_tokens,
        )
    };
    let minimum = range_tokens(&validation.range_ge);
    let maximum = range_tokens(&validation.range_le);
    let exclusive_minimum = range_tokens(&validation.range_gt);
    let exclusive_maximum = range_tokens(&validation.range_lt);
    let multiple_of = validation.multiple_of.as_ref().map_or_else(
        || quote! { None },
        crate::validate::MultipleOf::schema_tokens,
    );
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
                multiple_of: #multiple_of,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepresentationSite {
    Struct,
    Enum,
    NamedEnumField,
    TupleEnumField,
}

/// Reject shapes whose wire type cannot be inferred. A declared wire type
/// resolves custom field codecs; ordinary directional naming and omission are
/// represented by the corresponding input or output expansion.
fn serde_representation_attrs(
    attributes: &[Attribute],
    site: RepresentationSite,
    explicit_wire_type: bool,
    direction: SchemaDirection,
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
            let conversion = match direction {
                SchemaDirection::Input => path.is_ident("from") || path.is_ident("try_from"),
                SchemaDirection::Output => path.is_ident("into"),
            };
            let unsupported = ["field_identifier", "variant_identifier"]
                .iter()
                .any(|name| path.is_ident(name));
            let incompatible_shape = if site == RepresentationSite::Struct {
                ["tag", "content", "untagged"]
                    .iter()
                    .any(|name| path.is_ident(name))
            } else {
                (path.is_ident("flatten") && site != RepresentationSite::NamedEnumField)
                    || path.is_ident("transparent")
            };
            let codec_attr = match direction {
                SchemaDirection::Input => "deserialize_with",
                SchemaDirection::Output => "serialize_with",
            };
            let custom_codec = path.is_ident("with") || path.is_ident(codec_attr);
            if (custom_codec && !explicit_wire_type) || conversion {
                let hint = match direction {
                    SchemaDirection::Input => "input_type",
                    SchemaDirection::Output => "output_type",
                };
                return Err(syn::Error::new_spanned(
                    &item,
                    format!("declare the codec's {hint} or implement JsonSchema explicitly"),
                ));
            }
            if unsupported
                || (path.is_ident("other") && site != RepresentationSite::Enum)
                || incompatible_shape
                || (site == RepresentationSite::TupleEnumField && path.is_ident("alias"))
            {
                return Err(syn::Error::new_spanned(
                    &item,
                    "JsonSchema cannot infer this Serde representation; implement JsonSchema explicitly",
                ));
            }
        }
    }
    SerdeSchemaAttrs::from_attributes(attributes, direction)
}

fn enum_serde_attrs(
    attributes: &[Attribute],
    direction: SchemaDirection,
) -> syn::Result<SerdeSchemaAttrs> {
    serde_representation_attrs(attributes, RepresentationSite::Enum, false, direction)
}

/// Apply the same shape checks to flattened structs and enum payloads.
fn flattened_field_schema(
    field: &syn::Field,
    serde: &SerdeSchemaAttrs,
    attrs: &SchemaAttrs,
    validation: &crate::validate::FieldValidation,
) -> syn::Result<TokenStream2> {
    if unwrap_option_type(&field.ty).is_some() || serde.skip_serializing_if {
        return Err(syn::Error::new_spanned(
            field,
            "optional or conditional flattened fields require an explicit JsonSchema implementation",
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
        || validation.multiple_of.is_some()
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
    Ok(generate_field_schema(&field.ty, attrs, validation))
}

/// Compose named object fields or delegate a transparent wrapper to its value.
/// Flattened fields retain their own required fields: Serde deserializes their
/// collected keys directly, even when the outer field/container has a default.
#[allow(clippy::too_many_lines)]
fn generate_struct_representation(
    input: &DeriveInput,
    direction: SchemaDirection,
) -> syn::Result<TokenStream2> {
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(input, "expected a struct"));
    };
    let container =
        serde_representation_attrs(&input.attrs, RepresentationSite::Struct, false, direction)?;
    let mut fields = Vec::new();
    for field in &data.fields {
        let serde = SerdeSchemaAttrs::from_attributes(&field.attrs, direction)?;
        let attrs = SchemaAttrs::from_attributes(&field.attrs, direction, false)?;
        if !serde.skip && !attrs.skip {
            serde_representation_attrs(
                &field.attrs,
                RepresentationSite::Struct,
                attrs.value_type.is_some(),
                direction,
            )?;
            let validation = crate::validate::parse_validation_attrs(&field.attrs)?;
            fields.push((field, serde, attrs, validation));
        }
    }

    if container.transparent {
        let [(field, serde, attrs, validation)] = fields.as_slice() else {
            return Err(syn::Error::new_spanned(
                &data.fields,
                "JsonSchema transparent structs require exactly one non-skipped field in each direction",
            ));
        };
        if serde.flatten {
            return Err(syn::Error::new_spanned(
                field,
                "JsonSchema cannot combine transparent and flatten; implement JsonSchema explicitly",
            ));
        }
        if serde.skip_serializing_if {
            return Err(syn::Error::new_spanned(
                field,
                "conditional transparent fields require an explicit JsonSchema implementation",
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
    let mut aliases = Vec::new();
    let mut flattened = Vec::new();
    let mut names = std::collections::HashSet::new();
    for (field, serde, attrs, validation) in fields {
        if serde.flatten {
            flattened.push(flattened_field_schema(field, &serde, &attrs, &validation)?);
            continue;
        }
        let Some(ident) = &field.ident else {
            return Err(syn::Error::new_spanned(
                field,
                "Serde flatten requires a struct with named fields",
            ));
        };
        let rust_name = ident.unraw().to_string();
        let name = serde.rename.clone().unwrap_or_else(|| {
            container.rename_all.as_ref().map_or_else(
                || rust_name.clone(),
                |rule| crate::response_model::apply_rename_all(rule, &rust_name),
            )
        });
        register_field_names(&mut names, &name, &serde.aliases, field, None)?;
        aliases.extend(property_aliases(&name, &serde.aliases));
        let schema = generate_field_schema(&field.ty, &attrs, &validation);
        properties.push(quote! { (#name.to_string(), #schema) });
        required.push(serde.required_property(
            &name,
            &field.ty,
            attrs.value_type.is_some(),
            container.default,
            direction,
        ));
    }
    let required = required_names(&required);
    let attrs = SchemaAttrs::from_attributes(&input.attrs, direction, true)?;
    let title = attrs.title.unwrap_or_else(|| input.ident.to_string());
    let description = attrs.description.map_or_else(
        || quote! { None },
        |description| quote! { Some(#description.to_string()) },
    );
    Ok(quote! {
        __fastapi_schema_generator.flattened_schema(
            fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
                title: Some(#title.to_string()),
                description: #description,
                properties: std::collections::HashMap::from([#(#properties),*]),
                required: #required,
                additional_properties: None,
                ..fastapi_openapi::ObjectSchema::default()
            }).with_property_aliases(&[#(#aliases),*]),
            vec![#(#flattened),*],
        )
    })
}

/// Enum variants start in PascalCase, unlike the snake_case field renamer.
pub(crate) fn rename_variant(name: &str, rule: Option<&str>) -> String {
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
    direction: SchemaDirection,
) -> syn::Result<TokenStream2> {
    let mut properties = Vec::new();
    let mut required = Vec::new();
    let mut aliases = Vec::new();
    let mut flattened = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for field in &fields.named {
        let attrs = SchemaAttrs::from_attributes(&field.attrs, direction, false)?;
        let serde = SerdeSchemaAttrs::from_attributes(&field.attrs, direction)?;
        if attrs.skip || serde.skip {
            continue;
        }
        serde_representation_attrs(
            &field.attrs,
            RepresentationSite::NamedEnumField,
            attrs.value_type.is_some(),
            direction,
        )?;
        let validation = crate::validate::parse_validation_attrs(&field.attrs)?;
        if serde.flatten {
            if deny_unknown_fields {
                return Err(syn::Error::new_spanned(
                    field,
                    "Serde flatten cannot be combined with deny_unknown_fields",
                ));
            }
            flattened.push(flattened_field_schema(field, &serde, &attrs, &validation)?);
            continue;
        }
        let ident = field.ident.as_ref().expect("named field");
        let rust_name = ident.unraw().to_string();
        let name = serde.rename.clone().unwrap_or_else(|| {
            rename_all.map_or_else(
                || rust_name.clone(),
                |rule| crate::response_model::apply_rename_all(rule, &rust_name),
            )
        });
        register_field_names(&mut seen, &name, &serde.aliases, field, tag)?;
        aliases.extend(property_aliases(&name, &serde.aliases));
        let schema = generate_field_schema(&field.ty, &attrs, &validation);
        properties.push(quote! { (#name.to_string(), #schema) });
        required.push(serde.required_property(
            &name,
            &field.ty,
            attrs.value_type.is_some(),
            false,
            direction,
        ));
    }
    let required = required_names(&required);
    let additional = if deny_unknown_fields {
        quote! { Some(Box::new(fastapi_openapi::Schema::Boolean(false))) }
    } else {
        quote! { None }
    };
    let payload = quote! {
        fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
            properties: std::collections::HashMap::from([#(#properties),*]),
            required: #required,
            additional_properties: #additional,
            ..fastapi_openapi::ObjectSchema::default()
        }).with_property_aliases(&[#(#aliases),*])
    };
    if flattened.is_empty() {
        return Ok(payload);
    }
    // A flattened model's property names are known only after Rust has
    // resolved its type and the selected wire direction.
    let check_tag = tag.map(|tag| {
        quote! {
            if let fastapi_openapi::Schema::Object(object) = &payload {
                assert!(
                    !object.properties.contains_key(#tag),
                    "payload field conflicts with the internal Serde tag {}",
                    #tag
                );
            }
        }
    });
    Ok(quote! {{
        let payload = __fastapi_schema_generator.flattened_schema(#payload, vec![#(#flattened),*]);
        #check_tag
        payload
    }})
}

/// Serde reads tuple fields in wire order. A default applies only once the
/// sequence ends; unlike an object property, an Option position still consumes
/// an element unless it has a default.
fn tuple_payload(
    fields: &syn::FieldsUnnamed,
    container_default: bool,
    direction: SchemaDirection,
) -> syn::Result<(TokenStream2, bool)> {
    let newtype = fields.unnamed.len() == 1;
    let mut schemas = Vec::new();
    let mut required = 0;
    let mut conditional = None;
    for field in &fields.unnamed {
        let attrs = SchemaAttrs::from_attributes(&field.attrs, direction, false)?;
        let serde = SerdeSchemaAttrs::from_attributes(&field.attrs, direction)?;
        if attrs.skip || serde.skip {
            continue;
        }
        serde_representation_attrs(
            &field.attrs,
            RepresentationSite::TupleEnumField,
            attrs.value_type.is_some(),
            direction,
        )?;
        if direction == SchemaDirection::Output && serde.skip_serializing_if {
            if newtype || conditional.is_some() {
                return Err(syn::Error::new_spanned(
                    field,
                    "a conditional newtype or multiple conditional tuple positions require an explicit JsonSchema implementation",
                ));
            }
            conditional = Some(schemas.len());
        }
        let validation = crate::validate::parse_validation_attrs(&field.attrs)?;
        schemas.push(generate_field_schema(&field.ty, &attrs, &validation));
        if direction == SchemaDirection::Output || !(serde.default || container_default) {
            required = schemas.len();
        }
    }

    if newtype {
        return Ok(schemas.pop().map_or_else(
            || {
                (
                    quote! { <() as fastapi_openapi::JsonSchema>::schema() },
                    true,
                )
            },
            |schema| (schema, false),
        ));
    }
    let len = schemas.len();
    let items = quote! { vec![#(#schemas),*] };
    let payload = if let Some(index) = conditional {
        if index + 1 == len {
            quote! { fastapi_openapi::Schema::tuple_prefix(#items, #index) }
        } else {
            // The subsequent items move left when the predicate omits this
            // position. Different lengths make these two branches disjoint.
            quote! {{
                let mut items = #items;
                let complete = fastapi_openapi::Schema::tuple(items.clone());
                items.remove(#index);
                fastapi_openapi::Schema::one_of(vec![complete, fastapi_openapi::Schema::tuple(items)])
            }}
        }
    } else {
        quote! { fastapi_openapi::Schema::tuple_prefix(#items, #required) }
    };
    Ok((payload, false))
}

/// The untagged payload and whether it is represented as a unit variant.
fn enum_payload(
    fields: &Fields,
    rename_all: Option<&str>,
    deny_unknown_fields: bool,
    tag: Option<&str>,
    direction: SchemaDirection,
) -> syn::Result<(TokenStream2, bool)> {
    match fields {
        Fields::Unit => Ok((
            quote! { <() as fastapi_openapi::JsonSchema>::schema() },
            true,
        )),
        Fields::Named(fields) => Ok((
            enum_named_payload(fields, rename_all, deny_unknown_fields, tag, direction)?,
            false,
        )),
        Fields::Unnamed(fields) => {
            if tag.is_some() && fields.unnamed.len() != 1 {
                return Err(syn::Error::new_spanned(
                    fields,
                    "internally tagged Serde enums do not support tuple variants",
                ));
            }
            tuple_payload(fields, false, direction)
        }
    }
}

#[allow(clippy::too_many_lines)]
fn generate_enum_schema(
    data: &DataEnum,
    attributes: &[Attribute],
    direction: SchemaDirection,
) -> syn::Result<TokenStream2> {
    let container = enum_serde_attrs(attributes, direction)?;
    let tagging = &container.tagging;
    if tagging.other {
        return Err(syn::Error::new_spanned(
            data.enum_token,
            "Serde other belongs on a unit variant",
        ));
    }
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
    for (index, variant) in data.variants.iter().enumerate() {
        let attrs = enum_serde_attrs(&variant.attrs, direction)?;
        let variant_schema = SchemaAttrs::from_attributes(&variant.attrs, direction, false)?;
        if variant_schema.value_type.is_some() {
            return Err(syn::Error::new_spanned(
                variant,
                "schema wire types belong on a field or model",
            ));
        }
        if attrs.tagging.other
            && (tagging.tag.is_none()
                || attrs.tagging.untagged
                || !matches!(variant.fields, Fields::Unit)
                || index + 1 != data.variants.len())
        {
            return Err(syn::Error::new_spanned(
                variant,
                "JsonSchema supports Serde other on the last unit variant of an internally or adjacently tagged enum",
            ));
        }
        if attrs.skip {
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
        if variant_schema.skip {
            // A documentation-only skip still consumes this input tag in Serde.
            // An unknown-tag branch must never accept it as a fallback.
            if !untagged && direction == SchemaDirection::Input {
                seen_names.insert(name);
                seen_names.extend(attrs.aliases);
            }
            continue;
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
            direction,
        )?;
        simple &= unit && !untagged;
        if untagged {
            variants.push(payload);
            continue;
        }
        let fallback_tag = if attrs.tagging.other && direction == SchemaDirection::Input {
            let mut excluded: Vec<_> = seen_names.iter().cloned().collect();
            excluded.sort_unstable();
            // Exactly one branch matches an unknown string. A known string
            // matches both branches and cannot bypass its variant's payload.
            Some(if excluded.is_empty() {
                quote! { fastapi_openapi::Schema::string() }
            } else {
                quote! {
                    fastapi_openapi::Schema::one_of(vec![
                        fastapi_openapi::Schema::string(),
                        fastapi_openapi::Schema::string_enum(vec![#(#excluded.to_string()),*]),
                    ])
                }
            })
        } else {
            None
        };
        let names =
            std::iter::once(&name).chain(attrs.aliases.iter().filter(|alias| *alias != &name));
        for wire_name in names {
            if !seen_names.insert(wire_name.clone()) {
                return Err(syn::Error::new_spanned(
                    variant,
                    format!("duplicate serialized enum variant name or input alias: {wire_name}"),
                ));
            }
            if fallback_tag.is_some() {
                continue;
            }
            simple_names.push(wire_name.clone());
            variants.push(tagged_variant_schema(
                &payload,
                unit,
                wire_name,
                tagging,
                container.deny_unknown_fields,
                direction,
            ));
        }
        if let Some(discriminator) = fallback_tag {
            let tag = tagging.tag.as_deref().expect("validated tagged fallback");
            variants.push(tagged_unit_schema(
                tag,
                &discriminator,
                tagging.content.as_deref(),
                container.deny_unknown_fields,
                direction,
            ));
        }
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

/// Unit variants omit adjacent content on serialization. On input Serde
/// accepts absent or null content and enforces a closed adjacent envelope.
/// Its internally tagged unit visitor instead consumes every remaining field.
fn tagged_unit_schema(
    tag: &str,
    discriminator: &TokenStream2,
    content: Option<&str>,
    deny_unknown_fields: bool,
    direction: SchemaDirection,
) -> TokenStream2 {
    let optional_content = content
        .filter(|_| direction == SchemaDirection::Input)
        .map(|name| {
            quote! { (#name.to_string(), <() as fastapi_openapi::JsonSchema>::schema()), }
        });
    let additional =
        if deny_unknown_fields && (content.is_some() || direction == SchemaDirection::Output) {
            quote! { Some(Box::new(fastapi_openapi::Schema::Boolean(false))) }
        } else {
            quote! { None }
        };
    quote! {
        fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
            properties: std::collections::HashMap::from([(#tag.to_string(), #discriminator), #optional_content]),
            required: vec![#tag.to_string()],
            additional_properties: #additional,
            ..fastapi_openapi::ObjectSchema::default()
        })
    }
}

fn tagged_variant_schema(
    payload: &TokenStream2,
    unit: bool,
    name: &str,
    tagging: &SerdeEnumTagging,
    deny_unknown_fields: bool,
    direction: SchemaDirection,
) -> TokenStream2 {
    if let Some(tag) = &tagging.tag {
        if unit {
            let discriminator =
                quote! { fastapi_openapi::Schema::string_enum(vec![#name.to_string()]) };
            return tagged_unit_schema(
                tag,
                &discriminator,
                tagging.content.as_deref(),
                deny_unknown_fields,
                direction,
            );
        }
        if let Some(content) = &tagging.content {
            let additional = if deny_unknown_fields {
                quote! { Some(Box::new(fastapi_openapi::Schema::Boolean(false))) }
            } else {
                quote! { None }
            };
            quote! {
                fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
                    properties: {
                        let mut properties = std::collections::HashMap::new();
                        properties.insert(#tag.to_string(), fastapi_openapi::Schema::string_enum(vec![#name.to_string()]));
                        properties.insert(#content.to_string(), #payload);
                        properties
                    },
                    required: vec![#tag.to_string(), #content.to_string()],
                    additional_properties: #additional,
                    ..fastapi_openapi::ObjectSchema::default()
                })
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
    }
}

fn schema_impl(
    input: &DeriveInput,
    body: &TokenStream2,
    missing_source: Option<&Type>,
    bounds: Option<&SchemaBounds>,
) -> TokenStream2 {
    let name = &input.ident;
    let name_str = name.to_string();
    let mut generics = input.generics.clone();
    if let Some(bounds) = bounds {
        // Keep predicates on the original type. An explicit bound replaces only
        // the additional constraints inferred by this derive.
        for predicate in bounds {
            generics
                .make_where_clause()
                .predicates
                .push(predicate.clone());
        }
    } else {
        for param in generics.type_params_mut() {
            param
                .bounds
                .push(syn::parse_quote!(fastapi_openapi::JsonSchema));
        }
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
    let missing = missing_source.map(|ty| {
        quote! {
            const ACCEPTS_MISSING: bool = <#ty as fastapi_openapi::JsonSchema>::ACCEPTS_MISSING;
        }
    });
    quote! {
        impl #impl_generics fastapi_openapi::JsonSchema for #name #ty_generics #where_clause {
            #missing

            fn schema() -> fastapi_openapi::Schema {
                fastapi_openapi::SchemaGenerator::json_schema::<Self>()
            }

            fn schema_with(
                __fastapi_schema_generator: &fastapi_openapi::SchemaGenerator,
            ) -> fastapi_openapi::Schema {
                #body
            }

            fn schema_name() -> ::core::option::Option<&'static str> { #component_name }
        }
    }
}

pub fn derive_json_schema_impl(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_schema(&input)
        .unwrap_or_else(|error| error.to_compile_error())
        .into()
}

/// Serde transparent models and infallible conversions delegate missing-field
/// deserialization to their input type. Field adapters and fallible conversions
/// run user code, so their behavior cannot be inferred from the wire shape.
fn missing_input_source(input: &DeriveInput, attrs: &SchemaAttrs) -> syn::Result<Option<Type>> {
    if attrs.value_type.is_some() {
        return Ok(None);
    }
    let direction = SchemaDirection::Input;
    let serde = SerdeSchemaAttrs::from_attributes(&input.attrs, direction)?;
    if serde.infallible_from {
        return Ok(serde.conversion_type);
    }
    if serde.transparent
        && let Data::Struct(data) = &input.data
    {
        for field in &data.fields {
            let serde = SerdeSchemaAttrs::from_attributes(&field.attrs, direction)?;
            let attrs = SchemaAttrs::from_attributes(&field.attrs, direction, false)?;
            if !serde.skip
                && !attrs.skip
                && !serde.custom_deserializer
                && attrs.value_type.is_none()
            {
                return Ok(Some(field.ty.clone()));
            }
        }
    }
    Ok(None)
}

fn expand_schema(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let input_attrs = SchemaAttrs::from_attributes(&input.attrs, SchemaDirection::Input, true)?;
    let output_attrs = SchemaAttrs::from_attributes(&input.attrs, SchemaDirection::Output, true)?;
    let input_schema = schema_body(input, SchemaDirection::Input, &input_attrs)?;
    let output_schema = schema_body(input, SchemaDirection::Output, &output_attrs)?;
    Ok(schema_impl(
        input,
        &quote! {
            match __fastapi_schema_generator.mode() {
                fastapi_openapi::SchemaMode::Input => { #input_schema }
                fastapi_openapi::SchemaMode::Output => { #output_schema }
            }
        },
        missing_input_source(input, &input_attrs)?.as_ref(),
        input_attrs.bounds.as_ref(),
    ))
}

#[allow(clippy::too_many_lines)]
fn schema_body(
    input: &DeriveInput,
    direction: SchemaDirection,
    struct_attrs: &SchemaAttrs,
) -> syn::Result<TokenStream2> {
    let name_str = input.ident.to_string();
    if let Some(schema) = struct_attrs.wire_schema() {
        return Ok(schema);
    }
    let representation = SerdeSchemaAttrs::from_attributes(&input.attrs, direction)?;
    if let Some(wire_type) = representation.conversion_type {
        return Ok(struct_attrs.schema_for_wire_type(&wire_type));
    }
    let data = match &input.data {
        Data::Struct(data) => data,
        Data::Enum(data) => return generate_enum_schema(data, &input.attrs, direction),
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                input,
                "JsonSchema derive does not support unions",
            ));
        }
    };
    let serde_attrs =
        serde_representation_attrs(&input.attrs, RepresentationSite::Struct, false, direction)?;
    let title = struct_attrs.title.as_ref().map_or_else(
        || quote! { Some(#name_str.to_string()) },
        |t| quote! { Some(#t.to_string()) },
    );
    let description = struct_attrs
        .description
        .as_ref()
        .map_or_else(|| quote! { None }, |d| quote! { Some(#d.to_string()) });

    // Flattening and transparency change the wire shape. Select them using the
    // same direction as ordinary fields, then keep that mode for nested models.
    let mut has_flatten = false;
    for field in &data.fields {
        let serde = SerdeSchemaAttrs::from_attributes(&field.attrs, direction)?;
        let attrs = SchemaAttrs::from_attributes(&field.attrs, direction, false)?;
        has_flatten |= serde.flatten && !serde.skip && !attrs.skip;
    }
    if serde_attrs.transparent || has_flatten {
        return generate_struct_representation(input, direction);
    }

    let fields = match &data.fields {
        Fields::Named(fields) => {
            let mut result = Vec::new();
            let mut names = std::collections::HashSet::new();
            for field in &fields.named {
                let attrs = SchemaAttrs::from_attributes(&field.attrs, direction, false)?;
                let serde = SerdeSchemaAttrs::from_attributes(&field.attrs, direction)?;
                if attrs.skip || serde.skip {
                    continue;
                }
                serde_representation_attrs(
                    &field.attrs,
                    RepresentationSite::Struct,
                    attrs.value_type.is_some(),
                    direction,
                )?;
                let validation = crate::validate::parse_validation_attrs(&field.attrs)?;
                let rust_name = field
                    .ident
                    .as_ref()
                    .expect("named field")
                    .unraw()
                    .to_string();
                let field_name = serde.rename.clone().unwrap_or_else(|| {
                    serde_attrs.rename_all.as_ref().map_or_else(
                        || rust_name.clone(),
                        |rule| crate::response_model::apply_rename_all(rule, &rust_name),
                    )
                });
                register_field_names(&mut names, &field_name, &serde.aliases, field, None)?;
                let required = serde.required_property(
                    &field_name,
                    &field.ty,
                    attrs.value_type.is_some(),
                    serde_attrs.default,
                    direction,
                );
                result.push(FieldInfo {
                    name: field_name,
                    aliases: serde.aliases,
                    ty: field.ty.clone(),
                    attrs,
                    validation,
                    required,
                });
            }
            result
        }
        Fields::Unit => return Ok(quote! { <() as fastapi_openapi::JsonSchema>::schema() }),
        Fields::Unnamed(fields) => {
            if fields.unnamed.len() == 1 {
                let field = fields.unnamed.first().expect("one newtype field");
                let serde = SerdeSchemaAttrs::from_attributes(&field.attrs, direction)?;
                let attrs = SchemaAttrs::from_attributes(&field.attrs, direction, false)?;
                // Serde newtype structs delegate to their field even when a
                // skip attribute would omit an ordinary tuple element.
                if serde.skip || attrs.skip {
                    return Err(syn::Error::new_spanned(
                        field,
                        "skipped newtype struct fields require an explicit JsonSchema implementation",
                    ));
                }
            }
            return Ok(tuple_payload(fields, serde_attrs.default, direction)?.0);
        }
    };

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
    let required = required_names(fields.iter().map(|field| &field.required));
    let aliases = fields
        .iter()
        .filter_map(|field| property_aliases(&field.name, &field.aliases));
    let additional = if serde_attrs.deny_unknown_fields {
        quote! { Some(Box::new(fastapi_openapi::Schema::Boolean(false))) }
    } else {
        quote! { None }
    };
    Ok(quote! {
        let mut properties = std::collections::HashMap::new();
        #(#property_insertions)*
        fastapi_openapi::Schema::Object(fastapi_openapi::ObjectSchema {
            title: #title,
            description: #description,
            properties,
            required: #required,
            additional_properties: #additional,
            ..fastapi_openapi::ObjectSchema::default()
        }).with_property_aliases(&[#(#aliases),*])
    })
}

#[cfg(test)]
mod enum_tests {
    use super::*;

    #[test]
    fn invalid_wire_type_annotations_report_a_derive_error() {
        for source in [
            "struct S { #[schema(value_type = )] field: u32 }",
            r#"#[serde(from = "u32", try_from = "String")] struct S(u32);"#,
            r#"#[serde(into = "Vec<")] struct S(u32);"#,
            "struct S { #[schema(value_type = String, value_type = u32)] field: u32 }",
            r#"#[schema(bound = "")] #[schema(bound = "")] struct S<T>(T);"#,
            r#"#[schema(bound = "malformed constraint")] struct S<T>(T);"#,
            r#"struct S { #[schema(bound = "")] value: u32 }"#,
            r#"enum E { #[schema(bound = "")] Item }"#,
            "enum E { #[schema(value_type = String)] Variant }",
            "enum E { #[schema(output_type = u32)] Variant }",
            "#[schema(value_type = String, input_type = u32)] struct S(u32);",
            "#[schema(output_type = u32)] #[schema(value_type = u32)] struct S(u32);",
            "struct S { #[schema(input_type = u32, input_type = u64)] field: u32 }",
            "struct S { #[schema(output_type = u32, output_type = u64)] field: u32 }",
        ] {
            let input = syn::parse_str(source).unwrap();
            assert!(expand_schema(&input).is_err(), "{source}");
        }
    }

    #[test]
    fn bidirectional_codecs_require_both_active_wire_types() {
        for (source, missing) in [
            (
                r#"struct S { #[serde(with = "codec")] #[schema(input_type = u32)] id: Id }"#,
                "output_type",
            ),
            (
                r#"struct S { #[serde(with = "codec")] #[schema(output_type = u32)] id: Id }"#,
                "input_type",
            ),
        ] {
            let input = syn::parse_str(source).unwrap();
            let error = expand_schema(&input).unwrap_err();
            assert!(error.to_string().contains(missing), "{source}: {error}");
        }
    }

    fn struct_error_for(source: &str) -> String {
        let input: DeriveInput = syn::parse_str(source).unwrap();
        expand_schema(&input)
            .expect_err("representation must not produce a misleading schema")
            .to_string()
    }

    #[test]
    fn rejects_ambiguous_flattened_struct_representations() {
        assert!(
            struct_error_for("struct S { #[serde(flatten)] inner: Option<T> }")
                .contains("optional or conditional flattened")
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
        assert!(
            struct_error_for(
                r#"struct S { #[serde(flatten)] inner: T, #[serde(with = "codec")] sibling: String }"#
            )
            .contains("implement JsonSchema explicitly")
        );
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
        assert_eq!(portable_pattern(r"\d+"), None);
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
                r"struct Invalid { #[validate(multiple_of = 1foo)] value: u16 }",
                "integer suffix",
            ),
            (
                r"struct Invalid { #[validate(multiple_of = 0.2typo)] value: f32 }",
                "float suffix",
            ),
            (
                r"struct Invalid { #[validate(multiple_of = 256u8)] value: u16 }",
                "suffix width",
            ),
            (
                r"struct Invalid { #[validate(multiple_of = 0)] value: u16 }",
                "positive finite",
            ),
            (
                r"struct Invalid { #[validate(multiple_of = -2.5)] value: f32 }",
                "positive finite",
            ),
            (
                r"struct Invalid { #[validate(multiple_of = 1e999)] value: f64 }",
                "positive finite",
            ),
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
        generate_enum_schema(&data, &input.attrs, SchemaDirection::Input)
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
        assert!(error_for(r#"enum E { #[serde(alias = "B")] A, B }"#).contains("input alias: B"));
        assert!(
            error_for(r#"enum E { #[serde(rename = "same")] A, #[serde(rename = "same")] B }"#)
                .contains("duplicate serialized")
        );
        assert!(error_for(r"enum E { #[serde(untagged)] A(String), B }").contains("ordered last"));
    }

    #[test]
    fn rejects_fallbacks_with_ambiguous_or_unsupported_wire_shapes() {
        for source in [
            r#"#[serde(tag = "kind")] enum E { #[serde(other)] Unknown, Known }"#,
            r#"#[serde(tag = "kind")] enum E { #[serde(other)] Unknown(String) }"#,
            r"#[serde(untagged)] enum E { #[serde(other)] Unknown }",
            r"enum E { #[serde(other)] Unknown }",
        ] {
            assert!(error_for(source).contains("last unit variant"));
        }
    }

    #[test]
    fn rejects_uninferable_custom_representations() {
        for source in [
            r"enum E { A(#[serde(flatten)] String) }",
            r#"enum E { A { #[serde(with = "codec")] field: String } }"#,
        ] {
            assert!(error_for(source).contains("implement JsonSchema explicitly"));
        }
    }

    #[test]
    fn ordinary_structs_reject_uninferrable_codecs_and_container_shapes() {
        for source in [
            r#"struct S { #[serde(with = "codec")] value: String }"#,
            r#"struct S { #[serde(serialize_with = "encode")] value: String }"#,
            r#"struct S { #[serde(deserialize_with = "decode")] value: String }"#,
            r#"#[serde(tag = "type")] struct S { value: String }"#,
        ] {
            let input = syn::parse_str(source).unwrap();
            assert!(
                expand_schema(&input)
                    .unwrap_err()
                    .to_string()
                    .contains("implement JsonSchema explicitly"),
                "{source}"
            );
        }
    }

    #[test]
    fn directional_names_validate_both_modes_and_reject_collisions() {
        for source in [
            r#"#[serde(rename_all(serialize = "unknown", deserialize = "camelCase"))] struct S { value: String }"#,
            r#"struct S { #[serde(rename(serialize = "a", serialize = "b"))] value: String }"#,
            r#"struct S { #[serde(rename(deserialize = "a", serialize = "same"))] a: String, #[serde(rename(deserialize = "b", serialize = "same"))] b: String }"#,
            r#"enum E { #[serde(rename(deserialize = "a", serialize = "same"))] A, #[serde(rename(deserialize = "b", serialize = "same"))] B }"#,
        ] {
            let input = syn::parse_str(source).unwrap();
            assert!(expand_schema(&input).is_err(), "{source}");
        }
    }

    #[test]
    fn input_field_aliases_reject_collisions_with_names_aliases_and_tags() {
        for source in [
            r#"struct S { #[serde(alias = "b")] a: String, b: String }"#,
            r#"struct S { #[serde(alias = "same")] a: String, #[serde(alias = "same")] b: String }"#,
            r#"#[serde(rename_all = "camelCase")] struct S { first_name: String, #[serde(alias = "firstName")] label: String }"#,
            r#"struct S { #[serde(flatten)] inner: Inner, #[serde(alias = "b")] a: String, b: String }"#,
            r#"enum E { A { #[serde(alias = "b")] a: String, b: String } }"#,
            r#"#[serde(tag = "kind")] enum E { A { #[serde(alias = "kind")] a: String } }"#,
        ] {
            let input = syn::parse_str(source).unwrap();
            assert!(
                expand_schema(&input)
                    .unwrap_err()
                    .to_string()
                    .contains("input alias"),
                "{source}"
            );
        }
    }

    #[test]
    fn input_field_aliases_are_directional_and_scoped_to_one_object() {
        for source in [
            r#"struct S { #[serde(alias = "value", alias = "old", alias = "old")] value: String }"#,
            r#"struct S { #[serde(skip_deserializing, alias = "value")] ignored: String, value: String }"#,
            r#"enum E { A { #[serde(alias = "old")] value: String }, B { #[serde(alias = "old")] value: String } }"#,
            r#"enum E { A { #[serde(alias = "value", alias = "old", alias = "old")] value: String } }"#,
        ] {
            let input = syn::parse_str(source).unwrap();
            assert!(expand_schema(&input).is_ok(), "{source}");
        }
    }

    #[test]
    fn ambiguous_positional_and_transparent_shapes_require_explicit_schemas() {
        for source in [
            r#"struct S(#[serde(skip_serializing_if = "Option::is_none")] Option<String>);"#,
            r#"struct S(#[serde(skip_serializing_if = "omit")] u32, #[serde(skip_serializing_if = "omit")] u32);"#,
            r"struct S(#[serde(skip_serializing)] u32);",
            r"struct S(#[serde(skip_deserializing)] u32);",
            r#"#[serde(transparent)] struct S { #[serde(skip_serializing_if = "Option::is_none")] value: Option<String> }"#,
            r#"struct S { #[serde(flatten, skip_serializing_if = "is_empty")] extra: T }"#,
        ] {
            let input = syn::parse_str(source).unwrap();
            assert!(
                expand_schema(&input)
                    .unwrap_err()
                    .to_string()
                    .contains("explicit JsonSchema"),
                "{source}"
            );
        }
    }
}
