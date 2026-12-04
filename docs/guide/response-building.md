# Response Building

Create HTTP responses with the fluent `Response` API.

## Basic Responses

### Status-Only Responses

```rust
use fastapi::core::{Response, StatusCode};

// 200 OK
Response::ok()

// Other status codes
Response::with_status(StatusCode::NOT_FOUND)
Response::with_status(StatusCode::CREATED)
Response::with_status(StatusCode::BAD_REQUEST)
Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
```

### Responses with Body

```rust
use fastapi::core::{Response, ResponseBody};

// Text body
Response::ok().body(ResponseBody::Bytes(b"Hello, World!".to_vec()))

// JSON body
Response::ok().body(ResponseBody::Bytes(
    b"{\"message\":\"success\"}".to_vec()
))
```

## Headers

Add headers to responses:

```rust
let response = Response::ok()
    .header("Content-Type", "application/json")
    .header("X-Custom-Header", "value")
    .body(ResponseBody::Bytes(data));
```

## Status Codes

Route macros accept a default `status_code` for typed handler values. The same
code is used in the generated OpenAPI response, including inferred JSON schemas:

```rust
use fastapi_rust::prelude::*;

#[derive(Serialize, Deserialize, JsonSchema)]
struct Item {
    name: String,
}

#[post("/items", status_code = 201)]
async fn create_item(Json(item): Json<Item>) -> Result<Json<Item>, HttpError> {
    Ok(Json(item))
}

#[delete("/items/{id}", status_code = 204)]
async fn delete_item(Path(_id): Path<u64>) {}
```

The default applies to successful `Json`, `ValidatedResponse`, text, HTML,
binary, unit and `NoContent` values. Extraction errors, `Result::Err`, response
validation or serialization failures, and custom exception-handler responses
retain their own status. Explicit `Response` values, redirects, and file
responses also retain their status, including conditional and range responses.
Custom value responders can opt into defaults through
`IntoResponse::into_response_with_status`.

Bodyless statuses such as 204, 205 and 304 suppress the converted body and its
OpenAPI content. `response(201, Item, "Created item")` can supply a description
and schema for the configured status; additional responses remain independent.
Codes must be final response statuses from 200 through 599. Without
`status_code`, each response type keeps its existing default.

Common status codes:

| Code | Constant | Meaning |
|------|----------|---------|
| 200 | `StatusCode::OK` | Success |
| 201 | `StatusCode::CREATED` | Resource created |
| 204 | `StatusCode::NO_CONTENT` | Success, no body |
| 400 | `StatusCode::BAD_REQUEST` | Invalid request |
| 401 | `StatusCode::UNAUTHORIZED` | Auth required |
| 403 | `StatusCode::FORBIDDEN` | Not allowed |
| 404 | `StatusCode::NOT_FOUND` | Resource not found |
| 405 | `StatusCode::METHOD_NOT_ALLOWED` | Wrong HTTP method |
| 500 | `StatusCode::INTERNAL_SERVER_ERROR` | Server error |

## Response metadata from dependencies and typed handlers

Inject `ResponseContext` to set status, headers, or cookies while returning a
typed value. Dependencies use `RequestContext::response()` to access the same
request-scoped handle; cloned and security-scoped contexts share its edits.

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::core::SetCookie;

#[post("/preferences", status_code = 201)]
async fn save_preferences(response: ResponseContext) -> Json<String> {
    response.set_header("x-preferences", b"saved".to_vec());
    response.set_cookie(SetCookie::new("theme", "dark").http_only(true));
    Json("saved".to_string())
}
```

`set_status` overrides the route's declared status and the value responder's
default. The final status is selected before body suppression, so a dependency
can replace a declared 204 with 201 and retain the successful JSON body. Response
middleware observes the resulting status and headers. Dynamic statuses do not
change the generated OpenAPI document; declare additional response statuses
explicitly when they are part of the endpoint contract.

Header edits run in order. `set_header` replaces all matching fields,
`append_header` adds another value, and `remove_header` removes matching fields,
including a value responder's defaults. Names are case-insensitive and use the
same validation and value sanitization as `Response::header`. `set_cookie`
appends a separate `Set-Cookie` field, while `delete_cookie` emits `Max-Age=0`.
Use a configured `SetCookie` with zero `max_age` when deletion needs a particular
path or domain.

Metadata applies once to a successful built-in value response, including
`Result::Ok` and `ValidatedResponse`. Explicit `Response`, redirect, file and
custom responder values keep their own metadata. Extraction errors, handler
errors, and output validation or serialization failures do not inherit staged
success metadata. Separate requests have independent handles. Make edits before
response conversion; later edits from retained handles, background work or
cleanup have no effect on the converted response.

## Convenience Methods

```rust
// Redirect
Response::redirect("/new-location")

// No content (204)
Response::no_content()
```

## Response Patterns

### JSON Response

```rust
fn json_handler(_ctx: &RequestContext, _req: &mut Request) -> std::future::Ready<Response> {
    let json = serde_json::json!({
        "status": "ok",
        "data": { "id": 1 }
    }).to_string();

    std::future::ready(
        Response::ok()
            .header("Content-Type", "application/json")
            .body(ResponseBody::Bytes(json.into_bytes()))
    )
}
```

### Error Response

```rust
fn error_response(status: StatusCode, message: &str) -> Response {
    let json = serde_json::json!({
        "error": message
    }).to_string();

    Response::with_status(status)
        .header("Content-Type", "application/json")
        .body(ResponseBody::Bytes(json.into_bytes()))
}

// Usage
error_response(StatusCode::NOT_FOUND, "User not found")
error_response(StatusCode::BAD_REQUEST, "Invalid input")
```

## Helpers

The core response type includes built-in helpers (examples):

- `Response::json(&value)` to create a JSON response (sets `Content-Type`)
- `ResponseFactory::*` helpers in testing/fixtures for common statuses

## Validated Models and Response Projection

`ValidatedResponse<T>` validates the complete model before serializing or filtering
it. Invalid data and invalid projection configurations become response validation
errors; filtering cannot conceal a failing validation rule.

Flat `include` and `exclude` selections apply to the root model or to each model
in a root collection. This also applies to the `include_fields` and
`exclude_fields` convenience helpers:

```rust
use fastapi_rust::{ResponseModelConfig, ValidatedResponse};

let response = ValidatedResponse::new(users).with_config(
    ResponseModelConfig::new()
        .exclude(["password", "internal_notes"].into_iter().map(String::from).collect()),
);
```

Use an explicit `ResponseFieldSelection` tree for nested objects and arrays:

```rust
use fastapi_rust::{ResponseFieldSelection as Selection, ResponseModelConfig, ValidatedResponse};

let response = ValidatedResponse::new(envelope).with_config(
    ResponseModelConfig::new()
        .include_selection(Selection::nested([
            ("users", Selection::all_items(Selection::fields(["id", "name", "profile"]))),
            ("next_cursor", Selection::All),
        ]))
        .exclude_selection(Selection::nested([
            ("users", Selection::all_items(Selection::nested([
                ("profile", Selection::fields(["private_note"])),
            ]))),
        ]))
        .exclude_none(true),
);
```

A `Fields` selection addresses an object, and an `Items` selection addresses an
array. `All` selects the complete value at that position. Flat include selections
and nested includes intersect; both kinds of exclusions apply. A selector aimed
at the wrong container type is an error, rather than a silently ignored filter.
Null optional values remain valid at either kind of position.

`Selection::items([(0, Selection::All), (-1, Selection::All)])` selects the first
and last array elements. Positive and negative indices use the original array
length, before inclusion or exclusion removes any elements. Out-of-bounds indices
select nothing. The public `Items { all, indices }` variant combines an
all-element selection with selections for particular indices; overlapping
selections are combined recursively. Excluding `All` at the document root
produces JSON null.

`exclude_none(true)` removes null **object fields** throughout the response. It
preserves null array elements and their positions, including inside nested arrays.

Alias, defaults, and set-fields metadata belong to the root model type. When the
root value is a collection, the same explicit metadata applies to each root
model; it is not reused for unrelated nested models. Root selections use
canonical names when alias metadata is present. Nested selections use serialized
JSON field names, including any Serde aliases. Supply a model's defaults with
`with_defaults_from::<Model>()`, including for a collection of that model.
Defaults are compared against whole original fields before nested projection,
and serialized default names are normalized with the same root alias metadata.
The single `with_set_fields(...)` set applies to every root model; per-item and
nested unset tracking require application-provided handling.

Configured `by_alias`, `exclude_defaults`, and `exclude_unset` options require
their corresponding metadata even when the response collection is empty.
The ordinary path without any projection or metadata returns the serialized
value unchanged.

Runtime projection does not change the route's declared OpenAPI model. Use a
dedicated public response type when a stable projected shape should also be
the documented contract.

## File Responses and Fallible Streams

`FileResponse` opens a regular file and streams bounded chunks instead of reading
the entire file into memory:

```rust
use fastapi_rust::{FileResponse, IntoResponse, Response, StreamConfig};

fn download() -> Response {
    FileResponse::new("exports/report.csv")
        .download_as("report.csv")
        .stream_config(StreamConfig::new().with_chunk_size(32 * 1024))
        .into_response()
}
```

The opened handle determines the representation length. Appended bytes do not
extend an in-progress response, and premature EOF is reported as a stream error.
`FileResponse::from_file(file, logical_path)` retains an already opened handle;
the logical path supplies only the content type and download filename. On Unix
and Windows, multiple downloads can take `File::try_clone()` handles to the same
open file. Each download reads its full or partial representation at explicit
offsets, even when another request is reading a different interval.

Opening the file and reading metadata are synchronous. Positioned body reads use
the serving asupersync runtime's blocking pool, with a synchronous fallback
outside a runtime or when that pool is disabled. No separate executor or runtime is created by the response.

Use `ResponseBody::stream` for an infallible stream of byte chunks, and
`ResponseBody::try_stream` for a stream of `Result<Vec<u8>, E>` where `E` converts
to `StreamError` (including `std::io::Error`). All response transports consume the
same fallible body contract:

- HTTP/1 closes an incomplete response without a final zero chunk or trailers.
- HTTP/2 resets a failed stream instead of sending a successful `END_STREAM`.
- Request dependency cleanup still runs after the body producer is dropped.
- Background tasks that depend on successful response delivery are discarded
  before dependency cleanup. Each discarded future's destructor is isolated so
  an unwinding panic does not prevent the remaining tasks or dependencies from
  being released.

An explicit `Content-Length` on a stream is a contract: early EOF, excess bytes,
and invalid or conflicting length declarations produce stream errors under the
same rules. The producer is still checked for EOF after the declared byte count
has arrived, so a late source error cannot become a successful transfer. Buffered
responses use their actual byte length, and repeated equal length declarations
are normalized to one decimal value. HTTP/1 still uses chunked framing for streams;
the declared representation length is validated before successful termination.

Empty chunks carry no bytes and do not end a response. A run of ready empty chunks
yields back to the executor, allowing cancellation, shutdown, and other requests
to progress.

HEAD and statuses that forbid a body discard the stream without polling it.
HEAD retains the selected representation length. HTTP transports and test
clients share these body-suppression rules.

`TestClient` collects finite streams before dependency cleanup. Use
`client.get("/download").try_send()` to inspect a body-production error;
`send()` fails the test on such an error after cleanup has run. These synchronous
helpers collect the body for assertions, so use a live async client to test
unbounded streams or client backpressure.

The canonical file stream and configuration live in `fastapi_core` and are also
re-exported by `fastapi_http::streaming`. Range parsing and validation are shared
through `fastapi_core::range` and `fastapi_http::range`.

## Mounting Static Files

Mount a directory through the ordinary application router:

```rust
use fastapi_rust::{App, StaticFiles, StaticFilesConfig};

let app = App::builder()
    .static_files(StaticFiles::with_config(
        StaticFilesConfig::new("./public")
            .prefix("/assets")
            .header("cache-control", "public, max-age=300"),
    ))
    .build();
```

GET `/assets/app.js` streams the file. HEAD returns its headers without reading
file contents. The mount uses normal middleware, HEAD fallback, automatic OPTIONS,
and request cleanup, and its routes are omitted from OpenAPI. Exact routes take
precedence over the mount catch-all; the router's existing duplicate and
parameter/wildcard conflict checks still apply.

HTTP/1, HTTP/2, and the test clients decode the routing path before selecting a
route, so an encoded filename cannot bypass an exact route in favor of the
static mount. `Request::from_target(method, target)` provides the same boundary
for custom request adapters: it decodes the path once, keeps the query encoded,
and preserves the original target. `Request::new` and `with_version` accept an
already decoded path; the static handler does not decode that path again.

Static responses support weak metadata ETags, Last-Modified, If-Match,
If-None-Match, If-Modified-Since, and If-Unmodified-Since, with entity-tag
preconditions taking precedence over date fallbacks. Matching cache conditions
return 304; failed preconditions return 412. The ETag describes metadata and does
not claim to be a content hash.

A satisfiable single normalized byte range returns 206 with Content-Range.
Suffix and open-ended ranges are supported; an unsatisfiable range returns 416.
Overlapping or adjacent ranges are merged. Disjoint ranges return a 206
`multipart/byteranges` response in requested order. Each part carries its own
Content-Range and file media type. The overall Content-Length includes the MIME
framing. Both route-returned files and static mounts stream the selected bytes
from the same opened file in bounded chunks. HEAD ignores Range. If-Range accepts a matching
Last-Modified string; weak ETags cannot satisfy its strong entity-tag comparison.
An unmatched or unusable If-Range falls back to a complete response.

`index.html` is the default directory index. Enable directory listings or a
custom error page explicitly with `StaticFilesConfig::directory_listing(true)`
and `not_found_page("404.html")`. Redirects and listing links preserve the
application root path. Filenames are escaped as HTML and encoded in URLs.

Requested files, indexes, error pages, and listing entries share one path policy:
decode the original request target once, reject traversal and invalid paths,
hide dot-prefixed components by default, and constrain resolved paths to the
canonical root. Symlinks are disabled by default; enabling them still requires
the target to remain inside that root. The configured directory must be trusted:
portable path checks do not provide an atomic sandbox against another process
replacing directories or symlinks concurrently.

For a custom handler, `StaticFiles::serve_request(ctx, request)` honors the actual
request method, headers, and cancellation context. `serve(path)` is a GET-only
convenience method for direct use.

## Server-Sent Events

Return the nameable `SseResponse` type from a typed route to send an event stream
and document `text/event-stream` in OpenAPI:

```rust
use fastapi_rust::prelude::*;

#[get("/events")]
async fn events() -> SseResponse {
    let source = asupersync::stream::iter(vec![
        SseEvent::new("connected").event_type("status").id("1"),
        SseEvent::new("first line\nsecond line\n"),
    ]);
    SseResponse::with_config(
        source,
        SseConfig::new()
            .keep_alive_secs(15)
            .keep_alive_comment("heartbeat"),
    )
}

let app = App::builder().route_entry(events_route()).build();
```

The example source is finite. A long-lived source may wait asynchronously for
application events; it must implement `asupersync::stream::Stream<Item = SseEvent>`
and be `Send + 'static`. The response pins and boxes its source, so `!Unpin`
streams and async stream adapters work without exposing their concrete type in
the handler signature. `Result<SseResponse, HttpError>` also preserves the SSE
success contract and normal error handling. As with other return types, an
opaque `impl IntoResponse` signature cannot supply inferred OpenAPI metadata.

Idle sources send comment heartbeats every 30 seconds by default. Configuration
changes that interval and comment; `disable_keep_alive()` or
`keep_alive_secs(0)` disables heartbeats. The owned timer starts on the first
body poll, and each event or heartbeat starts a fresh interval. Ready events and
source completion take priority over a due heartbeat. Delayed polling emits at
most one heartbeat at a time. Comments do not dispatch browser message events
or change the last event ID.

SSE uses an explicit HTTP 200 response with `Content-Type: text/event-stream`,
`Cache-Control: no-cache`, and `X-Accel-Buffering: no`. Keep the route's normal
200 status for an EventSource endpoint. Like file and explicit responses, SSE
preserves its own status and headers instead of applying staged
`ResponseContext` metadata. For custom response headers, convert with
`IntoResponse::into_response_with_context` and then use the ordinary `Response`
header methods; explicit route documentation is available for a `Response`
return type. Connection framing belongs to the HTTP transport, so the same SSE
response works over HTTP/1 and HTTP/2 without a connection-specific header.

The encoder prefixes every data/comment line, normalizes CR/LF/CRLF line endings,
and preserves trailing data newlines. Event types and IDs have CR/LF removed to
keep them within a single field; IDs containing NUL are omitted, and an empty
ID clears the client's saved ID. `retry_ms` sets the client's reconnect delay.
An ID does not retain events on the server: applications implement their own
replay policy using the client's `Last-Event-ID` request header.

Typed SSE responses observe request cancellation even with heartbeats disabled.
Cancellation ends the body with an error, and dropping the body releases the
source, heartbeat timer, and cancellation observer. A closed connection is
detected by transport I/O; periodic heartbeats let a quiet HTTP/1 stream notice
failed writes. A peer closing only its send direction may still receive events.
Dependency cleanup follows the normal response lifecycle, and interrupted
streams do not run successful-response background work. `TestClient` collects
finite SSE bodies; use a live connection to exercise unbounded streams,
heartbeats, and client disconnects.

## Next Steps

- [Error Handling](error-handling.md) - Structured error responses
- [Testing](testing.md) - Verify response content
