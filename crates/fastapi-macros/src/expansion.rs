//! Resolve generated crate paths while preserving every caller-owned path.
//!
//! The generators use canonical component names. At the public macro boundary
//! those names are resolved through Cargo, including renamed dependencies and
//! facade-only consumers. Protecting input paths before expansion distinguishes
//! them from generated paths without relying on diagnostic-only span locations.

use proc_macro2::{Group, Ident, Literal, Span, TokenStream, TokenTree};
use proc_macro_crate::{FoundCrate, crate_name};
use quote::{ToTokens, quote};

const ROOTS: [(&str, &str); 5] = [
    ("fastapi_core", "fastapi-core"),
    ("fastapi_openapi", "fastapi-openapi"),
    ("fastapi_router", "fastapi-router"),
    ("serde", "serde"),
    ("serde_json", "serde_json"),
];

pub(crate) struct Expansion {
    protected: [String; ROOTS.len()],
}

impl Expansion {
    pub(crate) fn new(inputs: &[TokenStream]) -> Self {
        let mut source = String::new();
        for input in inputs {
            collect_source(input.clone(), &mut source);
        }
        let mut salt = 0_u64;
        loop {
            let prefix = format!("__fastapi_caller_{salt}_");
            if !source.contains(&prefix) {
                return Self {
                    protected: std::array::from_fn(|index| format!("{prefix}{index}")),
                };
            }
            salt += 1;
        }
    }

    pub(crate) fn protect(&self, input: TokenStream) -> TokenStream {
        self.map_tokens(input, None)
    }

    pub(crate) fn finish(&self, output: TokenStream) -> TokenStream {
        let paths = resolved_paths(|package| crate_name(package).ok());
        self.map_tokens(output, Some(&paths))
    }

    fn map_tokens(
        &self,
        tokens: TokenStream,
        resolved: Option<&[TokenStream; ROOTS.len()]>,
    ) -> TokenStream {
        let tokens: Vec<_> = tokens.into_iter().collect();
        let mut output = Vec::with_capacity(tokens.len());
        for (index, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Group(group) => {
                    let mut mapped = Group::new(
                        group.delimiter(),
                        self.map_tokens(group.stream(), resolved),
                    );
                    mapped.set_span(group.span());
                    output.push(TokenTree::Group(mapped));
                }
                TokenTree::Literal(literal) => {
                    output.push(self.map_literal(
                        literal,
                        resolved.is_some(),
                        rust_path_string(&tokens, index),
                    ));
                }
                TokenTree::Ident(ident) => {
                    let spelling = ident.to_string();
                    let (name, raw) = spelling.strip_prefix("r#").map_or((spelling.as_str(), false), |name| (name, true));
                    if resolved.is_some()
                        && let Some(root) = self.protected.iter().position(|protected| name == protected.as_str())
                    {
                        let restored = if raw {
                            Ident::new_raw(ROOTS[root].0, ident.span())
                        } else {
                            Ident::new(ROOTS[root].0, ident.span())
                        };
                        output.push(TokenTree::Ident(restored));
                        continue;
                    }
                    if !double_colon(&tokens, index + 1) || !path_root(&tokens, index) {
                        output.push(token.clone());
                        continue;
                    }
                    let Some(root) = ROOTS.iter().position(|(root, _)| name == *root) else {
                        output.push(token.clone());
                        continue;
                    };
                    if let Some(paths) = resolved {
                        // Resolved roots are absolute. Preserve exactly one leading
                        // separator when the generated template already used `::`.
                        if index >= 2 && double_colon(&tokens, index - 2) {
                            output.pop();
                            output.pop();
                        }
                        output.extend(paths[root].clone());
                    } else {
                        let protected = if raw {
                            Ident::new_raw(&self.protected[root], ident.span())
                        } else {
                            Ident::new(&self.protected[root], ident.span())
                        };
                        output.push(TokenTree::Ident(protected));
                    }
                }
                TokenTree::Punct(_) => output.push(token.clone()),
            }
        }
        output.into_iter().collect()
    }

    fn map_literal(&self, literal: &Literal, restore: bool, protect: bool) -> TokenTree {
        if !restore && !protect {
            return TokenTree::Literal(literal.clone());
        }
        let Ok(string) = syn::parse2::<syn::LitStr>(literal.to_token_stream()) else {
            return TokenTree::Literal(literal.clone());
        };
        let original = string.value();
        let mut value = original.clone();
        for (index, (name, _)) in ROOTS.iter().enumerate() {
            value = if restore {
                value.replace(&self.protected[index], name)
            } else {
                protect_string_paths(&value, name, &self.protected[index])
            };
        }
        if value == original {
            TokenTree::Literal(literal.clone())
        } else {
            let mut literal = Literal::string(&value);
            literal.set_span(string.span());
            TokenTree::Literal(literal)
        }
    }
}

/// Only these attributes are parsed back into Rust syntax by the generators.
/// Ordinary URLs, regexes, examples, aliases and documentation remain literal
/// input throughout expansion and must retain their original interpretation.
fn rust_path_string(tokens: &[TokenTree], index: usize) -> bool {
    index >= 2
        && matches!(&tokens[index - 1], TokenTree::Punct(token) if token.as_char() == '=')
        && matches!(&tokens[index - 2], TokenTree::Ident(name) if matches!(name.to_string().as_str(), "from" | "try_from" | "into" | "bound"))
}

/// Include decoded strings when choosing markers: Unicode escapes in caller
/// literals must not conceal an identifier that would collide after parsing.
fn collect_source(tokens: TokenStream, source: &mut String) {
    for token in tokens {
        source.push_str(&token.to_string());
        if let TokenTree::Literal(literal) = &token
            && let Ok(string) = syn::parse2::<syn::LitStr>(literal.to_token_stream())
        {
            source.push_str(&string.value());
        }
        if let TokenTree::Group(group) = token {
            collect_source(group.stream(), source);
        }
    }
}

fn double_colon(tokens: &[TokenTree], index: usize) -> bool {
    tokens
        .get(index..index.saturating_add(2))
        .is_some_and(|pair| {
            pair.len() == 2
                && pair.iter().all(|token| {
                    matches!(token, TokenTree::Punct(punctuation) if punctuation.as_char() == ':')
                })
        })
}

/// A matching identifier in `module::fastapi_core::T`, qualified associated
/// paths, or a method turbofish is not an external crate root.
fn path_root(tokens: &[TokenTree], index: usize) -> bool {
    if index > 0
        && matches!(&tokens[index - 1], TokenTree::Punct(punctuation) if punctuation.as_char() == '.')
    {
        return false;
    }
    if index < 3 || !double_colon(tokens, index - 2) {
        return true;
    }
    match &tokens[index - 3] {
        TokenTree::Ident(ident) => matches!(
            ident.to_string().as_str(),
            "use" | "as" | "impl" | "dyn" | "return" | "break" | "in" | "for" | "let" | "ref" | "mut"
        ),
        TokenTree::Group(_) => false,
        TokenTree::Punct(punctuation) if punctuation.as_char() == '>' => {
            // A return-type arrow is not a qualified or generic path segment.
            index >= 4
                && matches!(&tokens[index - 4], TokenTree::Punct(previous) if previous.as_char() == '-')
        }
        _ => true,
    }
}

/// Some attributes encode Rust paths as string literals. Protect only the
/// identifier text and retain all surrounding spelling, whitespace and escapes.
/// Restoration also covers diagnostic literals containing those user paths.
fn protect_string_paths(value: &str, name: &str, protected: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut copied = 0;
    for (start, _) in value.match_indices(name) {
        let end = start + name.len();
        let start_boundary = value[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !unicode_ident::is_xid_continue(character));
        let end_boundary = value[end..]
            .chars()
            .next()
            .is_none_or(|character| !unicode_ident::is_xid_continue(character));
        if start_boundary && end_boundary {
            output.push_str(&value[copied..start]);
            output.push_str(protected);
            copied = end;
        }
    }
    output.push_str(&value[copied..]);
    output
}

fn absolute_crate(package: &str, found: FoundCrate) -> TokenStream {
    // `Itself` also occurs in a package's integration tests and doctests, where
    // `crate` names the test harness. Library crates use an explicit self alias.
    let name = match found {
        FoundCrate::Itself => package.replace('-', "_"),
        FoundCrate::Name(name) => name,
    };
    let ident = syn::parse_str::<Ident>(&name)
        .unwrap_or_else(|_| Ident::new_raw(&name, Span::call_site()));
    quote! { ::#ident }
}

fn resolved_paths(
    mut lookup: impl FnMut(&str) -> Option<FoundCrate>,
) -> [TokenStream; ROOTS.len()] {
    let facade = lookup("fastapi-rust").map(|found| absolute_crate("fastapi-rust", found));
    let core = lookup("fastapi-core").map(|found| absolute_crate("fastapi-core", found));
    std::array::from_fn(|index| {
        let (name, package) = ROOTS[index];
        if let Some(found) = lookup(package) {
            return absolute_crate(package, found);
        }
        let member = Ident::new(name, Span::call_site());
        if let Some(facade) = &facade {
            return quote! { #facade::#member };
        }
        if matches!(name, "serde" | "serde_json")
            && let Some(core) = &core
        {
            return quote! { #core::#member };
        }
        // Keep rustc's ordinary missing-dependency diagnostic for consumers of
        // component macros that have not supplied the corresponding library.
        quote! { ::#member }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facade_paths() -> [TokenStream; ROOTS.len()] {
        resolved_paths(|package| {
            (package == "fastapi-rust").then(|| FoundCrate::Name("web".into()))
        })
    }

    #[test]
    fn renamed_facade_resolves_every_generated_dependency() {
        let paths = facade_paths();
        for (index, (root, _)) in ROOTS.iter().enumerate() {
            assert_eq!(paths[index].to_string(), format!(":: web :: {root}"));
        }
    }

    #[test]
    fn direct_and_renamed_components_take_precedence() {
        let paths = resolved_paths(|package| match package {
            "fastapi-rust" => Some(FoundCrate::Name("web".into())),
            "fastapi-core" => Some(FoundCrate::Name("kernel".into())),
            "serde" => Some(FoundCrate::Name("codec".into())),
            _ => None,
        });
        assert_eq!(paths[0].to_string(), ":: kernel");
        assert_eq!(paths[1].to_string(), ":: web :: fastapi_openapi");
        assert_eq!(paths[3].to_string(), ":: codec");
        let components = resolved_paths(|package| {
            (package == "fastapi-core").then(|| FoundCrate::Name("kernel".into()))
        });
        assert_eq!(components[3].to_string(), ":: kernel :: serde");
        assert_eq!(components[4].to_string(), ":: kernel :: serde_json");
    }

    #[test]
    fn package_self_and_keyword_aliases_use_absolute_names() {
        let paths = resolved_paths(|package| match package {
            "fastapi-rust" | "fastapi-core" => Some(FoundCrate::Itself),
            "serde" => Some(FoundCrate::Name("type".into())),
            _ => None,
        });
        assert_eq!(paths[0].to_string(), ":: fastapi_core");
        assert_eq!(paths[1].to_string(), ":: fastapi_rust :: fastapi_openapi");
        assert_eq!(paths[3].to_string(), ":: r#type");
    }

    #[test]
    fn rewrites_roots_inside_macro_groups_without_rewriting_members() {
        let source = quote! {
            vec![fastapi_core::Response::ok(), ::fastapi_core::Response::ok()];
            module::fastapi_core::keep();
            <T as Trait>::fastapi_core::keep();
            value.fastapi_core::<T>();
            use fastapi_openapi::{Schema, JsonSchema};
            use ::fastapi_router::Route;
            fn absolute() -> ::fastapi_core::Response {
                return ::fastapi_core::Response::ok();
            }
        };
        let expansion = Expansion::new(&[]);
        let output = expansion.map_tokens(source, Some(&facade_paths()));
        assert_eq!(output.to_string(), quote! {
            vec![::web::fastapi_core::Response::ok(), ::web::fastapi_core::Response::ok()];
            module::fastapi_core::keep();
            <T as Trait>::fastapi_core::keep();
            value.fastapi_core::<T>();
            use ::web::fastapi_openapi::{Schema, JsonSchema};
            use ::web::fastapi_router::Route;
            fn absolute() -> ::web::fastapi_core::Response {
                return ::web::fastapi_core::Response::ok();
            }
        }.to_string());
    }

    #[test]
    fn protects_user_bodies_types_imports_and_macro_arguments() {
        let source = quote! {
            use fastapi_core::{Local, Trait};
            fn handler(value: ::fastapi_core::Local) -> fastapi_core::Output {
                let label = stringify!(fastapi_core::Local);
                fastapi_core::run(value, label, "fastapi_core::Local")
            }
        };
        let expansion = Expansion::new(&[source.clone()]);
        let protected = expansion.protect(source.clone());
        let output = expansion.map_tokens(quote! {
            #protected
            fn generated() -> fastapi_core::Response {
                fastapi_core::Response::ok()
            }
        }, Some(&facade_paths()));
        assert_eq!(output.to_string(), quote! {
            #source
            fn generated() -> ::web::fastapi_core::Response {
                ::web::fastapi_core::Response::ok()
            }
        }.to_string());
    }

    #[test]
    fn protects_types_parsed_from_serde_conversion_strings() {
        let source = quote! {
            #[serde(from = "r#fastapi_core /* caller comment */ :: Domain")]
            #[serde(into = "fastapi_core::Output")]
            struct Model;
        };
        let expansion = Expansion::new(&[source.clone()]);
        let protected = expansion.protect(source.clone());
        let item: syn::DeriveInput = syn::parse2(protected.clone()).unwrap();
        let values = item.attrs.iter().map(|attr| {
            let meta: syn::MetaNameValue = attr.parse_args().unwrap();
            let syn::Expr::Lit(literal) = meta.value else { panic!("string expression") };
            let syn::Lit::Str(string) = literal.lit else { panic!("string literal") };
            string.parse::<syn::Path>().unwrap()
        }).collect::<Vec<_>>();
        let output = expansion.map_tokens(quote! { #protected (#(#values),*) }, Some(&facade_paths()));
        assert_eq!(output.to_string(), quote! {
            #source (r#fastapi_core::Domain, fastapi_core::Output)
        }.to_string());
    }

    #[test]
    fn code_strings_use_complete_unicode_identifier_boundaries() {
        for value in [
            "fastapi_core_suffix::Id", "prefix_fastapi_core::Id",
            "fastapi_core\u{301}::Id", "\u{3b1}fastapi_core::Id",
        ] {
            assert_eq!(protect_string_paths(value, "fastapi_core", "__protected"), value);
        }
        assert_eq!(
            protect_string_paths("r#fastapi_core /* comment */ :: Id", "fastapi_core", "__protected"),
            "r#__protected /* comment */ :: Id",
        );
    }

    #[test]
    fn plain_urls_examples_aliases_and_patterns_are_never_transformed() {
        let source = quote! {
            "/fastapi_core::literal",
            #[schema(description = "fastapi_core::description", example = "{\"name\":\"serde_json::Value\"}")]
            #[serde(rename = "fastapi_core::alias")]
            #[validate(regex = "[fastapi_core::]+")]
            const LITERAL: &str = "fastapi_core::literal";
        };
        let expansion = Expansion::new(&[source.clone()]);
        assert_eq!(expansion.protect(source.clone()).to_string(), source.to_string());
        assert_eq!(expansion.map_tokens(source.clone(), Some(&facade_paths())).to_string(), source.to_string());
    }

    #[test]
    fn marker_selection_accounts_for_decoded_literals_and_preserves_values() {
        let source: TokenStream = r###"
            const VALUE: &str = "\u{5f}_fastapi_caller_0_0";
            const PATH: &str = r#"fastapi_core::Thing; other_fastapi_core::Thing"#;
        "###.parse().unwrap();
        let expansion = Expansion::new(&[source.clone()]);
        assert!(expansion.protected[0].starts_with("__fastapi_caller_1_"));
        let output = expansion.map_tokens(expansion.protect(source.clone()), Some(&facade_paths()));
        let literals = |tokens: TokenStream| tokens.into_iter().filter_map(|token| {
            syn::parse2::<syn::LitStr>(token.into_token_stream()).ok().map(|value| value.value())
        }).collect::<Vec<_>>();
        assert_eq!(literals(output), literals(source));
    }

    #[test]
    fn explicit_route_collection_keeps_caller_module_paths() {
        let source = quote! { fastapi_core::list, nested::fastapi_core::create };
        let expansion = Expansion::new(&[source.clone()]);
        let output = crate::route::route_collection(expansion.protect(source)).unwrap();
        let output = expansion.map_tokens(output, Some(&facade_paths())).to_string();
        assert!(output.contains("[:: web :: fastapi_core :: RouteEntry ; 2usize]"));
        assert!(output.contains("fastapi_core :: list_route ()"));
        assert!(output.contains("nested :: fastapi_core :: create_route ()"));
        assert!(!output.contains("web :: fastapi_core :: list_route"));
    }
}
