use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::ext::IdentExt;
use syn::{Attribute, Data, DeriveInput, Expr, Fields, Lit, Meta, parse_macro_input};

pub fn derive_response_model_aliases_impl(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_aliases(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand_aliases(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let ident = &input.ident;
    let Data::Struct(data_struct) = &input.data else {
        return Err(syn::Error::new_spanned(
            ident,
            "ResponseModelAliases can only be derived for structs",
        ));
    };

    let container = serde_items(&input.attrs)?;
    if let Some(attribute) = container.iter().find(|attribute| {
        attribute.path().is_ident("transparent") || attribute.path().is_ident("into")
    }) {
        return Err(syn::Error::new_spanned(
            attribute,
            "ResponseModelAliases cannot infer this output representation; supply an explicit alias mapping",
        ));
    }
    let rename_all = serialization_name(&container, "rename_all")?;

    let Fields::Named(fields_named) = &data_struct.fields else {
        return Err(syn::Error::new_spanned(
            ident,
            "ResponseModelAliases requires a struct with named fields",
        ));
    };

    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut names = std::collections::HashSet::new();
    for field in &fields_named.named {
        let attrs = serde_items(&field.attrs)?;
        if attrs.iter().any(|attr| {
            matches!(attr, Meta::Path(path) if path.is_ident("skip") || path.is_ident("skip_serializing"))
        }) {
            continue;
        }
        if let Some(attribute) = attrs.iter().find(|attr| attr.path().is_ident("flatten")) {
            return Err(syn::Error::new_spanned(
                attribute,
                "ResponseModelAliases cannot infer flattened output fields; supply an explicit alias mapping",
            ));
        }
        let canonical = field
            .ident
            .as_ref()
            .expect("named field")
            .unraw()
            .to_string();
        let alias = serialization_name(&attrs, "rename")?
            .or_else(|| {
                rename_all
                    .as_deref()
                    .map(|rule| apply_rename_all(rule, &canonical))
            })
            .unwrap_or_else(|| canonical.clone());

        if !names.insert(alias.clone()) {
            return Err(syn::Error::new_spanned(
                field,
                "ResponseModelAliases requires unique serialized field names",
            ));
        }
        if alias != canonical {
            pairs.push((canonical, alias));
        }
    }

    let pairs_tokens = pairs.iter().map(|(canonical, alias)| {
        quote! { (#canonical, #alias) }
    });
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();

    Ok(quote! {
        impl #impl_generics fastapi_core::ResponseModelAliases for #ident #type_generics #where_clause {
            fn response_model_aliases() -> &'static [(&'static str, &'static str)] {
                &[#(#pairs_tokens),*]
            }
        }

        impl #impl_generics fastapi_core::ResponseModelType for #ident #type_generics #where_clause {
            type Model = Self;
        }
    })
}

/// Parse complete Serde entries before selecting names. Leaving an unrelated
/// value unconsumed makes parse_nested_meta stop before later rename attributes.
fn serde_items(attrs: &[Attribute]) -> syn::Result<Vec<Meta>> {
    let mut items = Vec::new();
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        items.extend(attr.parse_args_with(
            syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
        )?);
    }
    Ok(items)
}

fn serialization_name(items: &[Meta], key: &str) -> syn::Result<Option<String>> {
    fn name_value(value: &Expr) -> syn::Result<String> {
        if let Expr::Lit(literal) = value
            && let Lit::Str(name) = &literal.lit
        {
            Ok(name.value())
        } else {
            Err(syn::Error::new_spanned(
                value,
                "expected a Serde name string",
            ))
        }
    }

    let mut name = None;
    for item in items.iter().filter(|item| item.path().is_ident(key)) {
        let candidate = match item {
            Meta::NameValue(value) => Some(name_value(&value.value)?),
            Meta::List(list) => {
                let mut serialized = None;
                for direction in list.parse_args_with(
                    syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
                )? {
                    let Meta::NameValue(value) = direction else {
                        return Err(syn::Error::new_spanned(
                            direction,
                            "expected serialize or deserialize name",
                        ));
                    };
                    if !value.path.is_ident("serialize") && !value.path.is_ident("deserialize") {
                        return Err(syn::Error::new_spanned(
                            value,
                            "expected serialize or deserialize name",
                        ));
                    }
                    let value_name = name_value(&value.value)?;
                    if value.path.is_ident("serialize") && serialized.replace(value_name).is_some()
                    {
                        return Err(syn::Error::new_spanned(
                            value,
                            "duplicate Serde serialization name",
                        ));
                    }
                }
                serialized
            }
            Meta::Path(_) => return Err(syn::Error::new_spanned(item, "expected a Serde name")),
        };
        if let Some(candidate) = candidate {
            if key == "rename_all"
                && !matches!(
                    candidate.as_str(),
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
                    item,
                    "unsupported Serde rename rule",
                ));
            }
            if name.replace(candidate).is_some() {
                return Err(syn::Error::new_spanned(
                    item,
                    "duplicate Serde serialization name",
                ));
            }
        }
    }
    Ok(name)
}

pub(super) fn apply_rename_all(rule: &str, s: &str) -> String {
    // Serde's field rules preserve internal capitals. In particular, lowercase
    // and snake_case retain the field name rather than folding its characters.
    match rule {
        "UPPERCASE" | "SCREAMING_SNAKE_CASE" => s.to_ascii_uppercase(),
        "kebab-case" => s.replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => s.replace('_', "-").to_ascii_uppercase(),
        "camelCase" => snake_to_camel(s, false),
        "PascalCase" => snake_to_camel(s, true),
        _ => s.to_string(),
    }
}

fn snake_to_camel(s: &str, pascal: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut capitalize = true;
    for ch in s.chars() {
        if ch == '_' {
            capitalize = true;
        } else if capitalize {
            out.push(ch.to_ascii_uppercase());
            capitalize = false;
        } else {
            out.push(ch);
        }
    }
    if !pascal && let Some(first) = out.get_mut(..1) {
        first.make_ascii_lowercase();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_alias_parsing_retains_serialization_names_in_both_orders() {
        for input in [
            syn::parse_quote! {
                struct Model {
                    #[serde(rename(deserialize = "incoming", serialize = "privateValue"))]
                    secret: String,
                }
            },
            syn::parse_quote! {
                struct Model {
                    #[serde(rename(serialize = "privateValue", deserialize = "incoming"))]
                    secret: String,
                }
            },
            syn::parse_quote! {
                struct Model {
                    #[serde(default = "String::new", rename = "privateValue")]
                    secret: String,
                }
            },
        ] {
            let input: DeriveInput = input;
            let Data::Struct(data) = input.data else {
                unreachable!()
            };
            let field = data.fields.iter().next().unwrap();
            assert_eq!(
                serialization_name(&serde_items(&field.attrs).unwrap(), "rename").unwrap(),
                Some("privateValue".into())
            );
        }
    }

    #[test]
    fn container_alias_parsing_retains_direction_after_other_metadata() {
        let input: DeriveInput = syn::parse_quote! {
            #[serde(default = "defaults", rename_all(deserialize = "snake_case", serialize = "camelCase"))]
            struct Model { secret_key: String }
        };
        assert_eq!(
            serialization_name(&serde_items(&input.attrs).unwrap(), "rename_all").unwrap(),
            Some("camelCase".into())
        );
    }

    #[test]
    fn field_case_rules_preserve_serde_internal_capitals() {
        assert_eq!(apply_rename_all("camelCase", "secret_KEY"), "secretKEY");
        assert_eq!(apply_rename_all("PascalCase", "secret_KEY"), "SecretKEY");
        assert_eq!(apply_rename_all("lowercase", "secret_KEY"), "secret_KEY");
    }

    #[test]
    fn malformed_or_ambiguous_aliases_fail_at_derivation() {
        for (input, expected) in [
            (
                syn::parse_quote! {
                    struct Model { #[serde(rename(serialize = 7))] secret: String }
                },
                "expected a Serde name string",
            ),
            (
                syn::parse_quote! {
                    #[serde(rename_all = "unsupported")]
                    struct Model { secret: String }
                },
                "unsupported Serde rename rule",
            ),
            (
                syn::parse_quote! {
                    struct Model {
                        #[serde(rename = "first", rename(serialize = "second"))]
                        secret: String,
                    }
                },
                "duplicate Serde serialization name",
            ),
            (
                syn::parse_quote! {
                    struct Model {
                        #[serde(rename = "value")]
                        secret: String,
                        value: String,
                    }
                },
                "unique serialized field names",
            ),
            (
                syn::parse_quote! {
                    struct Model { #[serde(flatten)] nested: Other }
                },
                "flattened output fields",
            ),
            (
                syn::parse_quote! {
                    #[serde(transparent)]
                    struct Model { nested: Other }
                },
                "output representation",
            ),
            (
                syn::parse_quote! {
                    #[serde(into = "Other")]
                    struct Model { secret: String }
                },
                "output representation",
            ),
        ] {
            let error = expand_aliases(&input).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }
}
