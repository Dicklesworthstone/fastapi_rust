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
