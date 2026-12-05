//! Validation derive macro implementation.
//!
//! Generates a `validate()` method that checks struct fields or the active enum
//! variant, using canonical Serde input names in error locations.
//!
//! # Supported Attributes
//!
//! - `#[validate(length(min = N, max = M))]` - String length constraints
//! - `#[validate(range(min = N, max = M))]` - Numeric range constraints
//! - `#[validate(email)]` - Email format validation
//! - `#[validate(url)]` - URL format validation
//! - `#[validate(regex = "pattern")]` - Regex pattern matching
//! - `#[validate(phone)]` - Phone number validation
//! - `#[validate(contains = "substr")]` - Substring containment
//! - `#[validate(starts_with = "prefix")]` - Prefix matching
//! - `#[validate(ends_with = "suffix")]` - Suffix matching
//! - `#[validate(multiple_of = N)]` - Numeric divisibility
//! - `#[validate(nested)]` - Nested struct validation (calls `Validate` on the field)
//! - `#[validate(custom = path::to::fn_name)]` - Custom validation function

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::ext::IdentExt;
use syn::{
    Attribute, Data, DataEnum, DeriveInput, Expr, Fields, Index, Lit, Member, Meta, Type,
    parse_macro_input,
};

/// Validation constraint parsed from attributes.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct FieldValidation {
    /// Minimum string length.
    pub(crate) length_min: Option<usize>,
    /// Maximum string length.
    pub(crate) length_max: Option<usize>,
    /// Numeric range: >= bound.
    pub(crate) range_ge: Option<RangeBound>,
    /// Numeric range: > bound.
    pub(crate) range_gt: Option<RangeBound>,
    /// Numeric range: <= bound.
    pub(crate) range_le: Option<RangeBound>,
    /// Numeric range: < bound.
    pub(crate) range_lt: Option<RangeBound>,
    /// Email format validation.
    pub(crate) email: bool,
    /// URL format validation.
    pub(crate) url: bool,
    /// Regex pattern.
    pub(crate) regex: Option<String>,
    /// Phone format validation.
    phone: bool,
    /// Value must contain substring.
    contains: Option<String>,
    /// Value must start with prefix.
    starts_with: Option<String>,
    /// Value must end with suffix.
    ends_with: Option<String>,
    /// Divisibility constraint.
    pub(crate) multiple_of: Option<MultipleOf>,
    /// Nested struct validation (delegates to `Validate`).
    nested: bool,
    /// Custom validation function.
    custom: Option<syn::Path>,
}

/// A range literal retains its exact JSON number and a bounded decimal form.
pub(crate) struct RangeBound {
    negative: bool,
    coefficient: u128,
    exponent: i32,
    json: String,
    checked_literal: Option<Expr>,
}

impl RangeBound {
    fn parse(expr: &Expr) -> syn::Result<Self> {
        Self::parse_signed(expr, expr, false)
    }

    fn parse_signed(expr: &Expr, original: &Expr, negative: bool) -> syn::Result<Self> {
        match expr {
            Expr::Paren(paren) => Self::parse_signed(&paren.expr, original, negative),
            Expr::Group(group) => Self::parse_signed(&group.expr, original, negative),
            Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Neg(_)) => {
                Self::parse_signed(&unary.expr, original, !negative)
            }
            Expr::Lit(literal) => match &literal.lit {
                Lit::Int(integer) => Self::from_integer(integer, original, negative),
                Lit::Float(float) => Self::from_float(float, original, negative),
                _ => Err(syn::Error::new_spanned(
                    expr,
                    "expected numeric range literal",
                )),
            },
            _ => Err(syn::Error::new_spanned(
                expr,
                "expected numeric range literal",
            )),
        }
    }

    fn from_integer(integer: &syn::LitInt, original: &Expr, negative: bool) -> syn::Result<Self> {
        let coefficient = integer.base10_parse::<u128>()?;
        let suffix = integer.suffix();
        let maximum = if suffix.is_empty() {
            if negative { 1u128 << 127 } else { u128::MAX }
        } else {
            let (signed, bits) = match suffix {
                "u8" => (false, 8),
                "u16" => (false, 16),
                "u32" => (false, 32),
                "u64" | "usize" => (false, 64),
                "u128" => (false, 128),
                "i8" => (true, 8),
                "i16" => (true, 16),
                "i32" => (true, 32),
                "i64" | "isize" => (true, 64),
                "i128" => (true, 128),
                _ => {
                    return Err(syn::Error::new_spanned(
                        integer,
                        "invalid range integer suffix",
                    ));
                }
            };
            if negative && !signed {
                return Err(syn::Error::new_spanned(
                    original,
                    "negative range bounds cannot have an unsigned suffix",
                ));
            }
            if signed && negative {
                1u128 << (bits - 1)
            } else {
                u128::MAX >> (128 - bits + u32::from(signed))
            }
        };
        if coefficient > maximum {
            return Err(syn::Error::new_spanned(
                original,
                "range integer exceeds its supported width",
            ));
        }
        let negative = negative && coefficient != 0;
        let json = if negative {
            format!("-{coefficient}")
        } else {
            coefficient.to_string()
        };
        Ok(Self {
            negative,
            coefficient,
            exponent: 0,
            json,
            // Preserve pointer-sized suffix checking for the actual target.
            checked_literal: (!suffix.is_empty()).then(|| original.clone()),
        })
    }

    fn from_float(float: &syn::LitFloat, original: &Expr, negative: bool) -> syn::Result<Self> {
        let mut value = match float.suffix() {
            "" | "f64" => float.base10_parse::<f64>()?,
            "f32" => float
                .base10_parse::<f32>()?
                .to_string()
                .parse::<f64>()
                .map_err(|_| syn::Error::new_spanned(float, "invalid range float literal"))?,
            _ => return Err(syn::Error::new_spanned(float, "invalid range float suffix")),
        };
        if negative {
            value = -value;
        }
        let number = serde_json::Number::from_f64(value).ok_or_else(|| {
            syn::Error::new_spanned(original, "range bounds must be finite numbers")
        })?;
        let json = number.to_string();
        let absolute = json.trim_start_matches('-');
        let (digits, exponent) =
            absolute
                .split_once(['e', 'E'])
                .map_or((absolute, 0), |(digits, exponent)| {
                    (
                        digits,
                        exponent
                            .parse::<i32>()
                            .expect("finite JSON number exponent"),
                    )
                });
        let fraction = digits
            .split_once('.')
            .map_or(0, |(_, fraction)| fraction.len());
        let coefficient = digits
            .bytes()
            .filter(u8::is_ascii_digit)
            .fold(0u128, |n, digit| n * 10 + u128::from(digit - b'0'));
        Ok(Self {
            negative: value < 0.0,
            coefficient,
            exponent: exponent - i32::try_from(fraction).expect("finite JSON fraction length"),
            json,
            checked_literal: None,
        })
    }

    fn parts_tokens(&self) -> TokenStream2 {
        let Self {
            negative,
            coefficient,
            exponent,
            checked_literal,
            ..
        } = self;
        let check = checked_literal
            .as_ref()
            .map(|literal| quote! { let _ = #literal; });
        quote! {{
            #check
            fastapi_core::validation::ValidationNumberParts::from_decimal_parts(
                #negative, #coefficient, #exponent
            )
        }}
    }

    pub(crate) fn schema_tokens(&self) -> TokenStream2 {
        let number = &self.json;
        let check = self
            .checked_literal
            .as_ref()
            .map(|literal| quote! { let _ = #literal; });
        quote! {{
            #check
            Some(#number.parse::<serde_json::Number>().expect("validated numeric range literal"))
        }}
    }

    fn compare(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        if self.negative != other.negative {
            return if self.negative {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let magnitude = if self.coefficient == 0 || other.coefficient == 0 {
            self.coefficient.cmp(&other.coefficient)
        } else {
            let order = (i64::from(self.exponent) + i64::from(self.coefficient.ilog10()))
                .cmp(&(i64::from(other.exponent) + i64::from(other.coefficient.ilog10())));
            if order == Ordering::Equal {
                let left = self.coefficient.to_string();
                let right = other.coefficient.to_string();
                let width = left.len().max(right.len());
                left.bytes()
                    .chain(std::iter::repeat(b'0'))
                    .take(width)
                    .cmp(right.bytes().chain(std::iter::repeat(b'0')).take(width))
            } else {
                order
            }
        };
        if self.negative {
            magnitude.reverse()
        } else {
            magnitude
        }
    }
}

pub(crate) enum MultipleOf {
    Integer(u128, TokenStream2),
    Decimal(f64),
    Expression(Expr),
}

impl MultipleOf {
    fn parse(expr: Expr) -> syn::Result<Self> {
        let invalid =
            || syn::Error::new_spanned(&expr, "multiple_of must be a positive finite number");
        match &expr {
            Expr::Paren(paren) => Self::parse((*paren.expr).clone()),
            Expr::Group(group) => Self::parse((*group.expr).clone()),
            Expr::Unary(unary)
                if matches!(unary.op, syn::UnOp::Neg(_)) && matches!(*unary.expr, Expr::Lit(_)) =>
            {
                Err(invalid())
            }
            Expr::Lit(literal) => match &literal.lit {
                Lit::Int(integer) => {
                    let n = integer.base10_parse::<u128>()?;
                    let suffix = integer.suffix();
                    let tokens = if suffix.is_empty() {
                        quote! { #n }
                    } else {
                        let bits = match suffix.strip_prefix(['u', 'i']) {
                            Some("8") => 8,
                            Some("16") => 16,
                            Some("32") => 32,
                            Some("64" | "size") => 64,
                            Some("128") => 128,
                            _ => {
                                return Err(syn::Error::new_spanned(
                                    integer,
                                    "invalid multiple_of integer suffix",
                                ));
                            }
                        };
                        let magnitude_bits = bits - u32::from(suffix.starts_with('i'));
                        if 128 - n.leading_zeros() > magnitude_bits {
                            return Err(syn::Error::new_spanned(
                                integer,
                                "multiple_of integer exceeds its suffix width",
                            ));
                        }
                        // Retain the Rust suffix so rustc also checks the target
                        // pointer width when cross-compiling usize/isize literals.
                        quote! { #integer }
                    };
                    if n == 0 {
                        Err(invalid())
                    } else {
                        Ok(Self::Integer(n, tokens))
                    }
                }
                Lit::Float(float) => {
                    if !matches!(float.suffix(), "" | "f32" | "f64") {
                        return Err(syn::Error::new_spanned(
                            float,
                            "invalid multiple_of float suffix",
                        ));
                    }
                    let n = if float.suffix() == "f32" {
                        float
                            .base10_parse::<f32>()?
                            .to_string()
                            .parse::<f64>()
                            .map_err(|_| invalid())?
                    } else {
                        float.base10_parse::<f64>()?
                    };
                    if n.is_finite() && n > 0.0 {
                        Ok(Self::Decimal(n))
                    } else {
                        Err(invalid())
                    }
                }
                _ => Err(invalid()),
            },
            _ => Ok(Self::Expression(expr)),
        }
    }

    /// Preserve the full integer literal without rounding it to binary64. Only
    /// emit divisors that fit the supported serde_json Number representation.
    pub(crate) fn schema_tokens(&self) -> TokenStream2 {
        match self {
            Self::Integer(n, tokens) => u64::try_from(*n).map_or_else(
                |_| quote! { None },
                |n| quote! {{ let _ = #tokens; Some(#n.into()) }},
            ),
            Self::Decimal(n) => {
                let decimal = n.to_string();
                quote! { #decimal.parse().ok() }
            }
            Self::Expression(_) => quote! { None },
        }
    }
}

pub fn derive_validate_impl(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_validate(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand_validate(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let name = &input.ident;

    let mut generics = input.generics.clone();
    let fields: Vec<_> = match &input.data {
        Data::Struct(data) => data.fields.iter().collect(),
        Data::Enum(data) => data
            .variants
            .iter()
            .flat_map(|variant| &variant.fields)
            .collect(),
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                input,
                "Validate cannot be derived for unions",
            ));
        }
    };
    for field in fields {
        let validation = parse_validation_attrs(&field.attrs)?;
        let ty = extract_option_inner(&field.ty).1.unwrap_or(&field.ty);
        if validation.nested
            && input
                .generics
                .type_params()
                .any(|parameter| type_mentions(ty, &parameter.ident.to_string()))
            && !type_mentions(ty, &name.to_string())
            && !type_mentions(ty, "Self")
        {
            generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote!(#ty: fastapi_core::validation::Validate));
        }
        if validation.length_min.is_some() || validation.length_max.is_some() {
            generics
                .make_where_clause()
                .predicates
                .push(syn::parse_quote!(
                    #ty: fastapi_core::validation::ValidationLength + serde::Serialize
                ));
        }
        if validation.multiple_of.is_some()
            || validation.range_ge.is_some()
            || validation.range_gt.is_some()
            || validation.range_le.is_some()
            || validation.range_lt.is_some()
        {
            generics.make_where_clause().predicates.push(syn::parse_quote!(
                    #ty: fastapi_core::validation::ValidationNumber + ::core::fmt::Display + serde::Serialize
                ));
        }
    }
    let (impl_generics, type_generics, where_clause) = generics.split_for_impl();

    let validations = match &input.data {
        Data::Struct(data) => {
            let serde = crate::openapi::SerdeSchemaAttrs::from_attributes(
                &input.attrs,
                crate::openapi::SchemaDirection::Input,
            )?;
            generate_struct_validations(
                &data.fields,
                serde.rename_all.as_deref(),
                serde.transparent,
            )?
        }
        Data::Enum(data) => generate_enum_validations(data, &input.attrs)?,
        Data::Union(_) => unreachable!("unions were rejected before collecting fields"),
    };

    let expanded = quote! {
        impl #impl_generics fastapi_core::validation::Validate for #name #type_generics #where_clause {
            /// Validate this value against all field constraints.
            ///
            /// # Errors
            ///
            /// Returns `ValidationErrors` if any constraints are violated.
            fn validate(&self) -> Result<(), Box<fastapi_core::ValidationErrors>> {
                use fastapi_core::error::{ValidationError, ValidationErrors, LocItem};

                let mut errors = ValidationErrors::new();

                #validations

                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(Box::new(errors))
                }
            }
        }

        impl #impl_generics #name #type_generics #where_clause {
            /// Validate this value against all field constraints.
            ///
            /// This is a convenience inherent wrapper so callers do not need to import
            /// the [`fastapi_core::validation::Validate`] trait to call `.validate()`.
            pub fn validate(&self) -> Result<(), Box<fastapi_core::ValidationErrors>> {
                <Self as fastapi_core::validation::Validate>::validate(self)
            }
        }
    };

    Ok(expanded)
}

/// Read the name Serde accepts on input, including directional renames.
fn serde_input_name(attrs: &[Attribute], key: &str) -> Option<String> {
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        let Ok(items) = attr
            .parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
        else {
            continue;
        };
        for item in items {
            let value = match item {
                Meta::NameValue(value) if value.path.is_ident(key) => Some(value.value),
                Meta::List(list) if list.path.is_ident(key) => list
                    .parse_args_with(
                        syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
                    )
                    .ok()?
                    .into_iter()
                    .find_map(|item| match item {
                        Meta::NameValue(value) if value.path.is_ident("deserialize") => {
                            Some(value.value)
                        }
                        _ => None,
                    }),
                _ => None,
            };
            if let Some(Expr::Lit(syn::ExprLit {
                lit: Lit::Str(name),
                ..
            })) = value
            {
                return Some(name.value());
            }
        }
    }
    None
}

fn generate_struct_validations(
    fields: &Fields,
    rename_all: Option<&str>,
    transparent: bool,
) -> Result<TokenStream2, syn::Error> {
    let mut validations = Vec::new();

    match fields {
        Fields::Named(named) => {
            for field in &named.named {
                let field_name = field.ident.as_ref().unwrap();
                let field_name_str =
                    serde_input_name(&field.attrs, "rename").unwrap_or_else(|| {
                        let canonical = field_name.unraw().to_string();
                        rename_all.map_or_else(
                            || canonical.clone(),
                            |rule| crate::response_model::apply_rename_all(rule, &canonical),
                        )
                    });
                let field_type = &field.ty;

                let validation = parse_validation_attrs(&field.attrs)?;
                let member = Member::Named(field_name.clone());
                let value = quote! { self.#member };
                let loc = if transparent {
                    quote! { vec![LocItem::field("body")] }
                } else {
                    quote! { vec![LocItem::field("body"), LocItem::field(#field_name_str)] }
                };
                let field_validations =
                    generate_field_validation(&value, &loc, &loc, field_type, &validation);

                if !field_validations.is_empty() {
                    validations.push(field_validations);
                }
            }
        }
        Fields::Unnamed(unnamed) => {
            for (idx, field) in unnamed.unnamed.iter().enumerate() {
                let index_u32 = u32::try_from(idx).map_err(|_| {
                    syn::Error::new(Span::call_site(), "tuple struct has too many fields")
                })?;
                let member = Member::Unnamed(Index {
                    index: index_u32,
                    span: Span::call_site(),
                });
                let value = quote! { self.#member };
                let field_type = &field.ty;

                let validation = parse_validation_attrs(&field.attrs)?;
                let loc = if transparent || unnamed.unnamed.len() == 1 {
                    quote! { vec![LocItem::field("body")] }
                } else {
                    quote! { vec![LocItem::field("body"), LocItem::index(#idx)] }
                };
                let field_validations =
                    generate_field_validation(&value, &loc, &loc, field_type, &validation);

                if !field_validations.is_empty() {
                    validations.push(field_validations);
                }
            }
        }
        Fields::Unit => {
            // Unit structs have no fields to validate.
        }
    }

    Ok(quote! { #(#validations)* })
}

/// Validation observes a deserialized value, so errors use canonical input
/// names. Aliases cannot be recovered after Serde has selected a variant.
#[allow(clippy::too_many_lines)]
fn generate_enum_validations(
    data: &DataEnum,
    attributes: &[Attribute],
) -> syn::Result<TokenStream2> {
    reject_non_field_validators(attributes)?;
    let container = enum_validation_serde_attrs(attributes)?;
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
    let internal_tag = tagging.tag.as_deref().filter(|_| tagging.content.is_none());
    let mut arms = Vec::new();
    let mut seen_names = std::collections::HashSet::new();
    let mut has_untagged = tagging.untagged;
    for (index, variant) in data.variants.iter().enumerate() {
        reject_non_field_validators(&variant.attrs)?;
        let attrs = enum_validation_serde_attrs(&variant.attrs)?;
        if attrs.tagging.tag.is_some() || attrs.tagging.content.is_some() {
            return Err(syn::Error::new_spanned(
                variant,
                "Serde tag and content belong on the enum, not a variant",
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
                "Validate supports Serde other on the last unit variant of an internally or adjacently tagged enum",
            ));
        }
        if attrs.skip {
            for field in &variant.fields {
                reject_skipped_validators(&field.attrs)?;
            }
            let name = &variant.ident;
            arms.push(match &variant.fields {
                Fields::Named(_) => quote! { Self::#name { .. } => {} },
                Fields::Unnamed(_) => quote! { Self::#name(..) => {} },
                Fields::Unit => quote! { Self::#name => {} },
            });
            continue;
        }
        if has_untagged && !tagging.untagged && !attrs.tagging.untagged {
            return Err(syn::Error::new_spanned(
                variant,
                "untagged variants must be ordered last",
            ));
        }
        has_untagged |= attrs.tagging.untagged;
        let untagged = tagging.untagged || attrs.tagging.untagged;
        let name = attrs.rename.clone().unwrap_or_else(|| {
            crate::openapi::rename_variant(
                &variant.ident.unraw().to_string(),
                container.rename_all.as_deref(),
            )
        });
        if !untagged {
            for wire_name in
                std::iter::once(&name).chain(attrs.aliases.iter().filter(|alias| *alias != &name))
            {
                if !seen_names.insert(wire_name.clone()) {
                    return Err(syn::Error::new_spanned(
                        variant,
                        format!("duplicate enum variant input name or alias: {wire_name}"),
                    ));
                }
            }
        }
        let mut prefix = vec![quote! { LocItem::field("body") }];
        if !untagged {
            if let Some(content) = &tagging.content {
                prefix.push(quote! { LocItem::field(#content) });
            } else if tagging.tag.is_none() {
                prefix.push(quote! { LocItem::field(#name) });
            }
        }
        arms.push(generate_variant_validation(
            variant,
            attrs
                .rename_all
                .as_deref()
                .or(container.rename_all_fields.as_deref()),
            if untagged { None } else { internal_tag },
            &prefix,
        )?);
    }
    // An uninhabited enum has no fields; avoid an empty match on a reference.
    Ok(if arms.is_empty() {
        TokenStream2::new()
    } else {
        quote! { match self { #(#arms),* } }
    })
}

fn reject_non_field_validators(attributes: &[Attribute]) -> syn::Result<()> {
    if let Some(attr) = attributes
        .iter()
        .find(|attr| attr.path().is_ident("validate"))
    {
        return Err(syn::Error::new_spanned(
            attr,
            "enum validators belong on variant fields; implement Validate explicitly for a variant-wide constraint",
        ));
    }
    Ok(())
}

fn reject_skipped_validators(attributes: &[Attribute]) -> syn::Result<()> {
    if let Some(attr) = attributes
        .iter()
        .find(|attr| attr.path().is_ident("validate"))
    {
        return Err(syn::Error::new_spanned(
            attr,
            "a validated enum field or variant skipped on input has no input location; implement Validate explicitly",
        ));
    }
    Ok(())
}

/// Codecs and conversion types can change the payload shape independently of
/// the Rust fields. An explicit validator must choose their error locations.
fn enum_validation_serde_attrs(
    attributes: &[Attribute],
) -> syn::Result<crate::openapi::SerdeSchemaAttrs> {
    for attribute in attributes
        .iter()
        .filter(|attr| attr.path().is_ident("serde"))
    {
        let items = attribute.parse_args_with(
            syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
        )?;
        for item in items {
            if [
                "field_identifier",
                "variant_identifier",
                "from",
                "try_from",
                "flatten",
                "transparent",
                "with",
                "deserialize_with",
            ]
            .iter()
            .any(|name| item.path().is_ident(name))
            {
                return Err(syn::Error::new_spanned(
                    &item,
                    "Validate cannot infer input locations for this Serde representation; implement Validate explicitly",
                ));
            }
        }
    }
    crate::openapi::SerdeSchemaAttrs::from_attributes(
        attributes,
        crate::openapi::SchemaDirection::Input,
    )
}

fn generate_variant_validation(
    variant: &syn::Variant,
    rename_all: Option<&str>,
    internal_tag: Option<&str>,
    prefix: &[TokenStream2],
) -> syn::Result<TokenStream2> {
    let name = &variant.ident;
    if let Fields::Unnamed(fields) = &variant.fields
        && fields.unnamed.len() != 1
        && internal_tag.is_some()
    {
        return Err(syn::Error::new_spanned(
            fields,
            "internally tagged Serde enums do not support tuple variants",
        ));
    }
    let mut bindings = Vec::new();
    let mut validations = Vec::new();
    let mut seen_names = std::collections::HashSet::new();
    let mut wire_index = 0usize;
    for (index, field) in variant.fields.iter().enumerate() {
        let attrs = crate::openapi::SerdeSchemaAttrs::from_attributes(
            &field.attrs,
            crate::openapi::SchemaDirection::Input,
        )?;
        let validation = parse_validation_attrs(&field.attrs)?;
        if attrs.skip {
            reject_skipped_validators(&field.attrs)?;
        }
        if field
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("validate"))
        {
            enum_validation_serde_attrs(&field.attrs)?;
        }
        let mut location = prefix.to_vec();
        if !attrs.skip && !attrs.flatten {
            if let Some(ident) = &field.ident {
                let rust_name = ident.unraw().to_string();
                let field_name = attrs.rename.clone().unwrap_or_else(|| {
                    rename_all.map_or_else(
                        || rust_name.clone(),
                        |rule| crate::response_model::apply_rename_all(rule, &rust_name),
                    )
                });
                for wire_name in std::iter::once(&field_name)
                    .chain(attrs.aliases.iter().filter(|alias| *alias != &field_name))
                {
                    if internal_tag == Some(wire_name.as_str()) {
                        return Err(syn::Error::new_spanned(
                            field,
                            "enum field conflicts with the internal Serde tag",
                        ));
                    }
                    if !seen_names.insert(wire_name.clone()) {
                        return Err(syn::Error::new_spanned(
                            field,
                            format!("duplicate enum field input name or alias: {wire_name}"),
                        ));
                    }
                }
                location.push(quote! { LocItem::field(#field_name) });
            } else if variant.fields.len() != 1 {
                location.push(quote! { LocItem::index(#wire_index) });
            }
            wire_index += 1;
        }
        let binding = syn::Ident::new(
            &format!("__fastapi_variant_field_{index}"),
            Span::call_site(),
        );
        let value = quote! { (*#binding) };
        let loc = quote! { vec![#(#location),*] };
        let checks = generate_field_validation(&value, &loc, &loc, &field.ty, &validation);
        let binding = if checks.is_empty() {
            quote! { _ }
        } else {
            validations.push(checks);
            quote! { #binding }
        };
        bindings.push(if let Some(ident) = &field.ident {
            quote! { #ident: #binding }
        } else {
            binding
        });
    }
    let pattern = match &variant.fields {
        Fields::Named(_) => quote! { Self::#name { #(#bindings),* } },
        Fields::Unnamed(_) => quote! { Self::#name(#(#bindings),*) },
        Fields::Unit => quote! { Self::#name },
    };
    Ok(quote! { #pattern => { #(#validations)* } })
}

pub(crate) fn parse_validation_attrs(attrs: &[Attribute]) -> Result<FieldValidation, syn::Error> {
    let mut validation = FieldValidation::default();

    for attr in attrs {
        if !attr.path().is_ident("validate") {
            continue;
        }

        // Parse using syn 2.x's parse_nested_meta.
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("email") {
                validation.email = true;
            } else if meta.path.is_ident("phone") {
                validation.phone = true;
            } else if meta.path.is_ident("url") {
                validation.url = true;
            } else if meta.path.is_ident("nested") {
                validation.nested = true;
            } else if meta.path.is_ident("length") {
                // Parse length(min = N, max = M)
                meta.parse_nested_meta(|nested| {
                    if nested.path.is_ident("min") {
                        let value: syn::LitInt = nested.value()?.parse()?;
                        validation.length_min = Some(value.base10_parse()?);
                    } else if nested.path.is_ident("max") {
                        let value: syn::LitInt = nested.value()?.parse()?;
                        validation.length_max = Some(value.base10_parse()?);
                    } else {
                        return Err(nested.error("unsupported length validator key"));
                    }
                    Ok(())
                })?;
            } else if meta.path.is_ident("range") {
                // Parse range(ge/gt/le/lt = N). For backwards-compat, also accept min/max.
                meta.parse_nested_meta(|nested| {
                    let expr: Expr = nested.value()?.parse()?;
                    let val = RangeBound::parse(&expr)?;

                    if nested.path.is_ident("ge") || nested.path.is_ident("min") {
                        validation.range_ge = Some(val);
                    } else if nested.path.is_ident("gt") {
                        validation.range_gt = Some(val);
                    } else if nested.path.is_ident("le") || nested.path.is_ident("max") {
                        validation.range_le = Some(val);
                    } else if nested.path.is_ident("lt") {
                        validation.range_lt = Some(val);
                    } else {
                        return Err(nested.error("unsupported range validator key"));
                    }
                    Ok(())
                })?;
            } else if meta.path.is_ident("regex") || meta.path.is_ident("pattern") {
                let value: syn::LitStr = meta.value()?.parse()?;
                let pattern = value.value();
                regex::Regex::new(&pattern).map_err(|error| {
                    syn::Error::new(value.span(), format!("invalid validation regex: {error}"))
                })?;
                validation.regex = Some(pattern);
            } else if meta.path.is_ident("contains") {
                let value: syn::LitStr = meta.value()?.parse()?;
                validation.contains = Some(value.value());
            } else if meta.path.is_ident("starts_with") {
                let value: syn::LitStr = meta.value()?.parse()?;
                validation.starts_with = Some(value.value());
            } else if meta.path.is_ident("ends_with") {
                let value: syn::LitStr = meta.value()?.parse()?;
                validation.ends_with = Some(value.value());
            } else if meta.path.is_ident("multiple_of") {
                let value: Expr = meta.value()?.parse()?;
                validation.multiple_of = Some(MultipleOf::parse(value)?);
            } else if meta.path.is_ident("custom") {
                let value: syn::Path = meta.value()?.parse()?;
                validation.custom = Some(value);
            } else {
                return Err(meta.error("unsupported validate() attribute"));
            }
            Ok(())
        })?;
    }

    validate_range_interval(&validation, attrs)?;
    Ok(validation)
}

fn validate_range_interval(validation: &FieldValidation, attrs: &[Attribute]) -> syn::Result<()> {
    for (lower, inclusive_lower) in [
        (validation.range_ge.as_ref(), true),
        (validation.range_gt.as_ref(), false),
    ] {
        for (upper, inclusive_upper) in [
            (validation.range_le.as_ref(), true),
            (validation.range_lt.as_ref(), false),
        ] {
            if let (Some(lower), Some(upper)) = (lower, upper) {
                let ordering = lower.compare(upper);
                if ordering.is_gt() || (ordering.is_eq() && !(inclusive_lower && inclusive_upper)) {
                    return Err(syn::Error::new_spanned(
                        quote! { #(#attrs)* },
                        "numeric range has no possible values",
                    ));
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn generate_field_validation(
    value: &TokenStream2,
    loc: &TokenStream2,
    prefix: &TokenStream2,
    field_type: &Type,
    validation: &FieldValidation,
) -> TokenStream2 {
    let mut checks = Vec::new();

    // Check if this is an Option<T> type - extract inner type for validation
    let (is_optional, _) = extract_option_inner(field_type);

    // Resolve character versus collection length from the actual field type,
    // including aliases, and count at most once even when both bounds exist.
    if validation.length_min.is_some() || validation.length_max.is_some() {
        let minimum = validation.length_min.map(|min| {
            quote! {
                if length < #min {
                    errors.push(ValidationError::string_too_short(#loc, #min)
                        .with_input(serde_json::json!(val)));
                }
            }
        });
        let maximum = validation.length_max.map(|max| {
            quote! {
                if length > #max {
                    errors.push(ValidationError::string_too_long(#loc, #max)
                        .with_input(serde_json::json!(val)));
                }
            }
        });
        let bounds = quote! {
            let length = fastapi_core::validation::ValidationLength::validation_len(val);
            #minimum
            #maximum
        };
        checks.push(if is_optional {
            quote! {
                if let Some(ref val) = #value {
                    #bounds
                }
            }
        } else {
            quote! {{
                let val = &#value;
                #bounds
            }}
        });
    }

    // Check each numeric field once. Non-finite floats are not JSON numbers;
    // ordinary comparisons alone would let NaN pass every bound.
    let mut range_checks = Vec::new();
    if let Some(ge) = &validation.range_ge {
        let bound = ge.parts_tokens();
        let display = &ge.json;
        range_checks.push(quote! {
            if numeric.compare(#bound).is_lt() {
                errors.push(ValidationError::greater_than_equal(#loc, #display)
                    .with_input(serde_json::json!(val)));
            }
        });
    }
    if let Some(gt) = &validation.range_gt {
        let bound = gt.parts_tokens();
        let display = &gt.json;
        range_checks.push(quote! {
            if !numeric.compare(#bound).is_gt() {
                errors.push(ValidationError::value_error(#loc, format!("Input should be greater than {}", #display))
                    .with_input(serde_json::json!(val)));
            }
        });
    }
    if let Some(le) = &validation.range_le {
        let bound = le.parts_tokens();
        let display = &le.json;
        range_checks.push(quote! {
            if numeric.compare(#bound).is_gt() {
                errors.push(ValidationError::less_than_equal(#loc, #display)
                    .with_input(serde_json::json!(val)));
            }
        });
    }
    if let Some(lt) = &validation.range_lt {
        let bound = lt.parts_tokens();
        let display = &lt.json;
        range_checks.push(quote! {
            if !numeric.compare(#bound).is_lt() {
                errors.push(ValidationError::value_error(#loc, format!("Input should be less than {}", #display))
                    .with_input(serde_json::json!(val)));
            }
        });
    }
    if !range_checks.is_empty() {
        let range_validation = quote! {
            if let Some(numeric) = fastapi_core::validation::ValidationNumberParts::from_number(*val) {
                #(#range_checks)*
            } else {
                errors.push(ValidationError::value_error(#loc, "Input should be a finite number")
                    .with_input(serde_json::json!(val)));
            }
        };
        checks.push(if is_optional {
            quote! {
                if let Some(ref val) = #value {
                    #range_validation
                }
            }
        } else {
            quote! {{
                let val = &#value;
                #range_validation
            }}
        });
    }

    // Email validation
    if validation.email {
        let check = if is_optional {
            quote! {
                if let Some(ref val) = #value {
                    if !fastapi_core::validation::is_valid_email(val) {
                        errors.push(ValidationError::invalid_email(#loc)
                            .with_input(serde_json::json!(val)));
                    }
                }
            }
        } else {
            quote! {
                if !fastapi_core::validation::is_valid_email(&#value) {
                    errors.push(ValidationError::invalid_email(#loc)
                        .with_input(serde_json::json!(&#value)));
                }
            }
        };
        checks.push(check);
    }

    // URL validation
    if validation.url {
        let check = if is_optional {
            quote! {
                if let Some(ref val) = #value {
                    if !fastapi_core::validation::is_valid_url(val) {
                        errors.push(ValidationError::invalid_url(#loc)
                            .with_input(serde_json::json!(val)));
                    }
                }
            }
        } else {
            quote! {
                if !fastapi_core::validation::is_valid_url(&#value) {
                    errors.push(ValidationError::invalid_url(#loc)
                        .with_input(serde_json::json!(&#value)));
                }
            }
        };
        checks.push(check);
    }

    // Phone validation
    if validation.phone {
        let check = if is_optional {
            quote! {
                if let Some(ref val) = #value {
                    if !fastapi_core::validation::is_valid_phone(val) {
                        errors.push(ValidationError::value_error(#loc, "Invalid phone number")
                            .with_input(serde_json::json!(val)));
                    }
                }
            }
        } else {
            quote! {
                if !fastapi_core::validation::is_valid_phone(&#value) {
                    errors.push(ValidationError::value_error(#loc, "Invalid phone number")
                        .with_input(serde_json::json!(&#value)));
                }
            }
        };
        checks.push(check);
    }

    // Regex pattern validation
    if let Some(ref pattern) = validation.regex {
        let check = quote! {
            static PATTERN: ::std::sync::LazyLock<fastapi_core::validation::ValidationRegex> =
                ::std::sync::LazyLock::new(|| {
                    fastapi_core::validation::ValidationRegex::new(#pattern)
                        .expect("regex was checked by the Validate derive")
                });
            if !PATTERN.is_match(val) {
                errors.push(ValidationError::pattern_mismatch(#loc, #pattern)
                    .with_input(serde_json::json!(val)));
            }
        };
        checks.push(if is_optional {
            quote! { if let Some(val) = &#value { #check } }
        } else {
            quote! {{ let val = &#value; #check }}
        });
    }

    // contains / starts_with / ends_with
    if let Some(ref needle) = validation.contains {
        let check = if is_optional {
            quote! {
                if let Some(ref val) = #value {
                    if !val.contains(#needle) {
                        errors.push(ValidationError::value_error(#loc, format!("Input should contain '{}'", #needle))
                            .with_input(serde_json::json!(val)));
                    }
                }
            }
        } else {
            quote! {
                if !#value.contains(#needle) {
                    errors.push(ValidationError::value_error(#loc, format!("Input should contain '{}'", #needle))
                        .with_input(serde_json::json!(&#value)));
                }
            }
        };
        checks.push(check);
    }

    if let Some(ref prefix) = validation.starts_with {
        let check = if is_optional {
            quote! {
                if let Some(ref val) = #value {
                    if !val.starts_with(#prefix) {
                        errors.push(ValidationError::value_error(#loc, format!("Input should start with '{}'", #prefix))
                            .with_input(serde_json::json!(val)));
                    }
                }
            }
        } else {
            quote! {
                if !#value.starts_with(#prefix) {
                    errors.push(ValidationError::value_error(#loc, format!("Input should start with '{}'", #prefix))
                        .with_input(serde_json::json!(&#value)));
                }
            }
        };
        checks.push(check);
    }

    if let Some(ref suffix) = validation.ends_with {
        let check = if is_optional {
            quote! {
                if let Some(ref val) = #value {
                    if !val.ends_with(#suffix) {
                        errors.push(ValidationError::value_error(#loc, format!("Input should end with '{}'", #suffix))
                            .with_input(serde_json::json!(val)));
                    }
                }
            }
        } else {
            quote! {
                if !#value.ends_with(#suffix) {
                    errors.push(ValidationError::value_error(#loc, format!("Input should end with '{}'", #suffix))
                        .with_input(serde_json::json!(&#value)));
                }
            }
        };
        checks.push(check);
    }

    // multiple_of
    if let Some(ref multiple_of) = validation.multiple_of {
        let divisor = match multiple_of {
            MultipleOf::Integer(_, tokens) => tokens.clone(),
            MultipleOf::Decimal(n) => quote! { #n },
            MultipleOf::Expression(expr) => {
                // Retain the field's type context for existing constants and expressions.
                let ty = extract_option_inner(field_type).1.unwrap_or(field_type);
                quote! {{ let typed: #ty = #expr; typed }}
            }
        };
        let check = quote! {
            let divisor = #divisor;
            if !fastapi_core::validation::is_validation_multiple(*val, divisor) {
                let input = serde_json::to_value(val).unwrap_or_else(|_| serde_json::Value::String(val.to_string()));
                errors.push(ValidationError::value_error(#loc, format!("Input should be a multiple of {}", divisor))
                    .with_input(input));
            }
        };
        checks.push(if is_optional {
            quote! { if let Some(ref val) = #value { #check } }
        } else {
            quote! {{ let val = &#value; #check }}
        });
    }

    // nested
    if validation.nested {
        let check = if is_optional {
            quote! {
                if let Some(ref val) = #value {
                    if let Err(err) = fastapi_core::validation::Validate::validate(val) {
                        let mut err = *err;
                        for e in &mut err.errors {
                            if e.loc.first().and_then(LocItem::as_str) == Some("body") {
                                e.loc.remove(0);
                            }
                        }
                        let prefix = #prefix;
                        errors.merge(err.with_loc_prefix(prefix));
                    }
                }
            }
        } else {
            quote! {
                if let Err(err) = fastapi_core::validation::Validate::validate(&#value) {
                    let mut err = *err;
                    for e in &mut err.errors {
                        if e.loc.first().and_then(LocItem::as_str) == Some("body") {
                            e.loc.remove(0);
                        }
                    }
                    let prefix = #prefix;
                    errors.merge(err.with_loc_prefix(prefix));
                }
            }
        };
        checks.push(check);
    }

    // Custom validation function
    if let Some(ref func_path) = validation.custom {
        let check = quote! {
            if let Err(msg) = #func_path(&#value) {
                errors.push(ValidationError::value_error(#loc, msg)
                    .with_input(serde_json::json!(&#value)));
            }
        };
        checks.push(check);
    }

    quote! {
        #(#checks)*
    }
}

/// Find generic parameters and recursive model references in nested field types.
/// Recursive fields use the implementation being derived instead of a cyclic
/// `where Self: Validate` requirement.
fn type_mentions(ty: &Type, name: &str) -> bool {
    match ty {
        Type::Reference(reference) => type_mentions(&reference.elem, name),
        Type::Paren(parenthesized) => type_mentions(&parenthesized.elem, name),
        Type::Group(group) => type_mentions(&group.elem, name),
        Type::Array(array) => type_mentions(&array.elem, name),
        Type::Slice(slice) => type_mentions(&slice.elem, name),
        Type::Tuple(tuple) => tuple.elems.iter().any(|ty| type_mentions(ty, name)),
        Type::Path(path) => path.path.segments.iter().any(|segment| {
            segment.ident == name || match &segment.arguments {
                syn::PathArguments::AngleBracketed(arguments) => arguments.args.iter().any(
                    |arg| matches!(arg, syn::GenericArgument::Type(ty) if type_mentions(ty, name)),
                ),
                _ => false,
            }
        }),
        _ => false,
    }
}

/// Check if a type is Option<T> and extract the inner type.
fn extract_option_inner(ty: &Type) -> (bool, Option<&Type>) {
    if let Type::Path(type_path) = ty
        && let Some(segment) = type_path.path.segments.last()
        && segment.ident == "Option"
        && let syn::PathArguments::AngleBracketed(args) = &segment.arguments
        && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
    {
        return (true, Some(inner));
    }
    (false, None)
}

#[cfg(test)]
mod range_tests {
    use super::*;

    fn bound(source: &str) -> RangeBound {
        RangeBound::parse(&syn::parse_str(source).unwrap()).unwrap()
    }

    #[test]
    fn range_literals_keep_exact_sign_magnitude_and_source_precision() {
        for (source, expected) in [
            ("9007199254740993", "9007199254740993"),
            ("18446744073709551615u64", "18446744073709551615"),
            (
                "340282366920938463463374607431768211455u128",
                "340282366920938463463374607431768211455",
            ),
            (
                "-170141183460469231731687303715884105728i128",
                "-170141183460469231731687303715884105728",
            ),
            ("(-128i8)", "-128"),
            ("0xffu16", "255"),
            ("0.1f32", "0.1"),
            ("0.1f64", "0.1"),
        ] {
            assert_eq!(bound(source).json, expected, "{source}");
        }
        assert_eq!(
            bound("0.1f32").compare(&bound("0.1f64")),
            std::cmp::Ordering::Equal
        );
        assert!(
            bound("9007199254740993")
                .compare(&bound("9007199254740992.0"))
                .is_gt()
        );
        assert!(
            bound("-9007199254740993")
                .compare(&bound("-9007199254740992"))
                .is_lt()
        );
        assert!(bound("5e-324").compare(&bound("0")).is_gt());
    }

    #[test]
    fn range_literals_reject_bad_suffixes_widths_and_non_finite_values() {
        for source in [
            "1garbage",
            "0.2garbage",
            "256u8",
            "128i8",
            "-129i8",
            "-1u8",
            "18446744073709551616u64",
            "170141183460469231731687303715884105728i128",
            "-170141183460469231731687303715884105729i128",
            "340282366920938463463374607431768211456",
            "1e999",
            "-1e999",
            "3.5e38f32",
        ] {
            let expression = syn::parse_str(source).unwrap();
            assert!(RangeBound::parse(&expression).is_err(), "{source}");
        }
    }

    #[test]
    fn contradictory_intervals_are_checked_without_integer_rounding() {
        for constraints in [
            "ge = 2, le = 1",
            "gt = 1, le = 1",
            "ge = 1, lt = 1",
            "ge = 9007199254740993, le = 9007199254740992",
            "gt = -9007199254740992, lt = -9007199254740993",
        ] {
            let source =
                format!("struct Invalid {{ #[validate(range({constraints}))] value: u64 }}");
            let input: DeriveInput = syn::parse_str(&source).unwrap();
            let Data::Struct(data) = input.data else {
                unreachable!()
            };
            let error = parse_validation_attrs(&data.fields.iter().next().unwrap().attrs)
                .err()
                .expect("empty range must be rejected");
            assert!(
                error.to_string().contains("no possible values"),
                "{source}: {error}"
            );
        }
        let source: DeriveInput = syn::parse_quote! {
            struct Singleton { #[validate(range(ge = 9007199254740993, le = 9007199254740993))] value: u64 }
        };
        let Data::Struct(data) = source.data else {
            unreachable!()
        };
        assert!(parse_validation_attrs(&data.fields.iter().next().unwrap().attrs).is_ok());
    }
}

#[cfg(test)]
mod enum_tests {
    use super::*;

    fn error(source: &str) -> String {
        let input = syn::parse_str(source).expect("valid enum syntax");
        expand_validate(&input)
            .expect_err("ambiguous validation must be rejected")
            .to_string()
    }

    #[test]
    fn rejects_ambiguous_serde_input_representations() {
        for source in [
            r#"#[serde(from = "String")] enum Model { Value(#[validate(email)] String) }"#,
            r#"#[serde(try_from = "String")] enum Model { Value(#[validate(email)] String) }"#,
            r#"#[serde(field_identifier)] enum Model { Value }"#,
            r#"#[serde(variant_identifier)] enum Model { Value }"#,
            r#"#[serde(transparent)] enum Model { Value(#[validate(email)] String) }"#,
            r#"enum Model { #[serde(deserialize_with = "read")] Value(#[validate(email)] String) }"#,
            r#"enum Model { Value(#[serde(with = "codec")] #[validate(nested)] Inner) }"#,
            r#"enum Model { Value { #[serde(flatten)] #[validate(nested)] inner: Inner } }"#,
        ] {
            assert!(
                error(source).contains("cannot infer input locations"),
                "{source}"
            );
        }
    }

    #[test]
    fn rejects_constraints_without_input_fields() {
        for source in [
            "#[validate(nested)] enum Model { Value }",
            "enum Model { #[validate(nested)] Value(String) }",
        ] {
            assert!(
                error(source).contains("belong on variant fields"),
                "{source}"
            );
        }
        for source in [
            "enum Model { #[serde(skip)] Value(#[validate(email)] String) }",
            "enum Model { #[serde(skip_deserializing)] Value { #[validate(email)] email: String } }",
            "enum Model { Value(#[serde(skip)] #[validate(email)] String) }",
            "enum Model { Value { #[serde(skip_deserializing)] #[validate(email)] email: String } }",
        ] {
            assert!(error(source).contains("has no input location"), "{source}");
        }
    }

    #[test]
    fn rejects_invalid_tag_shapes_and_ambiguous_names() {
        for (source, message) in [
            (
                r#"#[serde(tag = "kind")] enum Model { Value(String, String) }"#,
                "tuple variants",
            ),
            (
                r#"#[serde(content = "data")] enum Model { Value }"#,
                "requires a tag",
            ),
            (
                r#"#[serde(tag = "kind", content = "kind")] enum Model { Value }"#,
                "different names",
            ),
            (
                r#"#[serde(untagged, tag = "kind")] enum Model { Value }"#,
                "cannot be combined",
            ),
            (
                r#"#[serde(other)] enum Model { Value }"#,
                "belongs on a unit variant",
            ),
            (
                r#"enum Model { #[serde(other)] Value }"#,
                "last unit variant",
            ),
            (
                r#"#[serde(tag = "kind")] enum Model { #[serde(other)] Other, Value }"#,
                "last unit variant",
            ),
            (
                r#"enum Model { #[serde(tag = "kind")] Value }"#,
                "belong on the enum",
            ),
            (
                r#"enum Model { #[serde(untagged)] Value(String), Next(String) }"#,
                "ordered last",
            ),
            (
                r#"enum Model { #[serde(alias = "Next")] Value, Next }"#,
                "duplicate enum variant",
            ),
            (
                r#"enum Model { #[serde(rename = "same")] Value, #[serde(rename = "same")] Next }"#,
                "duplicate enum variant",
            ),
            (
                r#"enum Model { Value { #[serde(alias = "next")] first: String, next: String } }"#,
                "duplicate enum field",
            ),
            (
                r#"#[serde(tag = "kind")] enum Model { Value { #[serde(alias = "kind")] name: String } }"#,
                "conflicts with the internal",
            ),
        ] {
            assert!(error(source).contains(message), "{source}");
        }
    }

    #[test]
    fn accepts_each_enum_representation_and_output_only_metadata() {
        for source in [
            "enum Empty {}",
            "enum Model { Value { #[validate(email)] email: String }, Pair(#[validate(range(ge = 1))] u64, String), Newtype(#[validate(nested)] Inner), Unit }",
            r#"#[serde(tag = "kind")] enum Model { Value { #[validate(email)] email: String }, Newtype(#[validate(nested)] Inner), #[serde(other)] Other }"#,
            r#"#[serde(tag = "kind", content = "data")] enum Model { Value(#[validate(email)] String), Pair(#[validate(range(ge = 1))] u64, String) }"#,
            "#[serde(untagged)] enum Model { Value(#[validate(email)] String), Unit }",
            "enum Model { Value(#[validate(email)] String), #[serde(untagged)] Fallback(#[validate(length(min = 1))] String) }",
            r#"#[serde(into = "String")] enum Model { #[serde(skip_serializing)] Value(#[serde(serialize_with = "write")] #[validate(email)] String) }"#,
            r#"#[serde(tag = "kind")] enum Model { Value { #[validate(email)] email: String }, #[serde(skip)] Ignored(String, String) }"#,
        ] {
            let input = syn::parse_str(source).unwrap();
            let expanded = expand_validate(&input).unwrap_or_else(|err| panic!("{source}: {err}"));
            syn::parse2::<syn::File>(expanded).expect("generated valid Rust items");
        }
    }

    #[test]
    fn recursive_fields_avoid_cyclic_trait_predicates() {
        let input = syn::parse_quote! {
            enum Tree<T> {
                Leaf(#[validate(nested)] T),
                Branch(#[validate(nested)] Vec<Tree<T>>),
                Boxed(#[validate(nested)] Box<Self>),
            }
        };
        let expanded = syn::parse2::<syn::File>(expand_validate(&input).unwrap()).unwrap();
        for item in expanded.items {
            let syn::Item::Impl(implementation) = item else {
                panic!("expected generated impl");
            };
            let predicates = &implementation.generics.where_clause.unwrap().predicates;
            assert_eq!(predicates.len(), 1);
            assert_eq!(
                quote! { #predicates }.to_string(),
                "T : fastapi_core :: validation :: Validate"
            );
        }
    }
}
