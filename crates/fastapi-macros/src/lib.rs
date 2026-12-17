//! Procedural macros for fastapi_rust.
//!
//! This crate provides the following macros:
//!
//! - Route macros: `#[get]`, `#[post]`, `#[put]`, `#[delete]`, `#[patch]`, `#[head]`, `#[options]`
//! - `routes![handler, module::handler]` for explicit typed route collections
//! - `#[derive(Validate)]` for compile-time validation
//! - `#[derive(JsonSchema)]` for OpenAPI schema generation
//!
//! # Role In The System
//!
//! `fastapi-macros` is the compile-time glue that keeps the runtime minimal.
//! It analyzes handler signatures, generates route registration metadata, and
//! enforces validation/schema rules without any runtime reflection. The emitted
//! code targets types from `fastapi-core` and `fastapi-openapi`, and is re-exported
//! by the `fastapi` facade crate for user ergonomics.
//!
//! # Example
//!
//! ```ignore
//! use fastapi::prelude::*;
//!
//! #[get("/items/{id}")]
//! async fn get_item(cx: &Cx, id: Path<i64>) -> Json<Item> {
//!     // ...
//! }
//! ```

#![forbid(unsafe_code)]

use proc_macro::TokenStream;

mod depends;
mod expansion;
mod openapi;
mod param;
mod response_model;
mod route;
mod validate;

/// Resolve generated library paths without requiring imports at the call site.
/// Caller tokens are protected before lowering, including paths embedded in
/// Serde conversion and schema-bound strings, then restored unchanged.
fn expand_input(input: TokenStream, expand: impl FnOnce(TokenStream) -> TokenStream) -> TokenStream {
    let input = proc_macro2::TokenStream::from(input);
    let expansion = expansion::Expansion::new(std::slice::from_ref(&input));
    let output = expand(expansion.protect(input).into());
    expansion.finish(output.into()).into()
}

fn expand_attribute(
    attr: TokenStream,
    item: TokenStream,
    expand: impl FnOnce(TokenStream, TokenStream) -> TokenStream,
) -> TokenStream {
    let attr = proc_macro2::TokenStream::from(attr);
    let item = proc_macro2::TokenStream::from(item);
    let expansion = expansion::Expansion::new(&[attr.clone(), item.clone()]);
    let output = expand(
        expansion.protect(attr).into(),
        expansion.protect(item).into(),
    );
    expansion.finish(output.into()).into()
}

fn route_attribute(method: &str, attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_attribute(attr, item, |attr, item| route::route_impl(method, attr, item))
}

/// Construct an explicit, ordered collection of route entries.
///
/// Each path names a handler annotated with `#[get]`, `#[post]`, or another
/// route attribute. This calls its generated `<handler>_route()` factory and
/// returns `[fastapi_core::RouteEntry; N]`. Only the listed handlers are included;
/// there is no global registry or linker-dependent discovery. The resulting
/// entries retain their handlers, extractors, dependencies and OpenAPI metadata.
///
/// Pass the collection to `AppBuilder::routes` or `APIRouter::routes`. Prefixes,
/// middleware, the caller's request context and application validation are
/// applied through the same path as individually supplied route entries.
///
/// # Example
///
/// ```ignore
/// use fastapi_rust::prelude::*;
///
/// #[get("/items/{id}")]
/// async fn get_item(Path(id): Path<u64>) -> Json<u64> {
///     Json(id)
/// }
///
/// let app = App::builder()
///     .routes(routes![get_item])
///     .require_routes()
///     .try_build()?;
/// // Use app.handle(&request_context, &mut request).await in the caller's service.
/// ```
#[proc_macro]
pub fn routes(input: TokenStream) -> TokenStream {
    expand_input(input, |input| {
        route::route_collection(input.into())
            .unwrap_or_else(|error| error.to_compile_error())
            .into()
    })
}

/// Register a free function as the dependency provider for its local result type.
///
/// Return `Result<Value, Error>`. Named providers also accept Rust result aliases.
/// Owned parameters use `FromRequest` in declaration
/// order and their errors convert to `Error` via `From`. The provider may also
/// borrow `&Cx`, `&RequestContext`, `&Request`, or `&mut Request`. Both sync and
/// async functions work with the usual `Depends<Value>` cache, scopes and overrides.
/// Use `provider = PrimaryPool` to generate a distinct injectable newtype for the
/// result. Routes can then take `Depends<PrimaryPool>`. Two functions returning
/// the same type get independent caches and overrides. Direct function calls
/// retain the declared result type.
///
/// A result alias or aliased cleanup pair requires `provider = Name`: Rust's
/// orphan rules need a concrete local provider type for the generated impl.
///
/// Use `infallible` when the function returns its value directly. Its generated
/// dependency uses `Infallible` by default; add `error = ErrorType` when request
/// extraction can fail. This keeps direct calls infallible while preserving the
/// actual HTTP extraction error. Generic functions require `provider = Name`;
/// the generated provider retains all generic configuration parameters even
/// when they do not occur in the value. Use `Name::<T>::from_value(value)` to
/// construct a generic provider for a dependency override.
///
/// With `cleanup`, return `Result<(Value, CleanupFn), Error>` or an optional
/// callback and take `DependsCleanup<Value>` in consumers. When `provider = Name`
/// is also present, take `DependsCleanup<Name>`. The resolver registers teardown
/// once per acquisition at the lifetime selected by the consumer.
///
/// Use `security = ExtractorType` to expose a credential extractor's OpenAPI
/// metadata, and `is_missing = predicate` to classify absent inputs when a route
/// takes an optional dependency.
///
/// Named `#[path]` parameters read route captures, just as `#[query]`, `#[header]`
/// and `#[cookie]` select their request sources. For example, `#[path] id: u64`
/// reads `{id}`, and `#[path(alias = "item_id")] id: u64` reads `{item_id}`.
/// A grouped `Path<T>` or its type alias can also own captures through nested,
/// application, and router dependencies.
///
/// `#[query(default = expression)]` supplies a plain argument only when its
/// query input is absent. The expression runs lazily during extraction; a
/// present malformed value still rejects the request. Routes support the same
/// syntax, and direct Rust calls retain their ordinary explicit arguments.
/// Concrete literal defaults can appear in OpenAPI when every consumer of that
/// wire parameter is optional and agrees on the default. Other expressions,
/// including method calls and empty arrays, are not evaluated for documentation.
#[proc_macro_attribute]
pub fn depends(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_attribute(attr, item, |attr, item| {
        let options = syn::parse_macro_input!(attr as depends::Options);
        let function = syn::parse_macro_input!(item as syn::ItemFn);
        depends::expand(options, function)
            .unwrap_or_else(|error| error.to_compile_error())
            .into()
    })
}

/// Mark a function as a GET handler.
///
/// With an explicit `response_model`, `response_model_by_alias = false` writes
/// canonical root field names instead of Serde serialization names. Use
/// `response_model_by_alias = true` to select canonical fields while retaining
/// their output aliases. Derive `ResponseModelAliases` on the object model;
/// optional, boxed and sequence wrappers forward its metadata automatically.
///
/// `response_model_exclude_defaults` omits root fields equal to the object
/// model's serialized `Default` value. Deriving `ResponseModelAliases` also
/// supplies the `ResponseModelType` metadata this option requires. The explicit
/// `= false` form needs no metadata or `Default` implementation. Nested fields
/// are compared as complete values and keep their own Serde names. These
/// filters preserve the full declared serialization schema in OpenAPI, just
/// like response include/exclude selectors.
///
/// # Example
///
/// ```ignore
/// #[get("/items")]
/// async fn list_items() -> Json<Vec<Item>> {
///     // ...
/// }
/// ```
#[proc_macro_attribute]
pub fn get(attr: TokenStream, item: TokenStream) -> TokenStream {
    route_attribute("Get", attr, item)
}

/// Mark a function as a POST handler.
#[proc_macro_attribute]
pub fn post(attr: TokenStream, item: TokenStream) -> TokenStream {
    route_attribute("Post", attr, item)
}

/// Mark a function as a PUT handler.
#[proc_macro_attribute]
pub fn put(attr: TokenStream, item: TokenStream) -> TokenStream {
    route_attribute("Put", attr, item)
}

/// Mark a function as a DELETE handler.
#[proc_macro_attribute]
pub fn delete(attr: TokenStream, item: TokenStream) -> TokenStream {
    route_attribute("Delete", attr, item)
}

/// Mark a function as a PATCH handler.
#[proc_macro_attribute]
pub fn patch(attr: TokenStream, item: TokenStream) -> TokenStream {
    route_attribute("Patch", attr, item)
}

/// Mark a function as a HEAD handler.
///
/// HEAD requests are identical to GET but return only headers, not body.
/// Useful for checking resource existence or metadata without full content.
///
/// # Example
///
/// ```ignore
/// #[head("/items/{id}")]
/// async fn head_item(id: Path<i64>) -> StatusCode {
///     StatusCode::OK
/// }
/// ```
#[proc_macro_attribute]
pub fn head(attr: TokenStream, item: TokenStream) -> TokenStream {
    route_attribute("Head", attr, item)
}

/// Mark a function as an OPTIONS handler.
///
/// OPTIONS requests return allowed methods and CORS headers for a resource.
///
/// # Example
///
/// ```ignore
/// #[options("/items")]
/// async fn options_items() -> Response {
///     Response::builder()
///         .header("Allow", "GET, POST, OPTIONS")
///         .body(())
/// }
/// ```
#[proc_macro_attribute]
pub fn options(attr: TokenStream, item: TokenStream) -> TokenStream {
    route_attribute("Options", attr, item)
}

/// Derive validation for a struct.
///
/// # Validation Attributes
///
/// - `#[validate(length(min = 1, max = 100))]` - String length
/// - `#[validate(range(min = 0.0, max = 1.0))]` - Numeric range
/// - `#[validate(email)]` - Email format
/// - `#[validate(regex = "pattern")]` - Regex pattern
///
/// # Example
///
/// ```ignore
/// #[derive(Validate)]
/// struct CreateUser {
///     #[validate(length(min = 1, max = 50))]
///     name: String,
///     #[validate(email)]
///     email: String,
/// }
/// ```
#[proc_macro_derive(Validate, attributes(validate))]
pub fn derive_validate(input: TokenStream) -> TokenStream {
    expand_input(input, validate::derive_validate_impl)
}

/// Derive JSON Schema for OpenAPI.
///
/// # Example
///
/// ```ignore
/// #[derive(JsonSchema)]
/// struct Item {
///     id: i64,
///     name: String,
///     #[schema(nullable)]
///     description: Option<String>,
/// }
/// ```
#[proc_macro_derive(JsonSchema, attributes(schema, serde, validate))]
pub fn derive_json_schema(input: TokenStream) -> TokenStream {
    expand_input(input, openapi::derive_json_schema_impl)
}

/// Derive response model alias metadata for FastAPI-compatible `by_alias` handling.
///
/// This emits an implementation of `fastapi_core::ResponseModelAliases` using
/// `#[serde(rename = ...)]` and `#[serde(rename_all = ...)]` attributes.
/// Directional names use the serialization side, and fields skipped during
/// serialization contribute no aliases. Flattened fields and converted or
/// transparent output need an explicit mapping instead of this derive.
/// This also implements `ResponseModelType` to identify the root object for
/// route-level default comparison, including collection aliases.
#[proc_macro_derive(ResponseModelAliases, attributes(serde))]
pub fn derive_response_model_aliases(input: TokenStream) -> TokenStream {
    expand_input(input, response_model::derive_response_model_aliases_impl)
}
