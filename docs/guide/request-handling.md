# Request Handling

> **Status (as of 2026-02-10)**: This chapter documents the request API and the extractor surface that exists today (Path, Query, Json, headers, cookies, auth).

## Request Object

Access request data through the `Request` type:

```rust
use fastapi::core::{Request, RequestContext, Response};

fn handler(_ctx: &RequestContext, req: &mut Request) -> std::future::Ready<Response> {
    // Get HTTP method
    let method = req.method();

    // Get path
    let path = req.path();

    // Get headers
    if let Some(auth) = req.header("Authorization") {
        // auth is &[u8]
    }

    std::future::ready(Response::ok())
}
```

## Core Request API

### Headers

```rust
// Get a single header
let content_type = req.header("Content-Type");

// Get all headers
let headers = req.headers();

// Get each occurrence of one header, in arrival order
let tags: Vec<&[u8]> = req.headers().get_all("X-Tag").collect();
```

`Headers::append` preserves earlier occurrences; `insert` replaces them.
Header names are case-insensitive. `get_all` keeps field boundaries, so a comma
inside one value is not treated as another occurrence. `iter_all` visits every
occurrence, retaining order within each header name. Existing single-value
`get` and `iter` lookups retain their transport behavior: HTTP/1 and test requests
use the last occurrence, while HTTP/2 retains its joined scalar view.
Protocol-normalized Host and Content-Length fields keep their existing transport
representation and validation.

Use `HeaderValues<T, N>` for typed repeated fields:

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::extract::{HeaderName, HeaderValues};

struct Tags;
impl HeaderName for Tags {
    const NAME: &'static str = "X-Tag";
}

#[get("/tags")]
async fn tags(values: HeaderValues<String, Tags>) -> Json<Vec<String>> {
    Json(values.into_inner())
}
```

Two `X-Tag` field lines produce two values, in their original order. A single
field containing `first, second` produces one string. Required extraction rejects
an absent header; `Option<HeaderValues<T, N>>` returns `None` only for absence.
Malformed supplied values still return 422, with a location such as
`["header", "X-Tag", 1]` for the second occurrence. Their original text or invalid
UTF-8 bytes are retained in the validation input. Register an exception handler
for `HeaderValuesExtractError` to customize these responses.

### Method and Path

```rust
let method = req.method();  // Method enum
let path = req.path();      // &str
```

## Extractors

fastapi_rust supports typed extraction in handler signatures. Examples:

```rust
use fastapi::prelude::*;

#[derive(Deserialize)]
struct Pagination {
    page: Option<u32>,
    limit: Option<u32>,
}

#[get("/users/{id}")]
async fn get_user(_cx: &Cx, id: Path<i64>, q: Query<Pagination>) -> StatusCode {
    let _id: i64 = id.0;
    let _page: Option<u32> = q.page;
    let _limit: Option<u32> = q.limit;
    StatusCode::OK
}
```

## Named inputs on route arguments

Use `#[query]`, `#[header]`, or `#[cookie]` on a handler argument to select its
source directly. The binding supplies the wire name. For headers, underscores
become hyphens. An explicit `alias` supplies the exact name for extraction,
validation errors, and OpenAPI.

```rust
use fastapi_rust::prelude::*;

#[get("/search")]
async fn search(
    #[query(alias = "tag")] tags: Vec<String>,
    #[header] x_request_id: String,
    #[cookie(alias = "session-id")] session: Option<u64>,
) -> Json<String> {
    Json(format!("{x_request_id}: {tags:?} {session:?}"))
}
```

Here, `?tag=rust&tag=web` supplies both tags, and `x-request-id` is required.
`#[header] Vec<T>` reads each field occurrence in order. `Option<T>` accepts an
absent input while preserving errors for malformed supplied values. These
arguments use the same typed extraction and error handling as `QueryParam`,
`NamedHeader`, `HeaderValues`, and `Cookie`. Direct Rust callers pass the declared
argument types.

## Named query parameters

Use `QueryParam<T, N>` to bind an individual query key in a route signature.
The marker supplies the case-sensitive name used by extraction and OpenAPI.
For example, `?tag=rust&sort=name&tag=web` gives the following handler
`Some(vec!["rust", "web"])` after unwrapping the extractor.

```rust
use fastapi_rust::prelude::*;

struct Tag;
impl QueryName for Tag {
    const NAME: &'static str = "tag";
}

#[get("/search")]
async fn search(tags: Option<QueryParam<Vec<String>, Tag>>) -> Json<Vec<String>> {
    Json(tags.map(QueryParam::into_inner).unwrap_or_default())
}
```

`QueryParam<String, Tag>` takes the first supplied value. A missing required
key or an invalid supplied value produces a 422 with the query key in its
location. Wrap the extractor in `Option` for an optional key.

## Optional extractors

`Option<T>` makes input optional while preserving errors for supplied input.
An absent JSON body or JSON `null` becomes `None`; malformed JSON, invalid model
fields, body-limit failures and read failures retain their original rejections.
The same distinction applies to query models, forms, headers and cookies.
`Option<Valid<T>>` still validates a supplied value, and optional request models
retain their 422 response documentation. Path parameters remain required.

Optional authentication accepts an absent credential or a different authorization
scheme, allowing Basic and Bearer alternatives to coexist. Malformed credentials
for the selected scheme still reject the request. Custom extractors propagate
errors by default; implement `FromRequest::is_missing` for typed absence errors
or `from_request_optional` when presence must be checked before parsing.

## Combined request validation errors

Generated routes collect validation failures from independent parameters into one
422 response. Errors follow handler parameter order and keep their original
`loc`, `input`, and constraint context. For example, an invalid path identifier,
query limit, required header and validated JSON model can all appear in the same
`detail` array. The handler runs only when every extraction succeeds; an absent
optional input still counts as successful extraction.

Named JSON parameters share one body read. Their individual field errors can be
combined; a malformed shared JSON document contributes one body error without
inventing missing-field errors for its parameters. Multipart text and named
upload parameters likewise share one parse and can report their independent
field errors together. Serde can still stop at the first deserialization error
inside an individual model; `Validate` contributes every error it reports.

Authentication, unsupported media types, body limits, transport failures,
cancellation and deadlines terminate extraction immediately. A custom exception
handler registered for the actual outer rejection type also terminates
extraction, even if it returns status 422. Built-in pass-through handlers from
`with_default_exception_handlers()` preserve aggregation. Normalizing errors does
not dispatch them again to an inner `ValidationErrors` handler.

Custom rejection types remain terminal by default. They can opt into collection
through `IntoResponse::into_validation_errors`, returning their structured
`ValidationErrors` or the original rejection when it must remain terminal. This
hook applies to request extraction, not errors returned by a handler. Extraction
remains sequential, and dependencies acquired before an aggregate rejection use
the ordinary request cleanup lifecycle.

### Nested JSON diagnostics

JSON model errors identify the property or array element that failed
deserialization. For example, a string where an order's third item requires a
numeric quantity reports a location such as:

```json
["body", "order", "items", 2, "quantity"]
```

The `order` component appears when the route embeds the model in that named body
parameter. A whole-body model starts directly with `body` and its own fields.
Locations use the property names actually received, including accepted Serde
aliases; array positions remain JSON numbers. This applies to ordinary,
optional, and validated JSON extractors, including JSON parameters in generated
dependency providers.

Data conversion errors reported by Serde use `json_type`. Parser failures,
including malformed JSON, incomplete input, and trailing content, report
`json_invalid` at the body location, with the parser's line and column
information. Categories follow `serde_json`, including its handling of number
ranges. An absent required
named body parameter retains its `missing` error. These errors still participate
in parameter-level aggregation and retain the existing rejection types for custom
exception handlers. Whole-body extraction uses `JsonExtractError`; generated
routes expose named-field failures as `ValidationErrors`. A provider returning
`ValidExtractError<JsonExtractError>` keeps deserialization failures in its
`Extract` variant, separate from `Validate` rule failures.

Serde reports the first failing conversion within a model. Missing model fields
identify their containing object, with the field name retained in the original
error message. Custom deserializers, buffered enum payloads, and flattened
representations can hide their inner traversal. Generic `deserialize_any` map
callbacks can also represent parser internals rather than a JSON object. These
failures identify the enclosing location that was actually observed; the
framework does not guess an inner field from an error message or expose internal
Number/RawValue marker keys as JSON properties.

## Numeric validation

`#[validate(range(ge = ..., gt = ..., le = ..., lt = ...))]` supports inclusive
and exclusive limits without rounding integer values or bounds to floating point.
`min` and `max` are aliases for `ge` and `le`. Bounds can use the full signed or
unsigned 128-bit range, including `i128::MIN` written as a negative literal:

```rust
#[derive(Deserialize, JsonSchema, Validate)]
struct LedgerEntry {
    #[validate(range(ge = 9007199254740993, le = 18446744073709551615u64))]
    sequence: u64,
}
```

Adjacent integers remain distinct above `2^53`, and rejection messages retain the
exact bound. Integer literals keep their declared signedness and width; malformed
suffixes, overflowing bounds, non-finite float bounds, and contradictory intervals
are compile-time errors. Generic numeric fields and numeric type aliases use their
actual Rust types.

Float comparisons use each value's shortest JSON decimal at its source precision.
For example, `0.1f32` and `0.1f64` describe the same decimal limit, without widening
the `f32` value before comparison. NaN and infinities are rejected when a range is
present. Optional numeric fields skip range checks when absent.

## Optional model fields and type aliases

Built-in validators use a field's actual Rust type. An alias such as
`type Maybe<T> = Option<T>`, a renamed `Option` import, or a generic field
instantiated with `Option<T>` behaves like a directly written optional field:
`None` skips length, numeric, text and nested constraints; a present value runs
the same rules as the required type. Nested optional wrappers preserve absence,
while empty strings and empty collections are present and still validate.

```rust
type Maybe<T> = Option<T>;

#[derive(Deserialize, JsonSchema, Validate)]
struct Contact {
    #[validate(email)]
    email: Maybe<String>,
    #[validate(range(ge = 1, le = 10), multiple_of = 2)]
    count: Maybe<u64>,
}
```

These constraints remain attached to the nullable properties in OpenAPI and
also apply when the model is returned through `ValidatedResponse`. A custom
validator continues to receive the entire declared field, including `None`, so
it can implement rules that require a value or relate absence to other policy.
Custom domain types can implement `core::validation::ValidationLength`,
`ValidationNumberValue` or `ValidationText` to expose their validation view;
naming a custom type `Option` does not make it optional.

## Enum model validation

`Validate` supports Serde enums as well as structs. Put constraints on the
variant's fields; validation checks the active variant and collects every failing
field constraint. Enum models work with `Valid<Json<T>>`, nested models and
collections, generic payloads, recursive models, and `ValidatedResponse<T>`:

```rust
#[derive(Serialize, Deserialize, JsonSchema, Validate)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Command {
    Create {
        #[validate(length(min = 3))]
        name: String,
        #[validate(range(ge = 1, le = 10))]
        quantity: u32,
    },
    Ping,
}

#[post("/commands")]
async fn commands(input: Valid<Json<Command>>) -> ValidatedResponse<Command> {
    ValidatedResponse::new(input.0.0)
}
```

For `{"kind":"create","name":"x","quantity":0}`, the 422 response contains
errors at `["body","name"]` and `["body","quantity"]`. The `ping` variant has no
field constraints. The same field attributes supply the enum's OpenAPI schema
constraints when `JsonSchema` is derived.

Error paths follow the Serde input representation. Externally tagged enums include
their variant name, internally tagged and untagged enums use the payload directly,
and adjacently tagged enums include the content key. Newtype payloads have no extra
index; tuple payloads use their input positions, accounting for skipped fields.
Nested validation retains collection indices. A trailing `#[serde(untagged)]`
fallback uses its own untagged payload path.

Paths use canonical deserialization names, including directional `rename`,
`rename_all`, and `rename_all_fields`. Input aliases normalize to the canonical
name because a deserialized value does not retain the spelling used in the
request. `Validate` uses this naming convention when called directly and by
`ValidatedResponse`; response validation changes the root to `"response"`.

An enum validator cannot infer input paths through Serde conversion types,
identifier representations, or custom enum/variant codecs. Validated fields with
custom input codecs or input skipping also require an explicit
`Validate` implementation. These combinations produce compile-time diagnostics;
constraints are never silently discarded. Ordinary unvalidated skipped fields
and variants are allowed. Variant-wide constraints likewise require an explicit
implementation; derive attributes belong on fields.

Use `#[serde(flatten)] #[validate(nested)]` to validate a child model in the
containing JSON object. Errors follow the child's wire field names for both
structs and named enum variants. For example, flattening a child with a
`quantity` field gives `["body","quantity"]` at the top level.

`HashMap` and `BTreeMap` with string-like keys validate their values recursively.
A failed value in `{"items":{"a.b":[{"quantity":0}]}}` can report
`["body","items","a.b",0,"quantity"]`. Keys retain their literal spelling,
including dots and numeric strings. Error lists use lexical key order and
preserve each value's validator order.

## Request media types

`Json<T>` and `Form<T>` validate the complete `Content-Type` field before selecting
a body parser. Media type and parameter names are case-insensitive. JSON accepts
`application/json` and application subtypes ending in `+json`; form extraction
accepts `application/x-www-form-urlencoded`. Quoted parameters may contain
semicolons, commas, and escaped quotes. `JsonConfig::content_type` selects a custom
media type using the same grammar and ignores valid parameter values when matching.

A missing or valid unsupported media type returns 415 for a required body.
Malformed fields, repeated `Content-Type` header lines, and duplicate parameter
names return 400, including on optional bodies. The original header occurrences
are checked consistently across HTTP/1 and HTTP/2. An empty optional body may omit
`Content-Type` or supply a valid different media type. These failures retain
`JsonExtractError` or `FormExtractError` for registered exception handlers.

## Embedded and multiple JSON body parameters

Declare a plain Rust argument with `#[body]` to extract the entire JSON value.
For example, `#[body] amount: Option<u64>` accepts an integer, a JSON null,
or an empty body. `#[body(validate)] order: Order` runs the model's
`Validate` implementation after deserialization. Direct Rust calls still take
the declared type. Add `embed` or `alias = "line-item"` to select an object
property. These parameters can share one JSON object with explicit `Json<T>`
extractors; both forms use the same size limits, validation and OpenAPI
registration.

A single `Json<T>` parameter reads the entire JSON body by default. Add
`#[body(embed)]` to read it from an object property named after the handler
parameter. For example, `#[body(embed)] item: Json<Item>` accepts
`{"item":{"quantity":2}}`. Use `#[body(alias = "line-item")]` to select the
property `"line-item"` instead. An alias requests embedding on its own and
works with `Option` and `Valid` wrappers. The same property name appears in
OpenAPI and in validation error locations.

With two or more JSON parameters, the route reads one object. Unaliased
properties take their names from the Rust parameter bindings.

```rust
use fastapi_rust::prelude::*;

#[derive(Deserialize, JsonSchema, Validate)]
struct Item {
    #[validate(range(min = 1))]
    quantity: u32,
}

#[post("/orders")]
async fn create_order(
    Valid(Json(item)): Valid<Json<Item>>,
    customer: Json<String>,
    note: Option<Json<String>>,
) -> Json<u32> {
    let _customer = customer.0;
    let _note = note.map(|value| value.0);
    Json(item.quantity)
}
```

The request is `{"item":{"quantity":2},"customer":"Ada","note":"Gift"}`.
Identifier bindings (`item: Json<Item>`) and the usual `Json(item)` or
`Valid(Json(item))` destructuring select the same field name. Raw Rust identifiers
such as `r#type` select `"type"`. Use an explicit alias for other patterns,
such as `#[body(alias = "point")] Json((x, y)): Json<(i32, i32)>`.

Grouping uses the resolved extractor type. Type aliases and renamed imports of
`Json<T>` participate in the same object envelope, including aliases around
`Option` and `Valid`. An explicit `#[body]` attribute also recognizes an aliased
extractor without wrapping it in another `Json` layer:

```rust
type Payload<T> = Json<T>;
type OptionalPayload<T> = Option<Payload<T>>;

#[post("/aliased-orders")]
async fn aliased_order(
    #[body(alias = "line-item")] item: Payload<Item>,
    note: OptionalPayload<String>,
) -> Json<u32> {
    let _note = note.map(|value| value.0);
    Json(item.quantity)
}
```

This accepts `{"line-item":{"quantity":2},"note":null}` and publishes those
same property names in OpenAPI. A lone unembedded aliased JSON extractor still
reads the whole document. The generated registration rejects incompatible
JSON/form declarations even when an alias hides the extractor. Arbitrary custom
extractors that consume the body do not participate in grouping automatically.

The body is read once, with the same JSON content-type configuration and total
body limits as a single JSON extractor. Each field retains its original JSON
until typed deserialization, preserving full-width integers in scalars and
nested models. Fields are extracted in signature order. `Valid` applies model
validation with error locations such as `["body", "item", "quantity"]`.
Missing required fields and malformed supplied values return 422. In a shared
body, `Option<Json<T>>` and `Option<Valid<Json<T>>>` accept missing or null fields;
supplied invalid values still return an error. If all fields are optional, the
entire body may be absent. Single optional JSON extractors follow the same
absence and invalid-input distinction.

OpenAPI describes the combined object, each input model, nullable optional
properties, and required fields. The request body is required when at least one
field is required. A route cannot mix JSON and form encodings or declare several
form models; put form text fields in one `Form<T>` model instead. The existing
one-form-plus-upload pattern below continues to share one multipart parser.

## Named form arguments

Use `#[form]` on a handler argument to read one URL-encoded form field. An
alias selects the submitted name. Scalar arguments receive the last submitted
value and lists receive every value in order, including `tags[]=a&tags[]=b`.
An omitted `Option<T>` is `None`; invalid supplied values report a validation
error at the submitted field name.

```rust
#[post("/attachments")]
async fn attach(
    #[form(alias = "display-name")] label: String,
    #[form] tags: Option<Vec<String>>,
    document: UploadFile,
) -> String {
    format!("{label}: {} ({} tags)", document.filename, tags.unwrap_or_default().len())
}
```

Adding an upload changes the route's request media type to `multipart/form-data`.
The route parses text fields and files together, and its OpenAPI request object
includes both the text properties and binary file properties. For a reusable
group with model-level validation, use `Valid<Form<Model>>`.

## Uploaded files

A route can accept a multipart file by its parameter name. Use a vector for repeated
parts and wrap either shape in `Option` when the field can be omitted.

```rust
use fastapi_rust::prelude::*;

#[post("/attachments")]
async fn attachments(
    _cx: &Cx,
    document: UploadFile,
    images: Option<Vec<UploadFile>>,
) -> Json<usize> {
    let image_bytes = images.unwrap_or_default().iter().map(UploadFile::size).sum::<usize>();
    Json(document.size() + image_bytes)
}
```

Use `#[file(alias = "client-file")] document: UploadFile` when a client's
field name differs from the Rust binding. For a handler that needs the full
contents in memory, `#[file] data: Vec<u8>` binds one binary file and
`#[file] pages: Option<Vec<Vec<u8>>>` binds repeated files in submission
order. Zero-byte files are present. The normal upload limits also apply to
these bindings.

Upload several images with repeated `images` parts. A scalar field uses the last
part with its name. The handler receives each file with its original filename,
content type and spool backing. Per-file and total size limits come from
`MultipartConfig` and the application body limit. Missing required fields and
text supplied for a file produce 422 responses. The served OpenAPI operation
describes the file fields and their requiredness under `multipart/form-data`.
For typed text and files in one request, add a `Form<Metadata>` or
`Valid<Form<Metadata>>` parameter alongside the files. Derive `Deserialize` and
`JsonSchema` for the metadata object. Its input property names appear directly
alongside the file names in the multipart body. Duplicate text values retain
submission order for lists, and the last value wins for scalars. Text parts
contain literal UTF-8, including any plus signs and percent escapes. A field
name shared by the model and a file is rejected at route registration. Use
`MultipartForm` for unstructured text and file parts.

### Inspecting uploads in dependencies

A `MultipartForm` dependency can inspect an upload before the handler receives
its named files or form fields. Completed parsing is shared across nested,
application-wide, router, and `NoCache` dependencies and the handler:

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::core::MultipartExtractError;

#[derive(Clone)]
struct UploadCount(usize);

#[depends]
fn inspect_uploads(form: MultipartForm) -> Result<UploadCount, MultipartExtractError> {
    let count = form.parts().iter().filter(|part| part.is_file()).count();
    Ok(UploadCount(count))
}

#[post("/checked-upload")]
async fn checked_upload(checked: Depends<UploadCount>, file: UploadFile) -> String {
    format!("{}: {} uploaded files", file.filename, checked.into_inner().0)
}
```

Read-only forms share their immutable parsed parts, and streamed files retain
their spool backing. Removing a part or converting it into a mutable
`UploadFile` preserves the original input for other consumers. Writing or
closing a provider's upload therefore does not alter the handler's copy.
Temporary files remain owned until their final form, upload, or request owner
is released.

Each extraction rechecks its current media type, boundary, cancellation state,
application body limit, and `MultipartConfig`. Reused input retains the original
wire byte count and per-part header byte and occurrence counts, so stricter
limits also apply after parsing. A failed or abandoned read stays an error for
later optional consumers. `Option<MultipartForm>` distinguishes an absent body
from a present multipart document with no fields. Explicit `Request::set_body`
or `Request::take_body` discards the retained input.

Provider-only multipart inputs publish their media type and requiredness in
OpenAPI. Use `MultipartForm` to share completed input; `MultipartStream` retains
exclusive ownership of progressive input as described below.

## Processing multipart fields as they arrive

`MultipartStream` gives the handler each field's metadata and payload chunks
without waiting for the complete upload or spooling it to a file:

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::core::MultipartExtractError;

#[post("/stream-upload")]
async fn stream_upload(mut upload: MultipartStream) -> Result<Json<usize>, MultipartExtractError> {
    let mut received = 0;
    while let Some(mut field) = upload.next_field().await? {
        let _field_name = field.name().to_owned();
        let _filename = field.filename().map(str::to_owned);
        while let Some(chunk) = field.chunk().await? {
            // Process or forward this chunk before asking for more input.
            received += chunk.len();
        }
    }
    Ok(Json(received))
}
```

The generated route documents a `multipart/form-data` request body. Wrap the
extractor in `Option` for an optional body. A route has one multipart consumer;
combine text and file handling through its fields rather than adding a second
body extractor or named upload parameter.

Each field borrows the stream, so only one field can be consumed at a time.
Dropping an unfinished field makes the next `next_field()` drain it while
enforcing the same limits. `finish()` drains every remaining field and the MIME
epilogue. Both `finish()` and a final `next_field()` returning `None` check the
underlying transport through EOF, including late framing, trailer, and read
errors. Finish consumption before committing work that requires the entire
upload to be valid; processing earlier chunks does not roll back on a later
input error.

`MultipartConfig` controls total bytes, bytes per file, and field count for both
multipart APIs. Each part also has independent default limits of 16 KiB of
headers and 32 header fields, configurable with `max_part_headers_size` and
`max_part_headers`. `MultipartField::chunk()` returns at most 64 KiB of payload.
The parser retains only its current input and boundary lookahead, apart from any
single chunk already owned by the underlying body source. `MultipartStream`
does not spool files automatically. Dropping it releases its request body;
dropping a pending field or chunk read keeps parser progress in the stream so
the next read can resume safely.

## Progressive request uploads

The HTTP/1 and HTTP/2 servers hand known-length bodies larger than 64 KiB to the
handler as `Body::Stream` after validating the request head. Chunked HTTP/1
requests and HTTP/2 uploads without Content-Length stream immediately because
their final length is unknown. The handler can process the first chunks while
the client is still sending the rest. This applies to App, Handler, and closure
serving. JSON extractors collect their bounded input before deserialization;
multipart extractors can parse and spool incoming chunks without first buffering
the complete HTTP body.

JSON, form (including OAuth2 password forms), multipart, and shared JSON body
extraction honor request cancellation and check deadlines between body reads.
They yield after bounded batches of ready chunks, including empty chunks, so
server timers and other requests can run while an upload is consumed. A cancelled
request or exhausted runtime budget returns the typed `Cancelled` variant;
an elapsed request or runtime deadline returns `DeadlineExceeded`. These variants
are available on `JsonExtractError`, `MultipartExtractError`, and
`FormExtractErrorKind`, with default HTTP responses of 499 and 504 respectively.
Optional extractors propagate these errors instead of treating them as absent
input, and registered exception handlers receive the original extractor error
type. The enclosing server continues to own the deadline timer.

Choose the threshold and limits when configuring the server and application:

```rust
use fastapi_rust::{App, AppConfig};
use fastapi_rust::http::{ParseLimits, ServerConfig};
use std::time::Duration;

let body_limit = 32 * 1024 * 1024;
let limits = ParseLimits {
    // For HTTP/1, the wire limit includes the head, chunk framing, and trailers.
    max_request_size: body_limit + 64 * 1024,
    ..ParseLimits::default()
};
let server_config = ServerConfig::new("127.0.0.1:8000")
    .with_body_streaming_threshold(64 * 1024)
    .with_parse_limits(limits)
    .with_request_read_timeout(Duration::from_secs(60));
let app = App::builder()
    .config(AppConfig::new().max_body_size(body_limit))
    .build();
```

A declared Content-Length is checked against both limits before dispatch or
`100 Continue`. For chunked requests, the decoded payload and total encoded wire
size are checked incrementally. Chunk-size lines, extensions, and trailers have
separate bounded metadata limits. Valid trailers are consumed and discarded;
they do not overwrite the admitted request headers.

A zero threshold streams every nonempty Content-Length body. Every threshold
except `usize::MAX` enables streaming for chunked HTTP/1 and unknown-length
HTTP/2 requests; `usize::MAX` keeps all request bodies buffered. Smaller
Content-Length bodies still use buffered delivery.

Raw request handlers must handle all body variants. Synchronous
`Body::into_bytes()` does not collect a stream. For example, this route counts
bytes as they arrive without retaining the complete upload:

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::core::Body;

#[post("/upload-size")]
async fn upload_size(req: &mut Request) -> Result<Json<usize>, HttpError> {
    let size = match req.take_body() {
        Body::Empty => 0,
        Body::Bytes(bytes) => bytes.len(),
        body @ Body::Stream { .. } => {
            let (mut chunks, _) = body.into_stream().expect("matched a stream");
            let mut received = 0usize;
            while let Some(chunk) =
                std::future::poll_fn(|task| chunks.as_mut().poll_next(task)).await
            {
                let chunk = chunk.map_err(|_| HttpError::bad_request())?;
                received += chunk.len();
            }
            received
        }
    };
    Ok(Json(size))
}
```

### HTTP/1 completion and connection reuse

The request arrival deadline continues while the handler or its response stream
is active, including when application code stops polling the upload. A complete,
validated body already received in the parser buffer is not subject to an arrival
deadline while the application consumes it. Before response output, malformed
chunk framing produces 400, exceeded input limits produce 413, and an arrival
timeout produces 408. After output begins, an input failure closes the connection
without a successful response terminator. The handler deadline separately covers
extraction, middleware, and function-scoped dependency teardown.

Consuming the complete body allows connection reuse and preserves already-received
pipelined requests. Returning before consuming it sends a closing response with a
bounded read-side linger. The connection owner revokes retained body handles
before request cleanup, so background jobs and escaped streams cannot continue
reading the socket or consume the next request. A response stream may consume the
upload while writing its response; that response conservatively closes the
connection if the upload was incomplete when response headers were prepared.

### HTTP/2 flow control and ownership

HTTP/2 keeps an independent body queue for each admitted stream. The connection
reads and validates DATA frames; a handler receives only decoded payload chunks.
Stream receive credit is replenished as the application takes those chunks,
keeping an unread upload bounded by its 65,535-byte receive window. Connection
credit is returned independently so a stalled consumer cannot prevent sibling
requests from progressing. Padding is discarded and its credit returned without
waiting for application reads.

`ServerConfig::with_http2_max_buffered_request_bytes` also limits the aggregate
payload queued across one connection. Streaming chunks stop counting against
this transport budget when the application takes them. Buffered requests remain
charged until their request finalization completes. The separate total body-size
limit still applies throughout an upload, even when its queue has been consumed.
Application code that retains delivered chunks owns that memory itself.

Content-Length mismatches, oversized bodies, upload timeouts, and peer resets
terminate the affected stream while leaving independent requests usable. The
arrival deadline remains active after header dispatch and is not extended by
other streams or control frames. Valid terminal trailers finish the body without
overwriting its admitted headers. Returning an early response cancels the
unfinished upload; retained body handles are revoked before background work and
request cleanup. A response producer can consume the upload progressively while
its response is being written.

## Next Steps

- [Response Building](response-building.md) - Creating responses
- [Middleware](middleware.md) - Processing requests before handlers
