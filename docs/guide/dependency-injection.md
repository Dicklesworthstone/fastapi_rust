# Dependency Injection

> **Status (as of 2026-02-10)**: Type-based dependency injection is implemented via `Depends<T>` where `T: FromDependency`. Overrides, caching, and scopes are supported.

## Concept

Dependency injection (DI) provides reusable components to handlers without tight coupling.

## Dependency Overrides

Override dependencies for testing:

```rust
// Database implements FromDependency and has an in-memory test configuration.
let app = App::builder().route_entry(list_users_route()).build();
app.override_dependency_value(Database::in_memory());
```

## Depends<T>

Dependencies are resolved from types, not functions. Implement `FromDependency` for any type you want to inject.

```rust
use fastapi::prelude::*;

#[derive(Clone)]
struct Database;

impl FromDependency for Database {
    type Error = HttpError;

    async fn from_dependency(_ctx: &RequestContext, _req: &mut Request) -> Result<Self, HttpError> {
        // Construct once per request by default and cache.
        Ok(Database)
    }
}

#[get("/profile")]
async fn profile(_cx: &Cx, db: Depends<Database>) -> StatusCode {
    let _db: &Database = &db;
    StatusCode::OK
}
```

### Functions that return the same type

Use `provider = Name` to give a function its own injectable type. This works
with library types and primitives, and lets several functions return the same
type. Each named provider has its own cache entry and override.

```rust
use fastapi_rust::prelude::*;
use std::convert::Infallible;

#[depends(provider = Primary)]
fn primary() -> Result<String, Infallible> {
    Ok("primary".to_owned())
}

#[depends(provider = Replica)]
fn replica() -> Result<String, Infallible> {
    Ok("replica".to_owned())
}

#[get("/destinations")]
async fn destinations(primary: Depends<Primary>, replica: Depends<Replica>) -> Json<[String; 2]> {
    Json([primary.into_inner().0, replica.into_inner().0])
}
```

The generated tuple struct has the function's visibility and dereferences to its
value. A direct call to `primary()` still returns `Result<String, Infallible>`.
An application can replace only the primary with
`app.override_dependency_value(Primary("test".to_owned()))`.

### Result aliases and generic providers

Named fallible providers can return a Rust type alias or a renamed import of
`std::result::Result`. The compiler determines the success and error types;
the macro does not depend on the name used to spell the result. This preserves
the provider's exact error type, extractor error conversions, and exception
handler dispatch.

Generic functions require a named provider. Its type parameters and const
parameters remain part of the provider identity even when the returned value
does not mention them:

```rust
use fastapi_rust::prelude::*;

type ProviderReply<T> = Result<T, HttpError>;

trait Backend: Send + Sync + 'static {
    const PORT: u16;
}

#[depends(provider = BackendPort)]
fn backend_port<T: Backend>() -> ProviderReply<u16> {
    Ok(T::PORT)
}
```

A handler can request `Depends<BackendPort<ProductionBackend>>`. Different
concrete backend types have independent cache entries and overrides, although
both providers contain a `u16`. Use
`BackendPort::<ProductionBackend>::from_value(9000)` to construct an override.
The generated value stays accessible as `.0` and through `Deref`. The generic
marker has no runtime storage cost and does not require configuration types
themselves to be cloned.

Cleanup providers also support aliases for both the outer result and its
`(Value, CleanupFn)` success pair. Their cleanup callback and resource lifetime
follow the same `DependsCleanup` rules as a directly written result type.
Use `provider = Name` for either kind of alias. Rust's orphan rules require a
concrete local type when implementing an external dependency trait; an unnamed
provider therefore retains the explicit `Result<Value, Error>` form (and an
explicit success tuple for cleanup). A diagnostic explains when a named
provider is required. Ordinary nongeneric declarations keep working.

### Infallible provider functions

Use `infallible` for a function that returns its value directly:

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::QueryExtractError;

#[depends(provider = Greeting, infallible, error = QueryExtractError)]
fn greeting(#[query] name: String) -> String {
    format!("Hello, {name}")
}
```

Direct Rust calls to `greeting` return a `String`. Resolving `Depends<Greeting>`
first extracts the query argument and can still return `QueryExtractError`.
The declared `error` type controls that extraction failure and its HTTP/OpenAPI
contract. Omitting `error` uses `std::convert::Infallible`, which suits providers
with no fallible inputs. Every input's error must convert to the declared error,
just as with a fallible provider. `error = Type` is only valid with `infallible`;
a fallible function retains the error in its own result type.

The `infallible` option is explicit even when the value happens to be a `Result`.
That lets a provider intentionally inject a result as data without confusing
it with a dependency-resolution failure. It also supports unit-returning
functions and infallible cleanup providers returning their resource/callback
pair directly.

### Request parameters consumed by providers

A function provider can take ordinary values using the same named argument
attributes as a route. For example, `#[query(alias = "tag")] tags: Vec<String>`
collects repeated query values, `#[header] x_team: Option<String>` reads
`x-team`, and `#[cookie] region: String` requires a cookie. Both synchronous
and asynchronous providers keep their normal Rust function signatures. The
provider's error type must accept errors from each underlying extractor.

A function provider that accepts `Query<T>`, `QueryParam<T, N>`,
`NamedHeader<T, N>`, `HeaderValues<T, N>`, or `Cookie<T, N>` contributes its
parameters to each operation that uses it. The framework follows nested
`Depends`, `DependsCleanup`, and `Security` providers, including application
and router dependencies. It uses the declared input schema and marker's wire
name. An optional parameter remains optional unless another consumer requires
the same input. Repeated consumers of one parameter share one OpenAPI entry.

Models implementing `JsonSchema` expose their input contracts. Custom
extractors and provider code reading raw request data can supply
`register_dependency_inputs` explicitly. Runtime overrides retain the
registered provider's published contract.

### Named body arguments in providers

Function providers also accept `#[body]` and `#[form]` arguments. A single JSON
argument reads the whole document. Use `#[body(embed)]` to select a property
with the parameter's name, or `#[body(alias = "wire-name")]` to select another
property. Multiple JSON arguments in one provider use the same object envelope
as multiple JSON arguments in a route, including explicit `Json<T>` extractors,
type aliases, renamed imports, and optional or validated wrappers. For example,
`type Payload<T> = Json<T>` used for two provider arguments selects their named
properties rather than deserializing the whole document into each argument.
The envelope belongs to that provider's declaration; adding a dependency does
not implicitly wrap another consumer's whole-body input.

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::FormExtractError;

#[depends(provider = SearchOptions)]
async fn search_options(
    #[form(alias = "tag")] tags: Vec<String>,
    #[form] page: Option<u32>,
) -> Result<(Vec<String>, Option<u32>), FormExtractError> {
    Ok((tags, page))
}

#[post("/search")]
async fn search(options: Depends<SearchOptions>) -> Json<(Vec<String>, Option<u32>)> {
    Json(options.into_inner().0)
}
```

This accepts URL-encoded values such as `tag=rust&tag=web&page=2`. Form aliases,
repeated fields, optional presence, and decoding match named route fields.
`#[body(validate)] value: Model` validates a model after deserialization, with
errors located under its body field when embedded. Optional JSON fields accept
absence or `null`; an object containing only optional fields remains an object,
so a top-level JSON `null` is not an empty envelope. Optional form fields accept
absence and still reject malformed supplied values.

The original provider function keeps its ordinary Rust signature. Generated
resolution uses the declared `Result` error type and its normal `From`
conversions. Named JSON envelopes prefer `From<JsonExtractError>` for document
read failures and `From<ValidationErrors>` for field failures when those
conversions exist. Otherwise they use the provider's conversion from the
concrete extractor error. `JsonExtractError::Validation` retains a named field's
structured errors, and `Valid` preserves the distinction between an inner
extraction failure and a model validation failure. A single whole-body JSON
value keeps its usual extractor error type, and named form fields produce
`FormExtractError`. Query-only and custom-extractor providers do not gain JSON
error conversion requirements.
Conversions and exact exception handlers retain control of the response.
Automatic 422 metadata is inferred only when the actual error type is preserved;
declare a converted error's response contract explicitly.

Named provider fields contribute their own object constraints to OpenAPI, so
their aliases, required fields, optional nulls, and model definitions compose
with nested providers and handler inputs. Repeated consumers may require the
same property without overwriting each other's schema. Models without a
`JsonSchema` implementation remain usable; their property names and requiredness
are documented with an unconstrained value schema. Named `#[file]`
arguments remain a route feature; providers can consume `MultipartForm`.

### JSON and form bodies shared with handlers

`Json<T>` and URL-encoded `Form<T>` providers can read the same body as other
providers and the route handler. The framework buffers a successful body read
once, then deserializes each consumer's own type from those original bytes. This
also works through nested dependencies, application/router guards, cleanup
providers, and `NoCache` resolutions. `NoCache` still runs the provider again;
it does not reread the transport stream.

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::JsonExtractError;

#[derive(Deserialize, JsonSchema)]
struct TenantInput {
    tenant: String,
}

#[derive(Deserialize, JsonSchema)]
struct CreateInput {
    name: String,
}

#[depends(provider = Tenant)]
fn tenant(input: Json<TenantInput>) -> Result<String, JsonExtractError> {
    Ok(input.0.tenant)
}

#[post("/items")]
async fn create(tenant: Depends<Tenant>, input: Json<CreateInput>) -> Json<String> {
    Json(format!("{}:{}", tenant.into_inner().0, input.0.name))
}
```

This route accepts `{"tenant":"team-a","name":"item"}`. Each whole-body
consumer sees that same document; adding a provider does not wrap the document
in another object. Named handler body fields keep their existing embedding
rules. A whole-body dependency used with those fields sees their complete outer
object. Explicit named provider fields select properties from that same outer
object according to the provider's own declaration.

When the provider's model implements `JsonSchema`, its body contract appears in
OpenAPI even if the handler has no body argument. Contracts for the same media
type combine with `allOf`, so every consumer's constraints are retained. A body
is required if any consumer requires it. Identical repeated contracts are
deduplicated, and incompatible fixed media types are rejected when constructing
the document. Custom providers can declare contracts through
`register_dependency_inputs`.

Generated optional JSON inputs document both an absent body and JSON `null`.
For manual metadata, `RouteEntry::request_schema::<T>(false)` makes the body
optional while preserving the values accepted by `T`; use a nullable model
such as `Option<T>` when the manually declared contract also accepts `null`.

Default validation-response metadata follows error types through the dependency
graph and honors exact custom exception handlers. If a provider converts an
extractor's error into a different error type, declare the resulting response
contract explicitly; the framework does not assume that conversion still
returns a validation response. A shared provider reached through another path
keeps that path's error contract.

Reusing bytes still checks the current extractor limit, request limit,
Content-Type, cancellation, and deadline. Optional consumers preserve genuine
absence; malformed input and interrupted reads do not become `None`. Explicit
`Request::set_body` and `Request::take_body` invalidate the shared buffered data.
Completed `MultipartForm` parsing is also shared across providers and handlers,
with each reader's current multipart policy checked before reuse. Raw streams
and `MultipartStream` retain single-consumer ownership; a progressive upload is
not converted into a buffered form. Raw multipart provider inputs contribute
their media type and requiredness to OpenAPI, while named route uploads add the
individual file contracts.

### Scopes and Caching

Dependency caching and resource lifetime are independent. By default, a provider
resolves once per request. `NoCache` acquires a fresh value on each resolution
without changing when its resources are released:

```rust
use fastapi::prelude::*;

#[derive(Clone)]
struct CounterDep;

impl FromDependency for CounterDep {
    type Error = HttpError;
    async fn from_dependency(_ctx: &RequestContext, _req: &mut Request) -> Result<Self, HttpError> {
        Ok(CounterDep)
    }
}

async fn handler(_cx: &Cx, _dep: Depends<CounterDep, NoCache>) -> StatusCode {
    StatusCode::OK
}
```


## Application and router dependencies

Use `App::builder().dependency(...)` for authentication, tenant selection, or
shared setup that every registered endpoint requires. For a `CurrentUser` type
implementing `FromDependency`, the same provider can protect every route and
provide the resolved user to handlers that request `Depends<CurrentUser>`:

```rust
let app = App::builder()
    .dependency(RouterDependency::from_extractor::<Depends<CurrentUser>>())
    .route_entry(list_users_route())
    .include_router(admin_router)
    .build();
```

`RouterDependency::from_extractor::<T>()` runs any `FromRequest` extractor and
discards its returned value. `Depends<T>`, `DependsCleanup<T>`, and
`Security<T, Scopes>` retain their ordinary caching, overrides, required scopes,
and cleanup behavior. The dependency and handler share one request context, so
a cached provider used by both resolves once. Typed failures use the application's
exception handler for the exact rejection type, just as handler extractors do.
The constructor also carries the extractor's authentication requirements and
default validation-response metadata into every affected OpenAPI operation.
Generated function providers also carry their declared query/header/cookie and
schema-capable JSON/form inputs through nested providers. The framework does
not inspect arbitrary provider function bodies. JSON and URL-encoded form
extractors share completed buffered input as described above; other body
consumers retain their ordinary ownership rules.

The same `RouterDependency` values work with `APIRouter::dependency` and
`IncludeConfig::dependency`. Custom asynchronous guards can use
`RouterDependency::new_boxed` to borrow the request across awaits and return
`Err(Response)` to reject a request. Custom callbacks have no inferred schema.

Execution order is middleware `before`, application dependencies, inclusion/router
dependencies, route dependencies, handler extraction and execution, then middleware
`after`. A dependency rejection skips later dependencies and the handler while
still running the applicable middleware `after` hooks and request finalization.
Global dependencies apply regardless of where `.dependency(...)` appears in the
builder chain. `.dependencies(vec![...])` replaces the current global list;
`.dependency(...)` appends one guard.

Explicit routes, including routes hidden from OpenAPI and static-file routes, run
global dependencies. WebSocket routes run them during handshake admission before
the 101 response; accepted sessions reuse their context without repeating the
guards. Resources retain their configured lifetimes through session execution.
Generated OpenAPI, Swagger UI, ReDoc, and OAuth2 redirect endpoints remain public.
Routing responses such as 404, 405, slash redirects, and automatic OPTIONS do not
run dependencies. Use middleware when those endpoints also need protection;
explicit HEAD and OPTIONS routes and GET handlers selected for HEAD still run
their dependencies.

## Dependencies with teardown

A function provider can return a resource together with its asynchronous release
callback. Add `cleanup` to the attribute and extract the resource with
`DependsCleanup`. For example, a provider that opens a file can return the file
and a callback that releases its associated lease. Return `Option<CleanupFn>`
when only some acquisitions need teardown.

```rust
#[depends(cleanup, provider = FileLease)]
async fn file_lease(pool: Depends<LeasePool>) -> Result<(Lease, CleanupFn), HttpError> {
    let lease = pool.acquire().await?;
    let release = lease.clone();
    Ok((lease, Box::new(move || Box::pin(async move { release.close().await }))))
}
```

`DependsCleanup<FileLease>` shares an acquisition within the request and
releases it after the response and background work. A handler can instead use
`DependsCleanup<FileLease, FunctionScope>` to release it before the response
body is consumed. A test can use `DependencyOverrides::insert_with_cleanup`
to replace acquisition and teardown together.

Implement `FromDependencyWithCleanup` and extract `DependsCleanup<T>` when a
dependency acquires a resource that must be released. Return the value and an
optional `CleanupFn` from `setup`. These types are exported by
`fastapi_rust::prelude::*`.

To replace a `DependsCleanup<Database>` provider in a test, register its
replacement on the application before making the request. The replacement can
provide its own teardown or return `None` for an in-memory fixture.

```rust
app.dependency_overrides()
    .insert_with_cleanup::<Database, _, _>(|_, _| async {
        Ok((Database::in_memory(), None))
    });
```

Plain and cleanup providers for the same Rust type have separate cache entries
and overrides. Replacing or clearing an override affects subsequent resolution.
Resources already acquired keep their registered teardown callbacks.

`DependsCleanup<T>` keeps its resources until the response and background work
finish. Use `FunctionScope` for resources needed only to prepare the response:

```rust
async fn prepare_report(
    database: DependsCleanup<Database, FunctionScope>,
) -> Result<Json<Report>, HttpError> {
    // Database teardown finishes before the returned response body is consumed.
    let report = database.load_report().await?;
    Ok(Json(report))
}
```

| Extractor configuration | Reuses an acquisition | Runs teardown |
|---|---|---|
| `DependsCleanup<T>` | Within the request | After response and background work |
| `DependsCleanup<T, NoCache>` | No | After response and background work |
| `DependsCleanup<T, FunctionScope>` | Within the handler lifetime | Before response consumption |
| `DependsCleanup<T, FunctionScope<NoCache>>` | No | Before response consumption |

Each lifetime has its own cache and LIFO cleanup stack. Repeated cached extraction
registers one callback; uncached extraction registers one per acquisition. A
function-scoped resource may use request-scoped resources. A request-scoped
resource cannot use a function-scoped resource, because its later teardown could
otherwise access a resource already released. This rule applies even when the
inner value is cached. Ordinary `FromDependency` providers have no implicit
teardown lifetime, so a cached value such as a user record can be prepared using a
function-scoped database connection. Cached providers retain their resolved
descendants' lifetime constraints, so a cache hit cannot hide a shorter-lived
resource from a later request-scoped parent. Values that used function-scoped
resources are also evicted when function teardown begins. Explicit `DependsConfig::SCOPE` and a
provider's `FromDependency::DEFAULT_SCOPE` can declare a lifetime when needed.

The HTTP/1.1 and HTTP/2 servers, `TestClient`, and `TestServer` perform finalization.
Function cleanup runs after middleware and the handler, before consuming the
response. It also runs after handler errors and later extractor failures. Request
cleanup follows response consumption and background tasks. WebSocket function
cleanup runs when the session handler completes; the session owner then finalizes
the request resources.
HTTP response-write errors still attempt cleanup and preserve the write error;
background tasks run only after a successful write. HTTP/1.1 handler timeouts retain
and finalize callbacks that were registered before the handler was abandoned.

`TestClient` and `TestServer` collect finite streams before releasing dependencies.
Their synchronous calls wait for stream completion; use a live async client for
infinite streams. If you call `App::handle` directly, consume the response, take and
execute background tasks with `App::take_background_tasks`, then await
`ctx.run_request_cleanups()` yourself. `App::handle` already runs function teardown.
If you cancel a direct dispatch future, call `ctx.run_request_cleanups()` after
dropping its response and pending work to finish both lifetimes.

Cleanup callback creation, polling, and future-destructor panics are caught so
remaining callbacks are attempted. Cancelling a cleanup drain retains its current
future and unstarted callbacks in LIFO order. A later drain resumes that future
without invoking its callback again or repeating completed callbacks.

The transport's handler deadline includes function teardown. A stalled teardown
replaces the prepared success response with 504 at that deadline; retained cleanup
is resumed by request finalization. Peer cancellation similarly discards success
work before finalization. Forced shutdown keeps its separate bounded cleanup
budget. The low-level `run_function_cleanups` and `run_request_cleanups` helpers do
not impose a timeout themselves, so custom owners choose their cleanup budget.
After a custom owner's final budget expires, first drop its finalization future,
then call `ctx.discard_cleanups()`. This drops each remaining callback with panic
isolation and breaks callbacks that retain a clone of the context. Dropping the
outer context alone cannot break such reference cycles. Discarding releases owned
values without completing asynchronous callbacks. Setup interrupted before
registering a callback is also not covered.

## Next Steps

- [Configuration](configuration.md) - Configure application state
- [Testing](testing.md) - Use overrides in tests
