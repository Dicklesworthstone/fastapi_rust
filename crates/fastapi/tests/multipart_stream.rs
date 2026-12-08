//! Progressive multipart consumption through typed routes and the real App pipeline.

#![allow(clippy::unused_async)]

use fastapi_rust::core::{Body, MultipartExtractError, RequestBodyStreamError};
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{MultipartConfig, MultipartStream, ResponseBody};
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

#[derive(Clone, Default)]
struct Progress {
    calls: Arc<AtomicUsize>,
    fields: Arc<AtomicUsize>,
    bytes: Arc<AtomicUsize>,
}

#[derive(serde::Serialize, JsonSchema)]
struct Record {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
    data: Vec<u8>,
}

#[post("/ingest")]
async fn ingest(
    State(progress): State<Progress>,
    mut multipart: MultipartStream,
) -> Result<Json<Vec<Record>>, MultipartExtractError> {
    progress.calls.fetch_add(1, Ordering::SeqCst);
    let mut records = Vec::new();
    while let Some(mut field) = multipart.next_field().await? {
        progress.fields.fetch_add(1, Ordering::SeqCst);
        let mut record = Record {
            name: field.name().to_owned(),
            filename: field.filename().map(str::to_owned),
            content_type: field.content_type().map(str::to_owned),
            data: Vec::new(),
        };
        while let Some(chunk) = field.chunk().await? {
            progress.bytes.fetch_add(chunk.len(), Ordering::SeqCst);
            record.data.extend(chunk);
        }
        records.push(record);
    }
    Ok(Json(records))
}

#[post("/maybe")]
async fn maybe(multipart: Option<MultipartStream>) -> Result<Json<bool>, MultipartExtractError> {
    let present = multipart.is_some();
    if let Some(mut multipart) = multipart {
        multipart.finish().await?;
    }
    Ok(Json(present))
}

fn app(progress: Progress) -> AppBuilder {
    App::builder()
        .state(progress)
        .route_entry(ingest_route())
        .route_entry(maybe_route())
}

const HEADER: &[u8] = b"--b\r\nContent-Disposition: form-data; name=\"document\"; filename=\"report;2026.csv\"\r\nContent-Type: application/octet-stream\r\n\r\n";

fn body(payload: &[u8]) -> Vec<u8> {
    let mut bytes = HEADER.to_vec();
    bytes.extend_from_slice(payload);
    bytes.extend_from_slice(b"\r\n--b--\r\n");
    bytes
}

#[test]
fn typed_routes_describe_dynamic_multipart_and_preserve_field_metadata() {
    let client = TestClient::new(app(Progress::default()).build());
    let response = client
        .post("/ingest")
        .header(
            "content-type",
            "multipart/form-data; note=\"quoted;parameter\"; boundary=b",
        )
        .body(body(b"binary\0data"))
        .send();
    assert_eq!(response.status_code(), 200);
    let records: Value = response.json().unwrap();
    assert_eq!(
        records,
        json!([{
            "name": "document",
            "filename": "report;2026.csv",
            "content_type": "application/octet-stream",
            "data": b"binary\0data".to_vec(),
        }])
    );
    assert!(!client.post("/maybe").send().json::<bool>().unwrap());
    assert!(
        client
            .post("/maybe")
            .header("content-type", "multipart/form-data; boundary=b")
            .body(body(b"present"))
            .send()
            .json::<bool>()
            .unwrap()
    );

    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    for (path, required) in [("/ingest", true), ("/maybe", false)] {
        let request = &spec["paths"][path]["post"]["requestBody"];
        assert_eq!(request["required"].as_bool().unwrap_or(false), required);
        let content = request["content"].as_object().unwrap();
        assert_eq!(content.len(), 1);
        let schema = &content["multipart/form-data"]["schema"];
        assert_eq!(schema["type"], "object");
        assert!(
            schema
                .get("properties")
                .is_none_or(|properties| properties.as_object().unwrap().is_empty())
        );
        assert!(
            schema
                .get("required")
                .is_none_or(|required| required.as_array().unwrap().is_empty())
        );
    }
}

struct GatedBody {
    progress: Progress,
    next: usize,
    premature: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

impl asupersync::stream::Stream for GatedBody {
    type Item = Result<Vec<u8>, RequestBodyStreamError>;

    fn poll_next(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.next {
            0 => {
                this.next = 1;
                let mut prefix = HEADER.to_vec();
                prefix.extend_from_slice(b"the application must process these bytes first");
                Poll::Ready(Some(Ok(prefix)))
            }
            1 => {
                if this.progress.fields.load(Ordering::SeqCst) == 0
                    || this.progress.bytes.load(Ordering::SeqCst) == 0
                {
                    this.premature.store(true, Ordering::SeqCst);
                    return Poll::Pending;
                }
                this.next = 2;
                Poll::Ready(Some(Ok(
                    b"; then the remaining file\r\n--b--\r\nepilogue".to_vec()
                )))
            }
            _ => Poll::Ready(None),
        }
    }
}

impl Drop for GatedBody {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

#[test]
fn actual_typed_handler_processes_payload_before_request_tail_is_available() {
    let progress = Progress::default();
    let application = app(progress.clone()).build();
    let premature = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let mut request = Request::new(Method::Post, "/ingest");
    request
        .headers_mut()
        .insert("content-type", b"multipart/form-data; boundary=b".to_vec());
    request.set_body(Body::streaming(GatedBody {
        progress: progress.clone(),
        next: 0,
        premature: Arc::clone(&premature),
        dropped: Arc::clone(&dropped),
    }));
    let context = RequestContext::new(Cx::for_testing(), 1);
    let mut handle = Box::pin(application.handle(&context, &mut request));
    let Poll::Ready(response) = handle
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    else {
        panic!("the handler must process the available prefix before asking for its gated tail");
    };
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!premature.load(Ordering::SeqCst));
    assert!(dropped.load(Ordering::SeqCst));
    let ResponseBody::Bytes(bytes) = response.into_parts().2 else {
        panic!("JSON response");
    };
    let records: Value = serde_json::from_slice(&bytes).unwrap();
    let expected = b"the application must process these bytes first; then the remaining file";
    assert_eq!(records[0]["data"], json!(expected.to_vec()));
    assert_eq!(progress.bytes.load(Ordering::SeqCst), expected.len());
}

#[test]
fn original_content_type_ambiguity_is_terminal_for_required_and_optional_handlers() {
    let progress = Progress::default();
    let client = TestClient::new(app(progress.clone()).build());
    for path in ["/ingest", "/maybe"] {
        for second in ["multipart/form-data; boundary=b", "application/json"] {
            for payload in [Vec::new(), body(b"data")] {
                let response = client
                    .post(path)
                    .header("Content-Type", "multipart/form-data; boundary=b")
                    .header("content-type", second)
                    .body(payload)
                    .send();
                assert_eq!(response.status_code(), 400);
                assert!(response.text().contains("Multiple Content-Type"));
            }
        }
    }
    assert_eq!(progress.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn configured_limits_and_typed_errors_apply_during_field_consumption() {
    for (config, expected_status) in [
        (MultipartConfig::new().max_file_size(3), 413),
        (MultipartConfig::new().max_part_headers_size(24), 413),
        (MultipartConfig::new().max_part_headers(1), 400),
    ] {
        let client = TestClient::new(app(Progress::default()).state(config).build());
        let response = client
            .post("/ingest")
            .header("content-type", "multipart/form-data; boundary=b")
            .body(body(b"1234"))
            .send();
        assert_eq!(response.status_code(), expected_status);
    }

    let progress = Progress::default();
    let client = TestClient::new(
        app(progress.clone())
            .exception_handler::<MultipartExtractError, _>(|_, error| {
                Response::with_status(StatusCode::CONFLICT).body_text(format!("multipart: {error}"))
            })
            .build(),
    );
    let extraction_error = client
        .post("/ingest")
        .header(
            "content-type",
            "multipart/form-data; boundary=b; boundary=other",
        )
        .body(body(b"data"))
        .send();
    assert_eq!(extraction_error.status_code(), 409);
    assert_eq!(progress.calls.load(Ordering::SeqCst), 0);
    let mut truncated = HEADER.to_vec();
    truncated.extend_from_slice(b"incomplete");
    let during_handler = client
        .post("/ingest")
        .header("content-type", "multipart/form-data; boundary=b")
        .body(truncated)
        .send();
    assert_eq!(during_handler.status_code(), 409);
    assert!(during_handler.text().contains("unexpected end"));
    assert_eq!(progress.calls.load(Ordering::SeqCst), 1);
}
