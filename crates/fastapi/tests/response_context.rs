//! Mutable response metadata shared by dependencies and typed route handlers.

#![deny(unreachable_code)]
#![allow(clippy::unused_async, clippy::result_large_err)]

use fastapi_rust::core::middleware::{BoxFuture, Middleware};
use fastapi_rust::core::{Redirect, SetCookie};
use fastapi_rust::prelude::*;
use fastapi_rust::testing::{TestClient, TestResponse};
use serde_json::{Value, json};

#[derive(Clone)]
struct RefreshSession;

impl FromDependency for RefreshSession {
    type Error = std::convert::Infallible;

    async fn from_dependency(
        ctx: &RequestContext,
        _req: &mut Request,
    ) -> Result<Self, Self::Error> {
        ctx.response().set_status(StatusCode::ACCEPTED);
        ctx.response().set_header("x-owner", b"dependency".to_vec());
        ctx.response()
            .append_header("x-order", b"dependency".to_vec());
        ctx.response()
            .set_cookie(SetCookie::new("session", "refreshed").http_only(true));
        Ok(Self)
    }
}

struct ObserveResponse;

impl Middleware for ObserveResponse {
    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            let status = response.status().as_u16().to_string();
            response.header("x-observed-status", status.into_bytes())
        })
    }
}

#[derive(Serialize, Deserialize, JsonSchema, Validate)]
struct Item {
    #[validate(range(min = 1))]
    quantity: u32,
}

#[post("/items", status_code = 201)]
async fn create_item(
    response: ResponseContext,
    _refresh: Depends<RefreshSession>,
    Json(item): Json<Item>,
) -> Json<Item> {
    assert_eq!(response.status(), Some(StatusCode::ACCEPTED));
    response.set_header("X-Owner", b"handler".to_vec());
    response.append_header("x-order", b"handler".to_vec());
    response.set_cookie(SetCookie::new("preferences", "dark"));
    Json(item)
}

#[post("/revive-body", status_code = 204)]
async fn revive_body(response: ResponseContext) -> Json<Item> {
    response.set_status(StatusCode::CREATED);
    Json(Item { quantity: 3 })
}

#[get("/bodyless/{status}")]
async fn bodyless(response: ResponseContext, Path(status): Path<u16>) -> Json<Item> {
    response.set_status(StatusCode::from_u16(status));
    Json(Item { quantity: 2 })
}

#[get("/headers")]
async fn edit_headers(response: ResponseContext) -> Json<Item> {
    response.set_header("Content-Type", b"application/vnd.example+json".to_vec());
    response.set_header("x-owner", b"first".to_vec());
    response.append_header("X-Owner", b"second".to_vec());
    response.remove_header("X-OWNER");
    response.append_header("x-owner", b"last".to_vec());
    response.set_header("invalid name", b"ignored".to_vec());
    response.set_header("x-sanitized", b"one\r\ntwo".to_vec());
    response.delete_cookie("obsolete");
    Json(Item { quantity: 1 })
}

#[get("/explicit", status_code = 201)]
async fn explicit_response(_response: ResponseContext) -> Result<Response, HttpError> {
    Ok(Response::ok()
        .set_cookie(SetCookie::new("explicit", "kept"))
        .body_text("explicit"))
}

#[get("/redirect", status_code = 201)]
async fn redirect(_response: ResponseContext) -> Redirect {
    Redirect::see_other("/items")
}

#[get("/file", status_code = 201)]
async fn file(_response: ResponseContext) -> FileResponse {
    FileResponse::new(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .content_type("application/toml")
}

struct CustomReply;

impl IntoResponse for CustomReply {
    fn into_response(self) -> Response {
        Response::with_status(StatusCode::from_u16(203)).body_text("custom")
    }
}

#[get("/custom", status_code = 201)]
async fn custom(_response: ResponseContext) -> CustomReply {
    CustomReply
}

#[get("/error", status_code = 201)]
async fn handler_error(_response: ResponseContext) -> Result<Json<Item>, HttpError> {
    Err(HttpError::forbidden())
}

#[get("/invalid-output", status_code = 201)]
async fn invalid_output(_response: ResponseContext) -> ValidatedResponse<Item> {
    ValidatedResponse::new(Item { quantity: 0 })
}

#[derive(JsonSchema)]
struct CannotSerialize;

impl Serialize for CannotSerialize {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom(
            "intentional serialization failure",
        ))
    }
}

#[get("/broken-json", status_code = 201)]
async fn broken_json(_response: ResponseContext) -> Json<CannotSerialize> {
    Json(CannotSerialize)
}

fn application() -> AppBuilder {
    App::builder()
        .dependency(RouterDependency::from_extractor::<Depends<RefreshSession>>())
        .middleware(ObserveResponse)
        .route_entry(create_item_route())
        .route_entry(revive_body_route())
        .route_entry(bodyless_route())
        .route_entry(edit_headers_route())
        .route_entry(explicit_response_route())
        .route_entry(redirect_route())
        .route_entry(file_route())
        .route_entry(custom_route())
        .route_entry(handler_error_route())
        .route_entry(invalid_output_route())
        .route_entry(broken_json_route())
}

fn header_values<'a>(response: &'a TestResponse, name: &str) -> Vec<&'a str> {
    response
        .headers()
        .iter()
        .filter(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| std::str::from_utf8(value).unwrap())
        .collect()
}

fn assert_no_dependency_metadata(response: &TestResponse) {
    assert!(header_values(response, "set-cookie").is_empty());
    assert!(header_values(response, "x-owner").is_empty());
    assert!(header_values(response, "x-order").is_empty());
}

#[test]
fn dependencies_and_handlers_share_metadata_before_response_middleware() {
    let client = TestClient::new(application().build());
    // Repeated requests must not reuse the prior request's consumed metadata.
    for quantity in [1, 2] {
        let response = client
            .post("/items")
            .json(&json!({"quantity": quantity}))
            .send();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({"quantity": quantity})
        );
        assert_eq!(response.header_str("x-observed-status"), Some("202"));
        assert_eq!(header_values(&response, "x-owner"), ["handler"]);
        assert_eq!(
            header_values(&response, "x-order"),
            ["dependency", "handler"]
        );
        let cookies = header_values(&response, "set-cookie");
        assert_eq!(cookies.len(), 2);
        assert!(cookies[0].starts_with("session=refreshed;"));
        assert!(cookies[0].contains("HttpOnly"));
        assert!(cookies[1].starts_with("preferences=dark"));
    }
}

#[test]
fn injected_status_precedes_route_default_before_body_suppression() {
    let client = TestClient::new(application().build());
    let response = client.post("/revive-body").send();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.json::<Value>().unwrap(), json!({"quantity": 3}));

    for status in [204, 205, 304] {
        let response = client.get(&format!("/bodyless/{status}")).send();
        assert_eq!(response.status().as_u16(), status);
        assert!(response.bytes().is_empty());
        assert_eq!(header_values(&response, "set-cookie").len(), 1);
    }
    let head = client.head("/headers").send();
    assert_eq!(head.status(), StatusCode::ACCEPTED);
    assert!(head.bytes().is_empty());
    assert_eq!(header_values(&head, "set-cookie").len(), 2);
}

#[test]
fn ordered_header_edits_preserve_cookies_and_existing_header_sanitization() {
    let client = TestClient::new(application().build());
    let response = client.get("/headers").send();
    assert_eq!(
        header_values(&response, "content-type"),
        ["application/vnd.example+json"]
    );
    assert_eq!(header_values(&response, "x-owner"), ["last"]);
    assert!(response.header("invalid name").is_none());
    assert_eq!(response.header_str("x-sanitized"), Some("onetwo"));
    let cookies = header_values(&response, "set-cookie");
    assert_eq!(cookies.len(), 2);
    assert!(cookies[1].starts_with("obsolete=;"));
    assert!(cookies[1].contains("Max-Age=0"));
}

#[test]
fn explicit_redirect_file_and_custom_responses_keep_their_own_metadata() {
    let client = TestClient::new(application().build());
    let explicit = client.get("/explicit").send();
    assert_eq!(explicit.status(), StatusCode::OK);
    assert_eq!(explicit.text(), "explicit");
    assert_eq!(header_values(&explicit, "set-cookie").len(), 1);
    assert!(header_values(&explicit, "set-cookie")[0].starts_with("explicit=kept"));
    assert!(explicit.header("x-order").is_none());

    let redirect = client.get("/redirect").send();
    assert_eq!(redirect.status(), StatusCode::SEE_OTHER);
    assert_eq!(redirect.header_str("location"), Some("/items"));
    assert_no_dependency_metadata(&redirect);

    let file = client.get("/file").send();
    assert_eq!(file.status(), StatusCode::OK);
    assert_eq!(file.header_str("content-type"), Some("application/toml"));
    assert!(file.text().contains("name = \"fastapi-rust\""));
    assert_no_dependency_metadata(&file);

    let custom = client.get("/custom").send();
    assert_eq!(custom.status().as_u16(), 203);
    assert_eq!(custom.text(), "custom");
    assert_no_dependency_metadata(&custom);
}

#[test]
fn extraction_handler_and_output_failures_do_not_inherit_success_metadata() {
    let client = TestClient::new(application().build());
    let invalid_input = client
        .post("/items")
        .json(&json!({"quantity": "bad"}))
        .send();
    assert_eq!(invalid_input.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_no_dependency_metadata(&invalid_input);

    for (path, expected) in [
        ("/error", StatusCode::FORBIDDEN),
        ("/invalid-output", StatusCode::INTERNAL_SERVER_ERROR),
        ("/broken-json", StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let response = client.get(path).send();
        assert_eq!(response.status(), expected, "{path}");
        assert_no_dependency_metadata(&response);
    }

    let custom = TestClient::new(
        application()
            .exception_handler::<ResponseValidationError, _>(|_, _| {
                Response::with_status(StatusCode::from_u16(409)).body_text("invalid output")
            })
            .build(),
    );
    let response = custom.get("/invalid-output").send();
    assert_eq!(response.status().as_u16(), 409);
    assert_eq!(response.text(), "invalid output");
    assert_no_dependency_metadata(&response);

    let denied = TestClient::new(
        application()
            .dependency(RouterDependency::new("deny", |_, _| async {
                Err(Response::with_status(StatusCode::UNAUTHORIZED))
            }))
            .build(),
    );
    let response = denied.post("/items").json(&json!({"quantity": 1})).send();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_no_dependency_metadata(&response);
}

#[test]
fn injected_response_metadata_adds_no_request_parameters_or_dynamic_openapi_statuses() {
    let app = application()
        .openapi(fastapi_rust::OpenApiConfig::new())
        .build();
    let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
    let client = TestClient::new(app);
    let served = client.get("/openapi.json").send().json::<Value>().unwrap();
    assert_eq!(served, exported);
    let operation = &served["paths"]["/items"]["post"];
    assert!(
        operation
            .get("parameters")
            .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
    );
    assert!(operation["responses"].get("201").is_some());
    assert!(operation["responses"].get("202").is_none());
    let schema = &operation["responses"]["201"]["content"]["application/json"]["schema"];
    let reference = schema["$ref"].as_str().unwrap();
    assert!(
        served
            .pointer(reference.strip_prefix('#').unwrap())
            .is_some()
    );
    let no_input = &served["paths"]["/revive-body"]["post"];
    assert!(no_input.get("requestBody").is_none());
    assert!(no_input["responses"].get("422").is_none());
}

mod ndjson_streaming {
    use super::*;
    use asupersync::stream::{self, StreamExt};

    // Serialize is sufficient: the streamed representation is not one JSON
    // document, so its OpenAPI schema must not pretend to be Record or Vec<Record>.
    #[derive(Serialize)]
    struct Record {
        id: u64,
        text: &'static str,
    }

    fn reply() -> NdjsonResponse<Record> {
        NdjsonResponse::new(
            stream::iter([
                Record {
                    id: 1,
                    text: "one\ntwo\r\n",
                },
                Record {
                    id: u64::MAX,
                    text: "last",
                },
            ])
            .then(|record| async move { record }),
        )
    }

    #[get("/records")]
    async fn records() -> NdjsonResponse<Record> {
        reply()
    }

    #[get("/maybe-records/{allowed}")]
    async fn maybe_records(Path(allowed): Path<bool>) -> Result<NdjsonResponse<Record>, HttpError> {
        if allowed {
            Ok(reply())
        } else {
            Err(HttpError::forbidden())
        }
    }

    #[get("/empty-records")]
    async fn empty_records() -> NdjsonResponse<Record> {
        NdjsonResponse::new(stream::iter(Vec::<Record>::new()))
    }

    #[get("/head-records")]
    async fn head_records() -> NdjsonResponse<Record> {
        NdjsonResponse::new(stream::iter(std::iter::once_with(|| -> Record {
            panic!("HEAD must not poll the NDJSON source");
        })))
    }

    #[get("/failed-records")]
    async fn failed_records() -> NdjsonResponse<Record> {
        NdjsonResponse::try_new(stream::iter([
            Ok(Record {
                id: 1,
                text: "before failure",
            }),
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "query interrupted",
            )),
        ]))
    }

    fn app() -> App {
        App::builder()
            .dependency(RouterDependency::from_extractor::<Depends<RefreshSession>>())
            .route_entry(records_route())
            .route_entry(maybe_records_route())
            .route_entry(empty_records_route())
            .route_entry(head_records_route())
            .route_entry(failed_records_route())
            .openapi(fastapi_rust::OpenApiConfig::new())
            .build()
    }

    #[test]
    fn typed_ndjson_and_result_preserve_exact_lines_and_response_metadata() {
        let client = TestClient::new(app());
        for path in ["/records", "/maybe-records/true"] {
            let response = client.get(path).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.header_str("content-type"),
                Some("application/x-ndjson")
            );
            assert_eq!(response.header_str("cache-control"), Some("no-cache"));
            assert_eq!(response.header_str("x-accel-buffering"), Some("no"));
            assert_eq!(
                response.bytes(),
                b"{\"id\":1,\"text\":\"one\\ntwo\\r\\n\"}\n{\"id\":18446744073709551615,\"text\":\"last\"}\n"
            );
            assert_no_dependency_metadata(&response);
        }
        let denied = client.get("/maybe-records/false").send();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert_no_dependency_metadata(&denied);
        for response in [
            client.get("/empty-records").send(),
            client.head("/head-records").send(),
        ] {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.header_str("content-type"),
                Some("application/x-ndjson")
            );
            assert!(response.bytes().is_empty());
        }
        assert!(matches!(
            client.get("/failed-records").try_send(),
            Err(StreamError::Io(error))
                if error.kind() == std::io::ErrorKind::BrokenPipe && error.to_string() == "query interrupted"
        ));
    }

    #[test]
    fn typed_ndjson_openapi_documents_line_stream_in_plain_and_result_routes() {
        let app = app();
        let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
        let client = TestClient::new(app);
        let served = client.get("/openapi.json").send().json::<Value>().unwrap();
        assert_eq!(served, exported);
        for path in [
            "/records",
            "/maybe-records/{allowed}",
            "/empty-records",
            "/head-records",
            "/failed-records",
        ] {
            let content = served["paths"][path]["get"]["responses"]["200"]["content"]
                .as_object()
                .unwrap();
            assert_eq!(content.len(), 1);
            let schema = &content["application/x-ndjson"]["schema"];
            assert_eq!(schema["type"], "string");
            assert!(schema.get("items").is_none());
            assert!(schema.get("$ref").is_none());
            assert!(content.get("application/json").is_none());
        }
    }
}

mod server_sent_events {
    use super::*;
    use asupersync::stream::{self, StreamExt};

    const WIRE: &[u8] =
        b": greeting\n: data: hidden\n\nevent: update\nid: 1\ndata: hello\ndata: world\ndata: \n\n";

    fn reply() -> SseResponse {
        // The async adapter's future is not Unpin. The public response must
        // accept it without exposing its concrete type in the handler signature.
        let source = stream::iter(vec![
            SseEvent::comment("greeting\rdata: hidden"),
            SseEvent::new("hello\r\nworld\n")
                .event_type("update")
                .id("1"),
        ])
        .then(|event| async move { event });
        SseResponse::with_config(source, SseConfig::new().disable_keep_alive())
    }

    #[get("/events")]
    async fn events() -> SseResponse {
        reply()
    }

    #[get("/maybe-events/{allowed}")]
    async fn maybe_events(Path(allowed): Path<bool>) -> Result<SseResponse, HttpError> {
        if allowed {
            Ok(reply())
        } else {
            Err(HttpError::forbidden())
        }
    }

    #[get("/head-events")]
    async fn head_events() -> SseResponse {
        SseResponse::new(stream::iter(std::iter::once_with(|| -> SseEvent {
            panic!("HEAD must not poll the SSE producer");
        })))
    }

    fn app() -> App {
        App::builder()
            .dependency(RouterDependency::from_extractor::<Depends<RefreshSession>>())
            .route_entry(events_route())
            .route_entry(maybe_events_route())
            .route_entry(head_events_route())
            .openapi(fastapi_rust::OpenApiConfig::new())
            .build()
    }

    #[test]
    fn typed_sse_and_result_preserve_wire_headers_and_error_semantics() {
        let client = TestClient::new(app());
        for path in ["/events", "/maybe-events/true"] {
            let response = client.get(path).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.header_str("content-type"),
                Some("text/event-stream")
            );
            assert_eq!(response.header_str("cache-control"), Some("no-cache"));
            assert_eq!(response.header_str("x-accel-buffering"), Some("no"));
            assert!(response.header("connection").is_none());
            assert_eq!(response.bytes(), WIRE);
            assert_no_dependency_metadata(&response);
        }
        let forbidden = client.get("/maybe-events/false").send();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        assert_ne!(
            forbidden.header_str("content-type"),
            Some("text/event-stream")
        );
        assert_no_dependency_metadata(&forbidden);
        let head = client.head("/head-events").send();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.header_str("content-type"), Some("text/event-stream"));
        assert!(head.bytes().is_empty());
    }

    #[test]
    fn typed_sse_openapi_matches_served_event_stream_for_plain_and_result_handlers() {
        let app = app();
        let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
        let client = TestClient::new(app);
        let served = client.get("/openapi.json").send().json::<Value>().unwrap();
        assert_eq!(served, exported);
        for path in ["/events", "/maybe-events/{allowed}", "/head-events"] {
            let response = &served["paths"][path]["get"]["responses"]["200"];
            let content = response["content"].as_object().unwrap();
            assert_eq!(content.len(), 1);
            assert_eq!(content["text/event-stream"]["schema"]["type"], "string");
            assert!(content.get("application/json").is_none());
        }
    }
}
