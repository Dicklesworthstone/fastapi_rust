# Routing

Routing connects URL paths to handler functions. This chapter covers how to define routes and organize your API structure.

## Basic Routing

Register routes using the fluent builder API:

```rust
use fastapi::core::{App, Request, RequestContext, Response, ResponseBody};

fn index(_ctx: &RequestContext, _req: &mut Request) -> std::future::Ready<Response> {
    std::future::ready(Response::ok().body(ResponseBody::Bytes(b"Home".to_vec())))
}

fn about(_ctx: &RequestContext, _req: &mut Request) -> std::future::Ready<Response> {
    std::future::ready(Response::ok().body(ResponseBody::Bytes(b"About".to_vec())))
}

let app = App::builder()
    .get("/", index)
    .get("/about", about)
    .build();
```

## Explicit Typed Route Collections

Route attributes generate a `<handler>_route()` factory. `routes!` collects the
factories you name into a typed array, preserving declaration order and each
handler's extraction, validation and OpenAPI metadata:

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::OpenApiConfig;

#[get("/{id}")]
async fn read_item(Path(id): Path<u64>) -> Json<u64> {
    Json(id)
}

#[post("/")]
async fn create_item(Json(id): Json<u64>) -> Json<u64> {
    Json(id)
}

fn application() -> Result<App, AppBuildError> {
    let items = APIRouter::new()
        .prefix("/items")
        .routes(routes![read_item, create_item]);
    App::builder()
        .include_router(APIRouter::new().prefix("/api").include_router(items))
        .openapi(OpenApiConfig::new())
        .require_routes()
        .try_build()
}
```

Qualified paths work too: `routes![users::list, users::create]`. Each application
owns exactly the entries passed to its builder; compiling a handler does not
register it in any application. Registration uses ordinary safe Rust values on
every target, including builds with link-time optimization, and works in crates
that use `#![forbid(unsafe_code)]`. An array or vector of `RouteEntry` values may
also be passed directly to `.routes(...)`.

Nested router prefixes, shared dependencies and middleware apply normally. The
final entries drive both request dispatch and the generated OpenAPI document;
`app.routes()` exposes their deterministic registration order. Static routes
retain priority over path parameters, and HEAD fallback, OPTIONS handling and
405 responses retain the ordinary router behavior.

Use `try_build()` to report invalid or ambiguous route definitions before
accepting requests. `require_routes()` also rejects an empty application route
inventory, including an application that only serves generated documentation.
Empty collections are otherwise allowed, so optional route groups can be assembled
conditionally. `build()` performs the same validation and panics on failure.

Building an application creates neither a listener nor a runtime. An existing
HTTP service can call `app.handle(&request_context, &mut request).await`, or use
the application's `Handler` implementation. Construct `RequestContext` from the
caller's `asupersync::Cx`; the selected handler and middleware use that context.
The caller continues to own transport admission, request lifetime and shutdown.

## HTTP Methods

fastapi_rust supports all standard HTTP methods:

```rust
let app = App::builder()
    .get("/items", list_items)       // Read collection
    .post("/items", create_item)     // Create new item
    .put("/items", replace_items)    // Replace collection
    .delete("/items", delete_items)  // Delete collection
    .patch("/items", update_items)   // Partial update
    .build();
```

### Method Semantics

| Method | Typical Use |
|--------|-------------|
| GET | Retrieve data (idempotent, safe) |
| POST | Create new resource |
| PUT | Replace resource entirely |
| PATCH | Partial resource update |
| DELETE | Remove resource |

## Trailing Slashes

`AppConfig::trailing_slash_mode` controls the real application router, including
WebSocket handshake routing. The default is `Strict`:

| Mode | Behavior after no exact path matches |
|------|--------------------------------------|
| `Strict` | Return 404; `/items` and `/items/` are distinct routes. |
| `Redirect` | Redirect `/items/` to a registered `/items` with 308. |
| `RedirectWithSlash` | Redirect `/items` to a registered `/items/` with 308. |
| `MatchBoth` | Dispatch either form to the registered route without a redirect. |

```rust
use fastapi::core::{App, AppConfig, Request, RequestContext, Response};
use fastapi::core::routing::TrailingSlashMode;

fn items(_: &RequestContext, _: &mut Request) -> std::future::Ready<Response> {
    std::future::ready(Response::ok().body_text("items"))
}

let app = App::builder()
    .config(AppConfig::new().trailing_slash_mode(TrailingSlashMode::RedirectWithSlash))
    .get("/items/", items)
    .build();
```

An exact path always wins, including an exact path's 405 response and automatic
OPTIONS handling. For example, if GET `/items` and POST `/items/` are both
registered, POST `/items` returns 405 instead of redirecting to the other route.
HEAD keeps its normal explicit-HEAD or GET fallback behavior. A nonexistent
route or invalid typed parameter such as `/items/not-an-integer/` does not
redirect to `/items/{id:int}`.

Redirects run through application middleware and retain the request method via
308. Their `Location` contains the configured `root_path` and original query
string, with path characters encoded safely. Host and forwarding headers do not
choose the redirect destination. Paths containing dot segments are not redirected
because URL normalization could change their destination. The root `/` never
self-redirects. Catch-all parameters retain their complete remaining path,
including repeated and trailing slashes.

`MatchBoth` leaves the original request path and raw target intact. Extracted
parameters still come from the selected route, and OpenAPI and reverse URL
generation retain that route's declared canonical path. For included routers,
`APIRouter::with_prefix("/users").get("", handler)` declares `/users`, while
`.get("/", handler)` declares `/users/`.

Earlier versions discarded terminal slashes inside the trie even when `Strict`
was configured. Strict matching is now enforced, and both forms can be registered
independently. Select `MatchBoth` when an existing application needs to continue
accepting both forms. Repeated terminal slashes are distinct path segments rather
than aliases for one slash.

## Handler Functions

Handlers are functions that process requests and return responses:

```rust
use fastapi::core::{Request, RequestContext, Response, ResponseBody};

// Sync handler (returns Ready future)
fn sync_handler(
    _ctx: &RequestContext,
    _req: &mut Request
) -> std::future::Ready<Response> {
    std::future::ready(
        Response::ok().body(ResponseBody::Bytes(b"Hello".to_vec()))
    )
}
```

### Handler Parameters

| Parameter | Type | Purpose |
|-----------|------|---------|
| `ctx` | `&RequestContext` | Request context with ID, timing, etc. |
| `req` | `&mut Request` | The HTTP request with headers, body, etc. |

### Return Type

Handlers must return a type that implements `Future<Output = Response>`. The simplest approach is `std::future::Ready<Response>`:

```rust
std::future::ready(Response::ok())
```

## Response Types

Create responses with the fluent builder:

```rust
// 200 OK
Response::ok()

// 200 OK with body
Response::ok().body(ResponseBody::Bytes(b"content".to_vec()))

// 404 Not Found
Response::with_status(StatusCode::NOT_FOUND)

// 500 Internal Server Error with body
Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
    .body(ResponseBody::Bytes(b"error".to_vec()))
```

## Route Organization with APIRouter

Group related routes using `APIRouter`:

```rust
use fastapi::core::{App, APIRouter, Request, RequestContext, Response};

// Create a router for user-related endpoints
let users_router = APIRouter::new()
    .prefix("/users")
    .get("", list_users)       // GET /users
    .post("", create_user);    // POST /users

// Create a router for item-related endpoints
let items_router = APIRouter::new()
    .prefix("/items")
    .get("", list_items)       // GET /items
    .post("", create_item);    // POST /items

// Include both routers in the app
let app = App::builder()
    .include_router(users_router)
    .include_router(items_router)
    .build();
```

### Router Configuration

Configure routers with metadata:

```rust
let api_router = APIRouter::new()
    .prefix("/api/v1")
    .tags(vec!["api".into()])
    .deprecated(false);
```

### Nested Routers

Compose routers by nesting:

```rust
let admin_users = APIRouter::new()
    .prefix("/users")
    .get("", admin_list_users);

let admin_router = APIRouter::new()
    .prefix("/admin")
    .include_router(admin_users);  // /admin/users

let app = App::builder()
    .include_router(admin_router)
    .build();
```

## Independent mounted applications

Use `AppBuilder::mount` when a group of endpoints needs its own application state,
authentication dependencies, middleware, exception handlers, and OpenAPI document:

```rust
use fastapi_rust::{App, AppConfig, DocsConfig};
use std::sync::Arc;

let service = Arc::new(
    App::builder()
        .get("/status", |_, _| async { "service ready" })
        .enable_docs(DocsConfig::default())
        .build(),
);

let app = App::builder()
    .config(AppConfig::new().root_path("/gateway"))
    .mount("/v1", Arc::clone(&service))
    .mount("/preview", Arc::clone(&service))
    .build();
```

A request routed to `/v1/status` reaches the child with `Request::path()` equal
to `/status` and `Request::root_path()` equal to `/gateway/v1`. Query strings,
the original encoded `raw_target()`, headers, request body ownership, user
extensions, and background tasks are preserved. Child path parameters and
application services replace the parent's only while the child runs. The parent
is restored before its middleware `after` hooks, including when child dispatch
is cancelled or panics.

Mounts can contain other mounts. Prefixes are literal decoded paths, matched at
segment boundaries: `/api` matches `/api/items`, but not `/apiary`. Public links
encode prefixes safely, so a prefix such as `/café 50%` uses
`/caf%C3%A9%2050%25` in URLs. Relative prefixes, parameter patterns, query or
fragment delimiters, backslashes, control characters, and dot segments are rejected.
Trailing slashes on a configured prefix are normalized; duplicate prefixes are
rejected. The exact prefix and the prefix followed by `/` both reach the child's
root route. A mount at `/` can serve paths not handled by the parent.

Explicit parent routes take precedence, including their 405 and automatic OPTIONS
responses. Otherwise the most specific matching mount owns the request. A child
404 stays within that child; it does not fall through to a broader mount. Each
child applies its own trailing-slash mode to the remaining path.

Parent middleware wraps child middleware. Parent application dependencies apply
to the parent's routes; child application dependencies apply to the child's
routes. Use parent middleware for policies that must cover every mounted app.
Children have independent dependency caches and overrides, even when a parent
middleware and child handler resolve the same Rust provider type. A child also
has its own `ResponseContext`: staged success metadata in one application cannot
override another application's typed result. The child's typed result is converted
once; middleware can modify the resulting concrete response in `after`.

The child's OpenAPI paths remain local, and its operations do not appear in the
parent document. In the example, child docs are available at `/v1/docs` and
`/preview/docs`, each referring to the corresponding OpenAPI endpoint and public
prefix. `Request::url_for` and slash redirects use that same composed prefix.
An explicit child `AppConfig::root_path` applies when it is served independently;
mounting replaces it with the parent's public prefix plus the mount paths.
Explicit OpenAPI servers are retained, and `root_path_in_servers` still controls
the implicit server entry. `service.openapi_spec()` and `service.url_for(...)`
continue to describe the standalone child, so reusing an `Arc<App>` at multiple
prefixes does not mutate it. Use `include_router` for one combined OpenAPI document.

Use `.mount_named("/v1", "stable", Arc::clone(&service))` to generate links
to child operations from the parent. For a child operation ID `get_item`,
`app.url_for("stable:get_item", &[("id", "42")], &[])` includes the parent's
public root and `/v1`. A parent handler can use the same name with
`req.url_for`. Names compose across nested mounts, such as `stable:admin:get_item`.
An operation ID declared in the current application takes precedence over a
mount-qualified name with the same spelling. Each mounted copy can have its
own namespace; inside the child its existing local operation IDs still work.

To generate a WebSocket URL, register a named `WebSocketRouteEntry`. A child
app can include this router and expose it through a named mount. For example,
`url_for("stable:events", &[("id", "42")], &[])` then builds the public path
to the session, including the router and mount prefixes.

```rust
use fastapi_rust::prelude::*;

let events = WebSocketRouteEntry::new("/events/{id:int}", |_, _, ws| async move {
    assert_eq!(ws.subprotocol(), Some("events.v1"));
    Ok(())
})
.name("events")
.require_subprotocols(["events.v1"]);
let router = APIRouter::with_prefix("/live").websocket_route_entry(events);
```

The outer transport owns request cancellation, deadlines, and protocol settings.
Mounting does not start a second server. When the transport supplies a deadline,
each child's `AppConfig::request_timeout_ms` can shorten the remaining budget;
it cannot extend the inherited deadline. A shorter child timeout bounds both HTTP
dispatch and WebSocket admission, returns 504, and discards background tasks
queued by the abandoned request. The child future is dropped before its resources
are finalized, and the parent's request view is restored for outer middleware.
Direct `App::handle` calls without a server deadline retain their normal behavior.
Established WebSocket sessions continue without the HTTP handshake deadline.
The effective request-body limit is the smallest of the context and every
application traversed; this also bounds direct reads of a streamed child body.
Function cleanup waits for the surrounding middleware, while request cleanup
waits for response consumption and background work. Cancellation retains cleanup
for the outer owner to finish. Its final `discard_cleanups()` propagates to nested
children, including callbacks that retain a clone of their own context.

WebSocket mounts use the same routing and middleware boundaries. The admitted
session retains the child's state, dependency context, local path, and public
root without rerunning admission dependencies. The handshake deadline is removed
for the session, and function-scoped resources acquired during the session are
released before background tasks and request cleanup.

Mounting does not automatically run a child's startup or shutdown hooks. Retain
the child `Arc<App>` and invoke its lifecycle hooks explicitly through your
application's lifecycle when needed; each app retains its existing once-only
hook behavior.

## Common Patterns

### RESTful Resource

```rust
let users = APIRouter::new()
    .prefix("/users")
    .get("", list_users)           // GET /users
    .post("", create_user);        // POST /users
    .get("/{id}", get_user)        // GET /users/{id}
    .put("/{id}", update_user)     // PUT /users/{id}
    .delete("/{id}", delete_user); // DELETE /users/{id}
```

### API Versioning

Use separate router prefixes when versions have separate handlers:

```rust
let v1 = APIRouter::new()
    .prefix("/api/v1")
    .get("/status", v1_status);

let v2 = APIRouter::new()
    .prefix("/api/v2")
    .get("/status", v2_status);

let app = App::builder()
    .include_router(v1)
    .include_router(v2)
    .build();
```

For a shared handler that selects behavior by version, install a validated
`VersionMiddleware` policy and extract `ApiVersion`:

```rust
use fastapi_rust::prelude::*;

#[get("/status")]
async fn status(version: ApiVersion) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "api_version": version.0 }))
}

let versions = VersionConfig::new()
    .strategy(VersionStrategy::Header)
    .version_header("X-API-Version")
    .current(2)
    .supported(&[1, 2])
    .deprecated(&[1]);

let app = App::builder()
    .middleware(VersionMiddleware::new(versions).expect("valid version policy"))
    .route_entry(status_route())
    .build();
```

`X-API-Version: 1` and `X-API-Version: v1` select version 1. An absent header
selects the configured current version. Empty, malformed, overflowing, or
repeated version fields return **400**; a well-formed unsupported version
returns **406** with `X-API-Supported-Versions`. The version header is a single
value, so even identical repeated occurrences are rejected. Installing an
invalid policy returns `VersionConfigError` before serving requests. Using the
extractor without middleware returns a typed server configuration error;
`Option<ApiVersion>` preserves that error and other rejections.

The middleware emits the selected numeric `X-API-Version` on responses and adds
the custom `X-API-Deprecation` migration warning for deprecated versions. Header
policies preserve existing `Vary` fields and add the selector header on success,
default selection, and rejection. Applications can register an exception
handler for `VersionError`; its response still receives the appropriate `Vary`.

**Accept negotiation.** Choose `VersionStrategy::AcceptHeader` and configure
`.accept_media_type_prefix("application/vnd.inventory")` to accept versioned
JSON types such as `application/vnd.inventory.v2+json`. The default family is
`application/vnd.api`. Supported explicit versions are ranked by their `q`
weights; ties prefer the current version, then the configured supported order.
Explicit positive version requests restrict selection to the versions named by
the client, so an unsupported version plus `*/*` cannot silently select current.
If there are no positive explicit version requests, `application/*` and `*/*`
can select a supported version. Exact exclusions such as
`application/vnd.inventory.v1+json;q=0` override wildcards, and conflicting
duplicate media ranges at the same parameter specificity use their lowest
weight. A matching UTF-8 charset constraint is more specific than a range
without parameters. Malformed quality values return 400; no acceptable
supported version returns 406.
Vendor media names use canonical decimal versions: `v01+json` returns 400,
instead of being served as the different media type `v1+json`. Numeric URL and
version-header selectors can still contain leading zeros.

Accept policy honors repeated fields, quoted parameter boundaries, and UTF-8
charset constraints. It never treats a version inside an unrelated vendor type
or parameter as the requested version. Additional media parameters must match
the offered JSON representation; unsupported parameters do not select it. An
absent Accept field uses current. The policy adds `Vary: Accept` and labels
`application/json` responses with the selected vendor JSON media type, preserving
their content type parameters. Handlers remain responsible for producing JSON;
the middleware does not transform other response formats. Runtime version
policies do not automatically add OpenAPI request parameters or vendor response
media types, so declare those in the API's documentation as needed.

**URL policy and mounts.** `VersionStrategy::UrlPrefix` reads the first segment
of the current application path, such as `/v1/status`; register that prefix in
the router. It does not rewrite paths, mount roots, encoded targets, or query
strings. For `/api/v1/status`, mount an application at `/api` and install its URL
policy there, where the child sees `/v1/status`. An ordinary unversioned path
uses current; malformed numeric-looking prefixes such as `/v1x` or `/v+1` return
400. A child policy supersedes the outer selected version and response metadata,
while both policies retain their cache dependencies in `Vary`.

## Pitfalls to Avoid

### Conflicting Routes

Routes with the same method and path will cause issues:

```rust
// Bad: conflicting routes
let app = App::builder()
    .get("/users", handler_a)
    .get("/users", handler_b)  // Which one runs?
    .build();
```

### Missing Leading Slash

Always include the leading slash:

```rust
// Good
.get("/users", handler)

// Bad - may not match
.get("users", handler)
```

## Current Limitations

Path parameters and converters are supported end-to-end:

- The router matches patterns like `/users/{id}` and validates converters like `{id:int}`.
- `App::handle()` stores matched parameters in request extensions.
- Handlers read them via the `Path<T>` extractor (single value, tuple, or struct).

These features are coming in a future release.

## Next Steps

- [Request Handling](request-handling.md) - Learn about processing request data
- [Middleware](middleware.md) - Add cross-cutting concerns to your routes
