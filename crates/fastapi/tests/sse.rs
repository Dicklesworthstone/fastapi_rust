//! Public SSE routing, wire metadata, body errors, and request finalization.

#![allow(clippy::unused_async)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{BackgroundTasks, OpenApiConfig};
use serde_json::Value;
use std::io;
use std::sync::{Arc, Mutex};

#[get("/events")]
async fn events() -> SseResponse {
    SseResponse::from_events([
        SseEvent::comment("connected"),
        SseEvent::new("first\r\nsecond\n")
            .event_type("update")
            .id("42")
            .retry_ms(5_000),
        SseEvent::message("done"),
    ])
}

#[get("/explicit", status_code = 201)]
async fn explicit(response: ResponseContext) -> SseResponse {
    response.set_status(StatusCode::NO_CONTENT);
    response.set_header("content-type", b"application/json".to_vec());
    response.set_header("x-staged", b"unused".to_vec());
    SseResponse::from_events([SseEvent::message("still an event")])
}

#[get("/invalid")]
async fn invalid_event() -> SseResponse {
    SseResponse::from_events([SseEvent::new("safe").id("42\nevent: injected")])
}

type Trace = Arc<Mutex<Vec<&'static str>>>;

struct TracedEvents {
    trace: Trace,
    next: usize,
    fail: bool,
}

impl Iterator for TracedEvents {
    type Item = Result<SseEvent, io::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let index = self.next;
        self.next += 1;
        if index == 1 && self.fail {
            self.trace.lock().unwrap().push("error");
            Some(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "event source disconnected",
            )))
        } else if index < 2 {
            self.trace.lock().unwrap().push("body");
            Some(Ok(SseEvent::new(index.to_string())))
        } else {
            self.trace.lock().unwrap().push("eof");
            None
        }
    }
}

impl Drop for TracedEvents {
    fn drop(&mut self) {
        self.trace.lock().unwrap().push("producer dropped");
    }
}

#[get("/trace/{fail}")]
async fn traced(
    context: &RequestContext,
    trace: State<Trace>,
    Path(fail): Path<u8>,
    background: BackgroundTasks,
) -> SseResponse {
    let cleanup_trace = Arc::clone(&trace.0);
    context.cleanup_stack().push(Box::new(move || {
        Box::pin(async move {
            cleanup_trace.lock().unwrap().push("cleanup");
        })
    }));
    let background_trace = Arc::clone(&trace.0);
    background.add(move || {
        background_trace.lock().unwrap().push("background");
    });
    SseResponse::from_events(TracedEvents {
        trace: Arc::clone(&trace.0),
        next: 0,
        fail: fail != 0,
    })
}

fn client(trace: Trace) -> TestClient<App> {
    TestClient::new(
        App::builder()
            .state(trace)
            .openapi(OpenApiConfig::new())
            .route_entry(events_route())
            .route_entry(explicit_route())
            .route_entry(invalid_event_route())
            .route_entry(traced_route())
            .build(),
    )
}

#[test]
fn typed_sse_routes_expose_complete_event_frames_and_matching_openapi() {
    let client = client(Trace::default());
    let response = client.get("/events").send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.header_str("content-type"),
        Some("text/event-stream")
    );
    assert_eq!(response.header_str("cache-control"), Some("no-cache"));
    assert_eq!(response.header_str("x-accel-buffering"), Some("no"));
    assert_eq!(response.header_str("connection"), None);
    assert_eq!(
        response.text(),
        ": connected\n\nevent: update\nid: 42\nretry: 5000\ndata: first\ndata: second\ndata: \n\ndata: done\n\n"
    );

    let schema: Value = client.get("/openapi.json").send().json().unwrap();
    let success = &schema["paths"]["/events"]["get"]["responses"]["200"];
    assert_eq!(
        success["content"]["text/event-stream"]["schema"]["type"],
        "string"
    );
    assert!(success["content"].get("application/json").is_none());
}

#[test]
fn explicit_sse_status_and_headers_survive_route_defaults_and_staged_metadata() {
    let response = client(Trace::default()).get("/explicit").send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.header_str("content-type"),
        Some("text/event-stream")
    );
    assert_eq!(response.header_str("x-staged"), None);
    assert_eq!(response.text(), "data: still an event\n\n");
}

#[test]
fn event_metadata_is_sanitized_without_injecting_fields() {
    let response = client(Trace::default()).get("/invalid").send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text(), "id: 42event: injected\ndata: safe\n\n");
    assert_eq!(
        SseEvent::new("safe")
            .id("42\nevent: injected")
            .try_to_bytes(),
        Err(fastapi_rust::SseEventError::InvalidId)
    );
}

#[test]
fn successful_sse_finishes_producer_before_background_work_and_cleanup() {
    let trace = Trace::default();
    let response = client(Arc::clone(&trace)).get("/trace/0").send();
    assert_eq!(response.text(), "data: 0\n\ndata: 1\n\n");
    assert_eq!(
        *trace.lock().unwrap(),
        [
            "body",
            "body",
            "eof",
            "producer dropped",
            "background",
            "cleanup"
        ]
    );
}

#[test]
fn failed_sse_discards_success_work_and_cleans_up_after_producer_drop() {
    let trace = Trace::default();
    let result = client(Arc::clone(&trace)).get("/trace/1").try_send();
    assert!(
        matches!(result, Err(StreamError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof)
    );
    assert_eq!(
        *trace.lock().unwrap(),
        ["body", "error", "producer dropped", "cleanup"]
    );
}

#[test]
fn head_sse_drops_source_without_polling_and_finishes_request_cleanup() {
    let trace = Trace::default();
    let response = client(Arc::clone(&trace)).head("/trace/0").send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.header_str("content-type"),
        Some("text/event-stream")
    );
    assert!(response.bytes().is_empty());
    assert_eq!(
        *trace.lock().unwrap(),
        ["producer dropped", "background", "cleanup"]
    );
}
