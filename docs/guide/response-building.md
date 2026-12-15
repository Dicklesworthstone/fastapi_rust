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

## Declaring a public response model

Use `response_model` when the source includes fields outside the public contract.
The route can return `Json<Source>`, a `serde_json::Value`, or either inside
`Result`. Only the declared model needs a schema and response validation.

```rust
#[derive(Serialize, Deserialize, Validate, JsonSchema)]
struct PublicUser { name: String }

#[get("/me", response_model = PublicUser)]
async fn me() -> serde_json::Value {
    serde_json::json!({"name": "Sam", "internal_id": 123})
}
```

The response is `{"name":"Sam"}`. Serde deserializes the source into the public
model, applies its defaults and unknown-field policy, and serializes that model
with its output names. The source must supply the model's **input** names,
including any deserialization aliases. Serde flatten maps retain the extra keys
the model explicitly captures. OpenAPI documents the model's **output** schema.
For a collection, declare `response_model = Vec<PublicUser>`.

When the handler already constructs the declared model, return that type directly
or return `ValidatedResponse<Model>`. The framework validates the value once and
serializes its output representation. This supports models that implement only
`Serialize` and `Validate`, including distinct Serde input/output names:

```rust
#[derive(Serialize, Validate, JsonSchema)]
struct PublicLabel {
    #[serde(rename(serialize = "displayName"))]
    display_name: String,
}

#[get("/label", response_model = PublicLabel)]
async fn label() -> PublicLabel {
    PublicLabel { display_name: "Example".into() }
}
```

The direct typed path also supports model aliases, collections, and nested
`Result` success values. `Json<Source>` and `serde_json::Value` keep the source-to-DTO
projection described above, using the declared model's input names and defaults.

An explicit response model can also select fields on the route:

```rust
#[derive(Serialize, Deserialize, Validate, JsonSchema)]
struct SummaryUser {
    name: String,
    email: Option<String>,
    internal_id: u32,
}

#[get(
    "/summary",
    response_model = Vec<SummaryUser>,
    response_model_exclude = ["internal_id"],
    response_model_exclude_none,
)]
async fn summary() -> serde_json::Value {
    serde_json::json!([{"name":"Sam","email":null,"internal_id":123}])
}
```

Flat lists use serialized field names and apply to each model in a root array.
Exclusions take precedence over inclusions. For nested fields and individual
array positions, supply a `ResponseFieldSelection` expression instead of a
list, such as `ResponseFieldSelection::items([(-1, ResponseFieldSelection::fields(["name"]))])`
to select the final array element. `response_model_exclude_none` removes null
object fields recursively and keeps null elements in arrays. The complete DTO
must validate before filtering, including fields omitted from the output.
OpenAPI continues to publish the complete declared DTO.

A handler can return a `ValidatedResponse<Model>` with its own configuration.
Route options then add constraints to that instance policy: include selections
intersect, and exclusions accumulate. Each policy evaluates its defaults,
explicit set-fields metadata, field names, and array indices against the original
serialized value. Removing an element under one policy cannot shift the indices
seen by another policy, and changing output names cannot let a field escape an
instance exclusion. Null and unset restrictions from the instance remain active
even when the route omits or disables those options.

Each policy retains its own field namespace. A policy with alias metadata uses
canonical root names; a policy without it uses serialized names. An explicit
route `response_model_by_alias` option selects the final output naming. When that
option is absent, the instance's naming is preserved. All supplied policies must
have their required metadata, including for empty collections or wholly excluded
output. Per-value unset information is always supplied explicitly.

A missing required field, incompatible value, serialization error or failed
`Validate` constraint reaches the application's `ResponseValidationError`
handler (500 by default). Handler errors and explicit `Response` values retain
their own behavior. For manual projection use
`ValidatedResponse::<PublicUser>::project_from(&source)`.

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

`fastapi_http::streaming::CancelAwareStream` registers a cancellation waiter on
its explicit `Cx`, so cancellation wakes the consumer even when the producer is
quiet and returns `Pending`. A `FileStream` bound with `with_context` uses the
same rule while waiting for a file read. Cancellation observed during a source
poll takes precedence over its bytes or EOF: the stream reports one
`StreamError::Cancelled`, releases its source, and then remains finished.
Completion and drop unregister only that stream's waiter, preserving other
consumers of the same context. Rebinding a file stream replaces its old waiter.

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

## Server-Sent Events

Return `SseResponse` from a typed route to stream events to an `EventSource`
client. It sends `text/event-stream`, disables intermediary caching and nginx
buffering, and advertises that content type in OpenAPI. The transport handles
HTTP/1 chunking and HTTP/2 frames.

```rust
use fastapi_rust::prelude::*;

#[get("/events")]
async fn events() -> SseResponse {
    SseResponse::from_events([
        SseEvent::comment("connected"),
        SseEvent::new(r#"{"phase":"running"}"#)
            .event_type("progress")
            .id("42")
            .retry_ms(3_000),
        SseEvent::new("finished"),
    ])
}
```

`SseResponse::new(stream)` accepts an asupersync `Stream<Item = SseEvent>` or
`Stream<Item = Result<SseEvent, E>>`, where `E` converts to `StreamError`.
`std::io::Error` is supported directly. Sources need `Send + 'static` but do not
need `Unpin`. `from_events` adapts an ordinary iterator and consumes it on demand;
it does not collect all events first.

`Result<SseResponse, HttpError>` retains the event-stream success schema and
normal error handling. An opaque `impl IntoResponse` return type needs explicit
response documentation because its concrete success type is not available to
the route macro.

By default, an idle stream sends `: keep-alive` comments every 30 seconds. Use
`SseResponse::with_config(stream, config)` or `.config(config)` to customize it:

```rust
use fastapi_rust::SseConfig;

let config = SseConfig::new()
    .keep_alive_secs(15)
    .keep_alive_comment("heartbeat");
// Use config.disable_keep_alive() when the producer supplies its own heartbeats.
```

The timer starts on the first body poll, using the serving request's asupersync
context and clock. A real event
resets the idle interval and takes priority over a due heartbeat. A slow client
does not cause missed heartbeats to accumulate or the producer to run ahead:
the body is polled only as the transport can consume it. Keep-alives stop at
producer EOF and never extend a completed finite stream. Pending streams with
keep-alives enabled require an authorized runtime timer driver; absence of one
is a body error. Disabling keep-alives removes the timer requirement.

Returning `SseResponse` directly lets the typed route adapter supply its request
context. When constructing a plain `Response` yourself, bind that context before
conversion with `SseResponse::new(stream).with_context(ctx.cx()).into_response()`.
`SseStream` offers the same binding for composition with
`ResponseBody::try_stream`. Without an explicit binding, construction or the
first poll captures the current asupersync context. No helper runtime or task
is created. The existing generic `SseStream<S>` and `.with_cx(cx)` binding remain
available for direct stream composition.

Data and comments accept CR, LF, and CRLF line endings, normalized to LF.
Empty lines and trailing newlines are preserved in the delivered data. The
existing `SseEvent::to_bytes()` and normal stream encoder remove CR/LF from event
names and IDs and omit an ID containing NUL, keeping every field within its
frame. Use the additive `try_to_bytes()` method when invalid names or IDs should
return a typed `SseEventError` instead of being normalized. An empty ID resets the
browser's stored `Last-Event-ID`; the application decides how to resume from that
header and retain events for replay. Retry durations saturate rather than wrap.

Producer failures and request cancellation propagate through the ordinary
fallible body contract. Pending streams wake on cancellation even with
keep-alives disabled. The source and timer are dropped on cancellation, EOF,
error, or response drop. Dependency cleanup runs afterward, and successful
response background work is skipped on failure. Use `TestClient::try_send()`
for finite streams and body-error assertions; test unbounded event feeds with
a live client. Transport I/O detects disconnects; periodic heartbeats help a
quiet HTTP/1 stream detect failed writes. A peer that closes only its send
direction may still receive events.

SSE is an explicit response with status 200. Declared route status defaults and
staged `ResponseContext` metadata do not override its status or headers.
Middleware can add headers and cookies, or they can be added to the converted
`Response`. A HEAD request drops the event source without polling it.

## Conditional Reads and Updates

Use `RequestPreconditions` in a typed handler to parse `If-Match`,
`If-None-Match`, `If-Unmodified-Since`, and `If-Modified-Since` without consuming
the request body. After authentication and normal request checks, construct
`RepresentationValidators` from the selected resource and call `evaluate`.
The result is `Proceed`, `NotModified` (304 for GET/HEAD), or
`PreconditionFailed` (412). A failed condition must stop the operation.

For updates, keep the resource lock or database transaction open across
snapshot creation, evaluation, and mutation. Checking a version and releasing
the lock before writing allows another writer to change the resource in between.
The framework evaluates the HTTP conditions; the application owns this atomicity.

```rust
use fastapi_rust::prelude::*;
use std::sync::{Arc, Mutex};

struct Document {
    revision: u64,
    value: String,
}

#[patch("/document")]
async fn update_document(
    conditions: RequestPreconditions,
    Json(value): Json<String>,
    State(state): State<Arc<Mutex<Document>>>,
) -> Result<Response, HttpError> {
    // This endpoint requires a condition. Without this application policy,
    // missing conditional fields intentionally allow an unconditional write.
    if !conditions.has_if_match() {
        return Ok(Response::with_status(StatusCode::PRECONDITION_REQUIRED)
            .header("Cache-Control", b"no-store".to_vec())
            .body_text("Fetch the current ETag and retry with If-Match"));
    }

    let mut document = state.lock().map_err(|_| HttpError::internal())?;
    let current_etag = format!("\"{}\"", document.revision);
    let current = RepresentationValidators::existing()
        .with_etag(current_etag.as_bytes())
        .map_err(|_| HttpError::internal())?;

    if let Some(status) = conditions.evaluate(&current).status() {
        return Ok(Response::with_status(status)
            .header("ETag", current_etag.into_bytes())
            .header("Cache-Control", b"no-store".to_vec()));
    }

    let revision = document.revision.checked_add(1)
        .ok_or_else(HttpError::internal)?;
    document.revision = revision;
    document.value = value;
    Ok(Json(document.value.clone()).into_response()
        .header("ETag", format!("\"{revision}\"").into_bytes()))
}

let app = App::builder()
    .state(Arc::new(Mutex::new(Document {
        revision: 1,
        value: "initial document".to_owned(),
    })))
    .route_entry(update_document_route())
    .build();
```

A client updating revision 1 sends `If-Match: "1"`. Once one writer commits
revision 2, another request carrying `"1"` receives 412 and leaves the state
unchanged. `If-Match: *` checks existence only; clients doing version-aware
updates must send the concrete strong ETag they read. Missing required
conditions can receive [428 Precondition Required](https://www.rfc-editor.org/rfc/rfc6585.html#section-3),
as in the example. Responses with 428 must not be cached.

For create-only operations, evaluate `If-None-Match: *` against
`RepresentationValidators::absent()` when creation is allowed and no resource
exists. Use `existing()` once a resource exists, even if it has no ETag or
modification time. This keeps two competing creates from both succeeding when
evaluation and insertion share one lock or transaction. `has_if_none_match()`
lets an application require that selector; the evaluator itself does not require
clients to send conditions. An absent ordinary GET should return its normal 404
before evaluation.

Entity-tag lists retain every original field occurrence and preserve quoted
commas, literal backslashes, and opaque non-UTF-8 bytes. `If-Match` uses strong
comparison, so weak tags cannot satisfy it; `If-None-Match` uses weak comparison.
Malformed entity-tag conditions return a typed `PreconditionError` with 400,
including through optional extraction. An invalid application-supplied ETag is
an `InvalidEntityTag` server error. Invalid or repeated date conditions are
ignored. Date comparisons use whole seconds. Entity-tag conditions take
precedence over their corresponding date fields, including a valid empty tag
list; OPTIONS and TRACE ignore preconditions.

`ETagMiddleware` and static-file responses share this evaluation behavior for
GET/HEAD. Register `ETagMiddleware` before `CompressionMiddleware`: response
hooks run in reverse order, so conditions then evaluate the final representation.
The response helper `apply_conditional` handles 200 and 206 GET/HEAD responses,
preserving validators and cache metadata while removing the payload and its
framing. It leaves other statuses and unsafe-method responses unchanged.
For write protection, use `RequestPreconditions` before the mutation as shown
above: changing an already prepared response to 412 cannot undo a completed write.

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
return 304; failed preconditions return 412. Every original conditional field is
considered, and conditions are evaluated before byte-range selection. A file's
known modification time remains usable for conditions when Last-Modified header
emission is disabled. The ETag describes metadata and does not claim to be a
content hash.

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

## Newline-Delimited JSON

Return `NdjsonResponse<T>` to serialize records incrementally as
`application/x-ndjson`. The item type needs `Serialize`, `Send`, and `'static`;
it does not need `JsonSchema` or `Unpin`:

```rust
use fastapi_rust::prelude::*;

#[derive(Serialize)]
struct Record {
    id: u64,
    message: String,
}

#[get("/records")]
async fn records() -> NdjsonResponse<Record> {
    let source = asupersync::stream::iter(vec![
        Record { id: 1, message: "first".into() },
        Record { id: 2, message: "second\nline".into() },
    ]);
    NdjsonResponse::new(source)
}

let app = App::builder().route_entry(records_route()).build();
```

Each item produces one compact UTF-8 JSON value followed by LF, including the
last item. Embedded newlines in strings are escaped as JSON string content.
Empty sources produce an empty body. The implementation buffers one serialized
record at a time, so the first record can arrive while the source is still
waiting for later records. Source streams are boxed and pinned; async adapters
and `!Unpin` sources are supported. Encoding memory scales with the largest
record, plus any storage owned by the source.

The format follows the [NDJSON serialization rules](https://github.com/ndjson/ndjson-spec#31-serialization).
There is no pretty-printing, custom-media-type, or trailing-newline option that
could contradict the advertised format. A `serde_json::value::RawValue` that
retains literal CR/LF whitespace is rejected as a framing error; supply compact
raw JSON instead. Ordinary nested objects and arrays are serialized compactly.

Use `NdjsonResponse::try_new(source)` for a stream of `Result<T, E>`, where
`E: Into<StreamError>`. `std::io::Error` and `StreamError` work directly. For
example, a query source can yield records and then report an I/O failure:

```rust
let source = asupersync::stream::iter([
    Ok(1_u64),
    Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "query interrupted")),
]);
let response = fastapi_rust::NdjsonResponse::try_new(source);
```

Serialization errors are reported as `StreamError::Io` with `InvalidData`;
source errors retain their original kind. The first failure stops polling the
source and drops it before response cleanup. No partial failed record or
fabricated `{"error": ...}` record is sent. Already transmitted records remain
valid, but HTTP/1 closes without a successful final chunk and HTTP/2 resets the
affected stream. Clients must check transport completion before treating an
export as complete. Successful-response background work is skipped on failure.

Typed responses bind request cancellation with an owned wake registration, so
a quiet source stops even when it has no events to wake it. The bound request
owns cancellation; an unrelated ambient context cannot abort it. Dropping the body
also drops the source and registration. `NdjsonStream<T>` exposes the same
fallible byte stream for custom response bodies and can be bound with `with_cx`.
`ndjson_iter` and `ndjson_response` are convenience functions returning an
ordinary `Response`.

`NdjsonResponse<T>` is an explicit HTTP 200 response with no-cache and disabled
proxy buffering headers; it preserves its own status and headers rather than
applying staged `ResponseContext` metadata. Use the normal 200 route status.
Plain and `Result<NdjsonResponse<T>, E>` typed handlers infer an OpenAPI response
with media type `application/x-ndjson` and a string body schema. The stream is
neither a single `T` nor a JSON array of `T`, so the generated schema does not
claim either representation. `TestClient` collects finite bodies and exposes
late failures through `try_send()`; live connections test incremental delivery
and incomplete exports.

## Next Steps

- [Error Handling](error-handling.md) - Structured error responses
- [Testing](testing.md) - Verify response content
