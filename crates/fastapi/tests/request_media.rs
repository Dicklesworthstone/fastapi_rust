//! Content-Type must select one well-formed parser before any body is consumed.
#![cfg(feature = "testing")]
#![allow(clippy::unused_async)]

use fastapi_rust::core::{Body, RequestBodyStreamError};
use fastapi_rust::extract::{FormExtractError, FormExtractErrorKind, JsonConfig, JsonExtractError};
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

#[derive(Deserialize, JsonSchema)]
struct Input {
    value: u64,
}

#[post("/json")]
async fn json_input(body: Json<Input>) -> Json<u64> {
    Json(body.value)
}

#[post("/form")]
async fn form_input(body: Form<Input>) -> Json<u64> {
    Json(body.value)
}

#[post("/optional-json")]
async fn optional_json(body: Option<Json<Input>>) -> Json<bool> {
    Json(body.is_some())
}

#[post("/optional-form")]
async fn optional_form(body: Option<Form<Input>>) -> Json<bool> {
    Json(body.is_some())
}

fn app() -> App {
    App::builder()
        .route_entry(json_input_route())
        .route_entry(form_input_route())
        .route_entry(optional_json_route())
        .route_entry(optional_form_route())
        .build()
}

#[test]
fn complete_media_types_accept_case_suffixes_and_quoted_parameters() {
    let client = TestClient::new(app());
    for content_type in [
        "application/json",
        " Application/JSON ; charset=UTF-8 ",
        "application/problem+JSON; profile=\"a;b,c\"",
        "application/vnd.api+json; profile=\"a\\\"b\"",
        "application/json; ; charset=utf-8;",
    ] {
        let response = client
            .post("/json")
            .header_str("content-type", content_type)
            .body_str("{\"value\":7}")
            .send();
        assert_eq!(response.status(), StatusCode::OK, "{content_type}");
        assert_eq!(response.json::<u64>().unwrap(), 7);
    }
    let response = client
        .post("/form")
        .header_str(
            "content-type",
            "Application/X-Www-Form-Urlencoded; profile=\"a;b\"",
        )
        .body_str("value=9")
        .send();
    assert_eq!(response.json::<u64>().unwrap(), 9);
}

#[test]
fn malformed_fields_are_bad_requests_for_json_and_form() {
    let client = TestClient::new(app());
    for (path, media, body) in [
        ("/json", "application/json", "{\"value\":7}"),
        ("/form", "application/x-www-form-urlencoded", "value=7"),
    ] {
        for suffix in [
            "; charset",
            "; charset=",
            "; charset =utf-8",
            "; charset= utf-8",
            "; charset=\"unterminated",
            "; charset=\"utf-8\"junk",
            "; charset=utf-8; CHARSET=latin1",
            ", text/plain",
            "\r\nX-Evil: 1",
        ] {
            let response = client
                .post(path)
                .header_str("content-type", &format!("{media}{suffix}"))
                .body_str(body)
                .send();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{path}: {suffix:?}"
            );
        }
    }
    for value in [
        "application/a b+json",
        "application /json",
        "application/",
        "/json",
        "",
    ] {
        assert_eq!(
            client
                .post("/json")
                .header_str("content-type", value)
                .body_str("{\"value\":7}")
                .send()
                .status(),
            StatusCode::BAD_REQUEST,
            "{value:?}"
        );
    }
}

#[test]
fn valid_unsupported_media_keeps_415_and_custom_json_contracts() {
    let client = TestClient::new(app());
    for (path, body) in [("/json", "{\"value\":7}"), ("/form", "value=7")] {
        assert_eq!(
            client.post(path).body_str(body).send().status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(
            client
                .post(path)
                .header_str("content-type", "text/plain; charset=utf-8")
                .body_str(body)
                .send()
                .status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }
    let custom = TestClient::new(
        App::builder()
            .state(JsonConfig::new().content_type("text/custom-json; charset=utf-8"))
            .route_entry(json_input_route())
            .build(),
    );
    assert_eq!(
        custom
            .post("/json")
            .header_str("content-type", "Text/Custom-Json; profile=\"v1\"")
            .body_str("{\"value\":7}")
            .send()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        custom
            .post("/json")
            .header_str("content-type", "text/custom-json; broken")
            .body_str("{\"value\":7}")
            .send()
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[test]
fn optional_absence_does_not_hide_invalid_or_repeated_content_type() {
    let client = TestClient::new(app());
    for path in ["/optional-json", "/optional-form"] {
        assert!(!client.post(path).send().json::<bool>().unwrap());
        assert!(
            !client
                .post(path)
                .header_str("content-type", "text/plain")
                .send()
                .json::<bool>()
                .unwrap()
        );
        assert_eq!(
            client
                .post(path)
                .header_str("content-type", "application/json; broken")
                .send()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post(path)
                .header_str("content-type", "application/json")
                .header_str("Content-Type", "application/json")
                .send()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
}

struct CountReads(Arc<AtomicUsize>);

impl asupersync::stream::Stream for CountReads {
    type Item = Result<Vec<u8>, RequestBodyStreamError>;

    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Poll::Pending
    }
}

fn ready_response(app: &App, request: &mut Request) -> Response {
    let ctx = RequestContext::new(Cx::for_testing(), 1);
    match std::pin::pin!(app.handle(&ctx, request))
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(response) => response,
        Poll::Pending => panic!("invalid media must be rejected before polling the body"),
    }
}

#[test]
fn original_header_occurrences_reject_duplicates_in_both_transport_views_without_reads() {
    let app = app();
    for combined in [false, true] {
        for path in ["/json", "/form", "/optional-json", "/optional-form"] {
            let reads = Arc::new(AtomicUsize::new(0));
            let mut request = Request::new(Method::Post, path);
            request
                .headers_mut()
                .append("content-type", b"text/plain".to_vec());
            if combined {
                request.headers_mut().append_with_separator(
                    "Content-Type",
                    b"application/json".to_vec(),
                    b", ",
                );
            } else {
                request
                    .headers_mut()
                    .append("Content-Type", b"application/json".to_vec());
            }
            request.set_body(Body::streaming(CountReads(Arc::clone(&reads))));
            assert_eq!(
                ready_response(&app, &mut request).status(),
                StatusCode::BAD_REQUEST,
                "{path}"
            );
            assert_eq!(reads.load(Ordering::SeqCst), 0);
        }
    }
}

#[test]
fn malformed_content_type_preserves_exact_extractor_exception_dispatch() {
    let client = TestClient::new(
        App::builder()
            .exception_handler::<JsonExtractError, _>(|_, error| {
                assert!(matches!(error, JsonExtractError::InvalidContentType { .. }));
                Response::ok().body_text("json media handled")
            })
            .exception_handler::<FormExtractError, _>(|_, error| {
                assert!(matches!(
                    error.kind,
                    FormExtractErrorKind::InvalidContentType(_)
                ));
                Response::ok().body_text("form media handled")
            })
            .route_entry(optional_json_route())
            .route_entry(optional_form_route())
            .build(),
    );
    assert_eq!(
        client
            .post("/optional-json")
            .header_str("content-type", "application/json; broken")
            .send()
            .text(),
        "json media handled"
    );
    assert_eq!(
        client
            .post("/optional-form")
            .header_str("content-type", "application/x-www-form-urlencoded; broken")
            .send()
            .text(),
        "form media handled"
    );
}
