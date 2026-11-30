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

## Next Steps

- [Response Building](response-building.md) - Creating responses
- [Middleware](middleware.md) - Processing requests before handlers
