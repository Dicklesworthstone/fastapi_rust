# OpenAPI Documentation

`App` serves an OpenAPI 3.1 document from registered route metadata. Route macros
connect JSON models and responses, named query/header/cookie fields, typed path
parameters, and built-in authentication metadata to this document. Full coverage of every extractor, serde representation
and security flow remains incomplete; see the parity matrix and Beads.

## Concept

OpenAPI (formerly Swagger) provides machine-readable API documentation that can generate interactive UIs.

## OpenAPI Types

The `fastapi-openapi` crate provides OpenAPI 3.1 types:

```rust
use fastapi_rust::openapi::OpenApiBuilder;

let spec = OpenApiBuilder::new("My API", "1.0.0")
    .description("A sample API")
    .server("https://api.example.com", Some("Production".into()))
    .build();
```

## Typed Headers and Cookies

`NamedHeader<T, N>` documents a scalar header, and `HeaderValues<T, N>` documents
an array whose items use `T`'s input schema. `Cookie<T, N>` documents a parameter
with `in: "cookie"`. Names come from the actual `HeaderName::NAME` or
`CookieName::NAME` marker, including qualified extractor types. `Option` wrappers
make the corresponding parameter optional while retaining validation errors for
invalid supplied input.

Repeated-header values correspond to separate field occurrences; commas within
one occurrence are not split. Clients must send the field occurrences expected
by the extractor. The generated parameter schema describes the resulting value
array. Routes using these extractors include the default 422 response unless
an exact custom exception handler overrides that rejection type.

Manually constructed routes can use `.header_schema::<T, N>(required)` or
`.cookie_schema::<T, N>(required)`; use `Vec<T>` for the array header schema.

## Typed Path Parameters

```rust
use fastapi_rust::prelude::*;

#[get("/users/{id}")]
async fn get_user(_cx: &Cx, id: Path<i64>) -> Json<i64> {
    Json(id.0)
}

let app = App::builder()
    .openapi(fastapi_rust::OpenApiConfig::new())
    .route_entry(get_user_route())
    .build();
```

The served `/openapi.json` describes `id` as a required integer with `int64`
format. For multiple placeholders, use one `Path<(String, i64)>` whose elements
follow route order, or a named model deriving both `Deserialize` and `JsonSchema`.
Named fields match deserialization names, including directional Serde renames and
raw Rust identifiers such as `r#type`. Separate scalar `Path` arguments are rejected.

Optional path extractors still describe required URL placeholders. Existing
`Option<Path<T>>` extraction returns `None` for malformed values; it does not
promise a 422 response. Optional named models omit JSON-null unions from path
parameter schemas because URL values are text.

Explicit `:int`, `:float` and `:uuid` converter schemas remain authoritative.
Handler-specific narrowing on those converters is not fully represented. Literal
tuples are supported; tuple aliases and arbitrary extractor metadata remain limits.
Manually created `RouteEntry` values can use `.path_schema::<T>(&["id"])` while
retaining parameter descriptions and examples from their router metadata.

## Return Type Aliases

Route macros resolve JSON success schemas through the concrete Rust return type,
including aliases of `Json<T>`, `ValidatedResponse<T>`, and nested `Result` wrappers:

```rust
use fastapi_rust::prelude::*;

type ApiResult<T> = Result<Json<T>, HttpError>;

#[derive(Serialize, JsonSchema)]
struct User {
    id: u64,
}

#[get("/users", status_code = 201)]
async fn users() -> ApiResult<Vec<User>> {
    Ok(Json(vec![User { id: 1 }]))
}
```

This documents a `201` JSON array using `User`'s serialization schema. Container
and nullable payloads retain their full shape. The JSON model must implement
`JsonSchema`, whether the handler spells the wrapper directly or uses an alias.
An explicit `response(201, Vec<User>, "Created users")` retains its description
and is checked against the actual successful payload, including through nested
`Result` aliases. Handler errors keep their normal status and exception handling.

Custom and non-JSON responders keep the metadata supplied by
`IntoResponse::openapi_success_response`. Opaque `impl IntoResponse` return types
still require explicit route metadata because the route factory cannot name
their concrete type.

## Exact Numeric Constraints

Derived `minimum`, `maximum`, `exclusiveMinimum`, and `exclusiveMaximum` values
preserve integer literals exactly, including `i128` and `u128` limits. The same
parsed bounds drive validation and schema generation, so clients do not receive
rounded limits for identifiers or counters above `2^53`. Float bounds retain
their declared source precision.

For manually constructed schemas, these `SchemaConstraints` fields are
`Option<serde_json::Number>`. Use `Some(42.into())` for ordinary integers,
`serde_json::Number::from_f64(value)` for finite floats, or parse an exact decimal
string for a full-width integer. Schema serialization and deserialization retain
those numeric values.

## Custom JSON Schema contracts

A manual `JsonSchema` implementation can return an imported JSON Schema object
without losing keywords that the typed schema builders do not represent:

```rust
use fastapi_rust::openapi::{JsonSchema, Schema};
use serde_json::json;

struct FlexiblePayload;

impl JsonSchema for FlexiblePayload {
    fn schema() -> Schema {
        serde_json::from_value(json!({
            "type": ["object", "null"],
            "properties": {"kind": {"const": "event"}},
            "required": ["kind"],
            "unevaluatedProperties": false,
            "description": "An event or an explicit null"
        })).expect("schema object")
    }
}
```

Deserialization preserves type unions, untyped schemas, annotations, arbitrary
enum/const values, conditional schemas, and constraints alongside `$ref`,
`oneOf`, or `anyOf`. Ordinary shapes still use the existing typed variants;
`Schema::Raw` retains objects that those variants cannot express losslessly.
Boolean schemas remain supported. This loader accepts objects and booleans;
it does not validate the JSON Schema meta-schema or turn documentation keywords
into runtime request validation.

When a standalone schema is included in OpenAPI, its root `$defs` are imported
into components and their local references are relocated. A reference to another
part of the original document keeps the entire root addressable. Nested `$defs`
retain their paths, and schemas with their own `$id` retain their resource scope.
External references and named anchors keep their original URIs. Automatic graph
composition requires an explicit `$id` on the owning resource root when that
resource declares `$anchor` or `$dynamicAnchor`; a missing identity causes a
descriptive construction-time error. This prevents independent contracts from
silently sharing anchor names after embedding. Conflicting `$defs` names from
anonymous documents are also rejected.

Reference traversal follows schema-bearing keywords, including conditionals,
dependent schemas, pattern properties and schema arrays. Objects inside
`examples`, `default`, `enum`, `const`, or unknown extension values are instance
data and remain untouched, even when they contain a property named `$ref`.

## Input and Output Schemas

Generated request bodies, forms, query fields, headers, cookies, and path parameters use
Serde's deserialization representation. Responses use its serialization
representation. A model can therefore describe both sides of an endpoint:

```rust
use fastapi_rust::prelude::*;

#[derive(Serialize, Deserialize, JsonSchema)]
struct User {
    #[serde(rename(serialize = "displayName", deserialize = "display_name"))]
    name: String,
    #[serde(skip_serializing)]
    password: String,
    #[serde(skip_deserializing)]
    id: u64,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nickname: Option<String>,
}
```

The input schema requires `display_name` and `password`. It omits `id`, which
Serde initializes while deserializing. The output schema requires `displayName`,
`id` and `labels` and omits `password`. The `nickname` property is optional in
both schemas because it may be absent on input and skipped on output.

Defaults and nullability are independent: a defaulted field or an ordinary
`Option<T>` can be absent from input, but is required in output when serialization
always writes it. `skip_serializing_if` permits output omission without inferring
the predicate's behavior. Directional `rename`, `rename_all`, `rename_all_fields`,
and field/variant skips also apply to supported enum representations.

Field aliases describe alternative input spellings for the same value:

```rust
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Profile {
    #[serde(rename = "displayName", alias = "name", alias = "legacy_name")]
    display_name: String,
    #[serde(default, alias = "enabled")]
    active: bool,
}
```

The input schema accepts exactly one of `displayName`, `name`, or `legacy_name`.
It accepts either `active` or `enabled`, or neither because that field has a
default. Supplying two spellings of the same field is invalid, even when their
values are equal or both are `null`, matching Serde's duplicate-field rejection.
Each spelling retains the field's complete type and validation constraints.
The output schema contains only `displayName` and `active`.

These rules apply to named structs, flattened fields, and named enum payloads.
The schema keeps the complete object property map and adds independent `allOf`
constraints for alias choices, so nested models, recursive references, form
bodies, and multipart file fields retain the same input contract. Independent
alias groups are composed without enumerating every combination of fields.
Conflicting spellings owned by different fields require an explicit schema
instead of an ambiguous generated contract.

Query models expose each accepted spelling as a separate OpenAPI parameter.
Each alternative is individually optional: OpenAPI's parameter list cannot
express the requirement to supply one of several distinct query parameters.
The runtime still enforces that requirement and rejects duplicate spellings.
JSON and form body schemas preserve the full choice constraint.

Internally and adjacently tagged enums support a final unit variant with
`#[serde(other)]`. The input schema accepts an unknown string discriminator
without weakening payload validation for known names or their input aliases.
The response schema describes the fallback variant's canonical serialized name.
Adjacent unit variants accept an absent or null content field on input and
omit the content field on output.

Named input components retain the model name. A different output schema uses
`<Model>-Output`; identical nonrecursive shapes can share their original
component. Recursive graphs have distinct input/output definition keys, including
concrete generic models, so both directions can coexist in one document. An
incompatible explicit component-name collision remains an error.

For standalone schemas, `JsonSchema::schema()` and `input_schema()` generate input
contracts. Use `output_schema()` for serialization, or select
`SchemaGenerator::json_schema_for::<T>(SchemaMode::Output)` explicitly. Manual
implementations that need direction-specific behavior can inspect
`generator.mode()` in `schema_with` and compose nested models through that same
generator. A legacy manual `schema()` continues to describe the explicitly
supplied shape in either direction.

Ordinary fields use the Rust type's `JsonSchema` implementation, including type
aliases and concrete generic arguments. An alias for `Option<T>` can be omitted
from input, as can a `Box<Option<T>>`. Both are required output properties unless
Serde conditionally skips them. Custom manual schemas for types that accept
an omitted field can declare `const ACCEPTS_MISSING: bool = true;` on their
`JsonSchema` implementation. A field-level Serde deserializer still requires the
field to be present unless it has a default.

Tuple structs and tuple variants use positional schemas. Input permits a shorter
array when Serde can default every missing position. An `Option<T>` position
without a default still consumes an element. Output always includes defaulted
positions unless a serialization attribute omits them. A single
`skip_serializing_if` position can be anywhere in the array. If it is in the
middle, the output schema describes both lengths and the shifted positions.

Some Serde compositions still require an explicit schema: multiple independently
conditional tuple positions, direction-dependent transparent-wrapper fields, optional flattened
objects, composition cycles that cannot reach a concrete object shape, and custom
codecs without a declared wire type.

## Custom Serde codecs

Use `#[schema(value_type = WireType)]` when a field's Serde codec changes its
JSON representation. Supply the complete type accepted and emitted by the codec,
including `Option` for a nullable wire value. The derive resolves this type
through the same schema generator used by request and response models.

```rust
#[derive(Serialize, Deserialize, JsonSchema)]
struct Product {
    #[serde(with = "decimal_string")]
    #[schema(value_type = String)]
    product_id: u64,
}
```

Here the application's `decimal_string` module reads and writes a decimal ID
as a JSON string. A custom codec for a whole model can place the same annotation
on the model. Validators run
on decoded Rust values. Describe wire constraints on the wire type itself, or
set an explicit `#[schema(format = "...")]` hint.

When a codec accepts one JSON type and emits another, declare each direction on
the same model or field. For example, a normalized ID can accept a decimal
string in a request and return a JSON integer in the response:

```rust
#[derive(Serialize, Deserialize, JsonSchema)]
struct NormalizedId {
    #[serde(deserialize_with = "read_decimal_string", serialize_with = "write_number")]
    #[schema(input_type = String, output_type = u32)]
    id: DatabaseId,
}
```

For whole models, the derive reads the wire types directly from Serde's
`from`, `try_from`, and `into` conversions. For example, `#[serde(from = "u32")]`
on a named struct describes integer input and retains its ordinary serialized
object schema. A fallible conversion can enforce further value restrictions in
Rust. An explicit schema type can describe these restrictions and takes
precedence for its direction.
`#[serde(with = "codec")]` applies to both directions and needs either
`value_type` or both directional types. An override always describes the entire
wire value, including its nullability. Serde defaults and omission rules still
determine whether an enclosing property is required.

Generic models normally require each type argument to implement `JsonSchema`.
When a codec hides a marker or domain type in both wire forms, place
`#[schema(bound = "")]` on the model to omit the derive's additional bounds.
For a model whose visible field has type `F::Value`, use
`#[schema(bound = "F::Value: fastapi_openapi::JsonSchema")]`. The model's
existing generic bounds and `where` predicates still apply. The Rust compiler
checks the declared predicates against the generated input and output schemas.

## Recursive Models

Derived schemas support tree models, recursive enums, mutually recursive types,
and concrete generic instantiations. Recursive fields can use `Box<T>`,
`Option<T>`, vectors, maps, arrays, and tuples.

```rust
use fastapi_rust::prelude::*;

#[derive(Serialize, Deserialize, JsonSchema)]
struct Tree {
    label: String,
    children: Vec<Tree>,
}

#[post("/trees")]
async fn echo_tree(tree: Json<Tree>) -> Json<Tree> {
    tree
}

let app = App::builder()
    .openapi(fastapi_rust::OpenApiConfig::new())
    .route_entry(echo_tree_route())
    .build();
```

A cycle introduces a reference instead of expanding the same type forever.
Standalone `JsonSchema::schema()` output includes the referenced definitions in
`$defs`. Route registration places them in OpenAPI `components.schemas`, so
served and exported documents use references that resolve in the enclosing
document. Ordinary nonrecursive nested models retain their inline schemas.

Generated recursive definition keys distinguish concrete Rust types, including
generic arguments, and their input/output mode. Named input roots retain their
model names; distinct response contracts use the output component described above.
Components sharing a name must have identical schemas; conflicting definitions
are rejected during route registration or document construction.

### Manual schema implementations

Custom implementations that compose other models should share the generator
with their nested types. This also preserves recursion across a custom wrapper.

```rust
use fastapi_rust::openapi::{JsonSchema, Schema, SchemaGenerator};

// Tree is the model defined above.
struct Forest(Vec<Tree>);

impl JsonSchema for Forest {
    fn schema() -> Schema {
        SchemaGenerator::json_schema::<Self>()
    }

    fn schema_with(generator: &SchemaGenerator) -> Schema {
        Schema::array(generator.subschema::<Tree>())
    }
}
```

Use the generator when combining recursive schemas; independently generated
standalone schemas contain references relative to their own document root.
Existing manual implementations remain supported, and the generator imports
their standalone definitions when they are used through route registration.
External references remain the implementation's responsibility.

A flattened enum with open object variants can share its containing object's
wire fields. An internally tagged enum keeps its discriminator and
variant-specific required fields. An untagged enum keeps its overlapping
alternatives. The document combines the outer properties and the enum with
`allOf`, retaining `oneOf` or `anyOf` for the enum. Catch-all maps or closed
object branches in that combination need an explicit schema.

Finite recursive flattened models and internally tagged recursive newtype
payloads are supported from either model root. For example, both `Node` and
`Links` below can generate standalone or route schemas:

```rust
#[derive(JsonSchema, Serialize, Deserialize)]
struct Node {
    id: u32,
    #[serde(flatten)]
    links: Links,
}

#[derive(JsonSchema, Serialize, Deserialize)]
struct Links {
    next: Option<Box<Node>>,
}
```

The generator expands the object being composed while retaining references for
its recursive properties. Internal enum tags are merged into the payload object,
including payloads with `deny_unknown_fields`, so the tag is allowed without
allowing unrelated properties. Input/output names, requiredness and concrete
generic definitions retain their separate contracts. Manual implementations can
use `generator.flattened_schema(parent, fields)` or
`generator.tagged_schema(payload, tag, variant)` within the shared graph.

Expansion that cycles through composition roots without reaching a concrete
object shape still receives a diagnostic. Duplicate flattened names, combining
flattening with `deny_unknown_fields`, and ambiguous multiple catch-all maps also
remain rejected. External references remain the manual implementation's
responsibility; the generator does not fetch their definitions. Directional Serde
codecs and arbitrary custom serialization require their declared wire types.

## Authentication Metadata

`BearerToken`, `BasicAuth`, `ApiKey`, `OAuth2PasswordBearer`,
`OAuth2AuthorizationCodeBearer`, and `OpenIdConnect` publish matching
`components.securitySchemes` and operation `security` requirements when used
in macro handlers. Qualified types and aliases work through
`FromRequest`. Default names are the extractor names. The default API key is
the `X-API-Key` header. Registering `ApiKeyConfig` in application state sets
the documented header, query parameter or cookie name and description.
Request-local overrides affect only that request. OAuth2 password metadata
defaults to `/token` with an empty scope map. Applications provide the token endpoint.

Multiple required extractors appear together in one requirement object (AND).
Optional-only extractors add an empty-object alternative for anonymous access.
An optional extractor cannot weaken a required extractor or an explicitly
declared route requirement. Optional extraction accepts genuine absence while
preserving typed rejections for malformed credentials and authorization failures.
Custom dependencies opt into missing-input handling with `FromDependency::is_missing`.

Manual router requirements are alternatives (OR), with their scopes preserved.
Register their definitions on the runtime route entry using
`.security_scheme(name, fastapi_rust::openapi::SecurityScheme)`. An explicit
definition overrides that entry's inferred definition of the same name; all
entries sharing a name must agree. `OpenApiBuilder::security_scheme` supports
standalone document construction. Identical definitions deduplicate; conflicting
definitions and unregistered requirement names fail during document construction.

Security declarations describe authentication; handlers still validate opaque
tokens, passwords and authorization scopes. Register `OAuth2PasswordBearerConfig`
in application state to document the token URL, refresh URL, scheme name,
description and available scopes. Each operation retains its own required scopes.
Dependency providers can explicitly forward credential metadata; arbitrary provider
bodies and middleware policies are not inferred.

### External Identity Providers

`OAuth2AuthorizationCodeBearer` extracts an access token from the Bearer
Authorization header with the same behavior as `OAuth2PasswordBearer`. Configure
the authorization-code flow using the provider's actual endpoints:

```rust,ignore
use fastapi_rust::{
    App, OAuth2AuthorizationCodeBearerConfig, OpenApiConfig, OpenIdConnectConfig,
};

let authorization_code = OAuth2AuthorizationCodeBearerConfig::new(
    "https://identity.example/authorize",
    "https://identity.example/token",
)
.with_scheme_name("Workforce")
.with_refresh_url("https://identity.example/refresh")
.with_scope("orders:read", "Read orders");

let discovery = OpenIdConnectConfig::new(
    "https://identity.example/.well-known/openid-configuration",
)
.with_scheme_name("CorporateIdentity");

let app = App::builder()
    .state(authorization_code)
    .state(discovery)
    .openapi(OpenApiConfig::new())
    // Register handlers using either credential extractor here.
    .build();
```

The authorization-code scheme documents `flows.authorizationCode`, including
the configured authorization URL, token URL, optional refresh URL, and available
scopes. The OpenID scheme documents `type: "openIdConnect"` and
`openIdConnectUrl`. Configuration is read from the final application state, so
it may be registered before or after the routes. Each configured extractor has
one application-wide scheme; register explicit route security definitions for
additional schemes as described above.

`OpenIdConnect` preserves the complete Authorization header, including the scheme,
through `.authorization()` and `.into_authorization()`. This follows FastAPI's
header-extraction contract: it does not require Bearer syntax. It rejects invalid
UTF-8, empty supplied headers, and headers exceeding 8 KiB. The new credential
types redact secrets in `Debug` output. Use `Option<OAuth2AuthorizationCodeBearer>`
or `Option<OpenIdConnect>` when a missing credential is allowed; their configuration
does not weaken a required handler parameter. Optional authorization-code
extraction also accepts a different authentication scheme as absent, while
OpenID extraction passes that scheme through to the application.

These types do not create authorization/token endpoints, exchange codes, fetch
discovery/JWKS documents, or validate signatures, issuers, audiences or grants.
Applications perform those checks in their authentication dependencies. Because
provider URLs cannot be inferred, enabling OpenAPI for either extractor without
its configuration fails during application construction with the required
`.state(Config::new(...))` call in the error. Credential extraction can still be
used independently when OpenAPI is disabled.

The standalone OpenAPI model supports all four OAuth2 flow definitions:
`OAuthAuthorizationCodeFlow`, `OAuthClientCredentialsFlow`, `OAuthImplicitFlow`,
and `OAuthPasswordFlow`. Set the corresponding optional fields on `OAuthFlows`
to describe several flows in one scheme; absent flows are omitted. Each typed
flow requires the URLs relevant to that flow and a scope map. Convenience
constructors on `SecurityScheme` provide `authorization_code`, `client_credentials`,
`implicit`, `password`, and `open_id_connect` metadata. A service-account or
authorization-code scheme no longer requires a password flow.

### Scoped Authentication Dependencies

Use `Security<User, RequiredScopes>` when an authentication dependency must know
which OAuth2 permissions the current operation requires. `User` implements
`FromDependency`; the scope marker implements `SecurityScopeConfig`:

```rust
use fastapi_rust::prelude::*;

struct ReadOrders;
impl SecurityScopeConfig for ReadOrders {
    const SCOPES: &'static [&'static str] = &["orders:read"];
}

#[get("/orders")]
async fn orders(user: Security<CurrentUser, ReadOrders>) -> Json<String> {
    Json(user.into_inner().subject)
}
```

Inside `CurrentUser::from_dependency`, extract `SecurityScopes` with
`SecurityScopes::from_request(ctx, req).await`, or borrow
`ctx.security_scopes()`. Its `scopes` field contains the combined required
scope names and `scope_str` joins them with spaces for an OAuth2 challenge.
These values are requirements from your application. They are never permissions
claimed by a client or permissions granted by a token.

The provider must validate credentials and enforce those requirements. The
following application excerpt assumes your `CurrentUser` model, `AuthError`
and `validate_access_token` function already exist. The validator returns
trusted granted scopes after checking the token; `AuthError` converts credential
extraction errors and authorization failures into your chosen responses.

```rust
impl FromDependency for CurrentUser {
    type Error = AuthError;

    fn security_metadata_with_state(
        state: &fastapi_rust::StateContainer,
    ) -> Option<fastapi_rust::openapi::SecurityMetadata> {
        OAuth2PasswordBearer::security_metadata_with_state(state)
    }

    async fn from_dependency(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Self, Self::Error> {
        let token = OAuth2PasswordBearer::from_request(ctx, req).await?;
        let user = validate_access_token(token.token()).await?;
        let required = ctx.security_scopes();

        if required.scopes.iter().any(|scope| !user.granted_scopes.contains(scope)) {
            return Err(AuthError::InsufficientScopes(required.scope_str.clone()));
        }
        Ok(user)
    }
}
```

Forwarding `security_metadata_with_state` preserves the configured token URL,
refresh URL, scheme name and available scope descriptions. If the scheme is named
`Accounts`, the served operation above includes:

```json
{ "security": [{ "Accounts": ["orders:read"] }] }
```

`OAuth2PasswordBearerConfig::with_scope` describes an available permission.
`SecurityScopeConfig::SCOPES` declares a required permission. The provider checks
the token's actual grants. None of these declarations creates a token endpoint or
supplies token validation.

When a provider calls `Security<OtherUser, AdditionalScopes>`, its nested
dependencies receive the outer requirements followed by the additional
requirements, with duplicates removed. Plain `Depends` and `DependsCleanup`
calls inherit the requirements too. The parent and sibling branches keep their
own scope sets even if a nested extraction fails, panics or is cancelled.
To document a nested security dependency, explicitly forward that wrapper's
`security_metadata_with_state` implementation from the parent provider.
For example, forwarding
`Security::<OtherUser, AdditionalScopes>::security_metadata_with_state(state)`
retains those nested requirements in the served operation. Provider bodies are
not inspected automatically.

Dependency caches distinguish the provider type, selected resource lifetime and
canonical set of required scopes. Reordering or repeating the same scope names
reuses a cached result. A successful check for `orders:read` cannot satisfy a later
`orders:admin` check through the cache. Overrides and nested cleanup providers use
the same scope partitions, and resource teardown retains its existing lifetime
and LIFO order. Select the normal dependency configuration as the third parameter,
for example `Security<CurrentUser, ReadOrders, NoCache>` or
`Security<CurrentUser, ReadOrders, FunctionScope<NoCache>>`.

`Option<Security<CurrentUser, ReadOrders>>` preserves the provider's typed errors.
Its `FromDependency::is_missing` hook defaults to `false`; override it only for a
missing credential rejection. Never classify invalid tokens or insufficient
permissions as missing. A provider can use the credential extractor's optional
path when supporting alternative authentication schemes, then map its absent
value to that missing-credential rejection. Optional routes retain an anonymous
OpenAPI alternative without weakening required authentication on other extractors.

Scope tokens follow [RFC 6749 section 3.3](https://www.rfc-editor.org/rfc/rfc6749#section-3.3):
nonempty printable ASCII excluding
space, double quote and backslash. An empty scope list is valid. Invalid token
declarations are configuration errors and panic during extraction or OpenAPI
generation. Required scope strings are added to OAuth2 and OpenID Connect metadata. Basic and API-key
metadata keep their existing requirements, while runtime scope propagation remains
available to providers implementing application-specific authorization.

## Missing / In Progress

OpenAPI generation coverage is currently incomplete for the full framework surface (all extractors, responses, and security flows). The concrete gap list lives under `bd-uz2s`.

```rust
#[derive(JsonSchema)]
struct User {
    id: i64,
    name: String,
    email: String,
}

// JSON Schema is derived from Rust types and can be registered in OpenAPI components.
```

### Areas Being Expanded

- Route-to-operation mapping from registered handlers (params, request bodies, responses)
- Request/response schema coverage and examples
- Automatic security metadata for arbitrary providers or middleware policies

## Documenting webhook events

Use `AppBuilder::webhook` to describe an HTTP request that a subscriber will
receive. Register one typed route entry per event and method. The event name
becomes the key in the OpenAPI 3.1 `webhooks` object. The route signature
describes the request body, credentials and expected response at the receiver.

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::OpenApiConfig;

#[derive(Deserialize, JsonSchema)]
struct InvoicePaid {
    invoice_id: String,
}

#[post("/subscriber", status_code = 202)]
async fn invoice_paid(_event: Json<InvoicePaid>) {}

let app = App::builder()
    .openapi(OpenApiConfig::new())
    .webhook("invoice.paid", invoice_paid_route())
    .build();
```

The served document and `app.openapi_builder()` include the same webhook
contract and shared component definitions. The subscriber chooses the actual
delivery URL. Registering the declaration neither installs an inbound
`/subscriber` endpoint nor sends a request.

## Current Workarounds

Manually define OpenAPI spec and serve it:

```rust
fn openapi_spec(_ctx: &RequestContext, _req: &mut Request) -> std::future::Ready<Response> {
    let spec = r#"{
        "openapi": "3.1.0",
        "info": { "title": "My API", "version": "1.0.0" },
        "paths": {
            "/": { "get": { "summary": "Home" } }
        }
    }"#;

    std::future::ready(
        Response::ok()
            .header("Content-Type", "application/json")
            .body(ResponseBody::Bytes(spec.as_bytes().to_vec()))
    )
}

let app = App::builder()
    .get("/openapi.json", openapi_spec)
    .build();
```

## Next Steps

- [Routing](routing.md) - Define API routes
- [Response Building](response-building.md) - Document response types
