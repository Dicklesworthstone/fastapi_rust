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
```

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

## Multiple JSON body parameters

A single `Json<T>` parameter reads the entire JSON body. With two or more JSON
body parameters, the route reads one object whose property names match the Rust
parameter bindings:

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
such as `r#type` select `"type"`. Other destructuring must be moved into the
handler so that every body property has an unambiguous name.

Grouping recognizes explicit `Json<T>` extractor types, including qualified
paths and `Option`/`Valid` wrappers. Type aliases for the inner model work
normally. Keep the extractor itself explicit: aliases that hide `Json<T>`, and
custom extractors that consume the body, are not included in grouping or
mixed-encoding diagnostics.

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

## Progressive HTTP/1 uploads

The HTTP/1 server hands Content-Length bodies larger than 64 KiB to the handler
as `Body::Stream` after validating the request head. Chunked requests also stream
immediately because their final length is unknown. The handler can process the
first chunks while the client is still sending the rest. This applies to App,
Handler, and closure serving. JSON extractors collect their bounded input before
deserialization; multipart extractors can parse and spool incoming chunks without
first buffering the complete HTTP body.

Choose the threshold and limits when configuring the server and application:

```rust
use fastapi_rust::{App, AppConfig};
use fastapi_rust::http::{ParseLimits, ServerConfig};
use std::time::Duration;

let body_limit = 32 * 1024 * 1024;
let limits = ParseLimits {
    // The wire limit includes the head, chunk framing, and trailers.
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
except `usize::MAX` enables streaming for chunked requests; `usize::MAX` keeps all
HTTP/1 bodies buffered. Smaller Content-Length bodies and HTTP/2 bodies still
use buffered delivery.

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

## Next Steps

- [Response Building](response-building.md) - Creating responses
- [Middleware](middleware.md) - Processing requests before handlers
