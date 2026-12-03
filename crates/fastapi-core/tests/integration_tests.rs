//! Integration tests demonstrating the multi-component test framework.
//!
//! These tests verify that the full application stack works together:
//! - Parser -> Router -> Handler -> Response
//! - Middleware chain execution
//! - State management across requests
//! - Error propagation through layers

#![allow(unused_must_use, dead_code)]

use std::sync::Arc;

use fastapi_core::{
    App, BoxFuture, FixtureGuard, Handler, IntegrationTest, Method, Request, RequestContext,
    Response, ResponseBody, StatusCode, TestClient, TestFixture,
};

mod optional_upload_streams {
    use super::*;
    use fastapi_core::{Body, Json, RequestBodyStreamError, UploadFile};

    #[fastapi_macros::post("/optional-upload-stream")]
    async fn upload(file: Option<UploadFile>) -> Json<Option<usize>> {
        Json(file.map(|file| file.size()))
    }

    fn send(body: Body, content_type: Option<&str>) -> Response {
        let app = App::builder().route_entry(upload_route()).build();
        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut request = Request::new(Method::Post, "/optional-upload-stream");
        if let Some(content_type) = content_type {
            request
                .headers_mut()
                .insert("content-type", content_type.as_bytes().to_vec());
        }
        request.set_body(body);
        futures_executor::block_on(app.handle(&ctx, &mut request))
    }

    #[test]
    fn optional_file_macro_checks_streams_instead_of_trusting_zero_length_hints() {
        let absent = send(
            Body::streaming_with_size(asupersync::stream::iter([Ok(Vec::new())]), 0),
            None,
        );
        assert_eq!(absent.status(), StatusCode::OK);
        assert!(matches!(absent.body_ref(), ResponseBody::Bytes(bytes) if bytes == b"null"));

        let failed = send(
            Body::streaming_with_size(
                asupersync::stream::iter([Err(RequestBodyStreamError::Io("read failed".into()))]),
                0,
            ),
            None,
        );
        assert_eq!(failed.status(), StatusCode::BAD_REQUEST);
        let unexpected = send(
            Body::streaming_with_size(asupersync::stream::iter([Ok(b"actual body".to_vec())]), 0),
            None,
        );
        assert_eq!(unexpected.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[test]
    fn optional_file_macro_parses_nonempty_streams_and_preserves_multipart_failures() {
        const CONTENT_TYPE: &str = "multipart/form-data; boundary=b";
        let body = b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\nhello\r\n--b--\r\n";
        let chunks = std::iter::once(Ok(Vec::new()))
            .chain(body.chunks(3).map(|chunk| Ok(chunk.to_vec())))
            .collect::<Vec<_>>();
        let present = send(
            Body::streaming_with_size(asupersync::stream::iter(chunks), 0),
            Some(CONTENT_TYPE),
        );
        assert_eq!(present.status(), StatusCode::OK);
        assert!(matches!(present.body_ref(), ResponseBody::Bytes(bytes) if bytes == b"5"));

        let malformed = send(
            Body::streaming_with_size(asupersync::stream::iter([Ok(b"broken".to_vec())]), 0),
            Some(CONTENT_TYPE),
        );
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    }
}

// =============================================================================
// Test Fixtures
// =============================================================================

/// A simple fixture that tracks setup/teardown calls.
struct CounterFixture {
    setup_count: u32,
    request_count: u32,
}

impl TestFixture for CounterFixture {
    fn setup() -> Self {
        CounterFixture {
            setup_count: 1,
            request_count: 0,
        }
    }

    fn teardown(&mut self) {
        // Example: clean up any external resources here (DB rows, temp files, etc.).
        assert!(self.setup_count > 0, "Teardown called without setup");
    }
}

/// Fixture for tracking test user data.
struct UserFixture {
    user_id: i64,
    username: String,
}

impl TestFixture for UserFixture {
    fn setup() -> Self {
        // Example: create a user in a test database here.
        UserFixture {
            user_id: 42,
            username: "test_user".to_string(),
        }
    }

    fn teardown(&mut self) {
        // Example: delete the test user from the test database here.
    }
}

// =============================================================================
// Test Handlers
// =============================================================================

/// Handler wrapper that creates a response from a closure.
struct FnHandler<F: Fn() -> Response + Send + Sync>(F);

impl<F: Fn() -> Response + Send + Sync> Handler for FnHandler<F> {
    fn call<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a mut Request,
    ) -> BoxFuture<'a, Response> {
        let resp = (self.0)();
        Box::pin(async move { resp })
    }
}

// =============================================================================
// Integration Tests
// =============================================================================

#[test]
fn test_fixture_setup_and_teardown() {
    // Verify that fixtures are properly set up and torn down
    let guard = FixtureGuard::<CounterFixture>::new();
    assert_eq!(guard.setup_count, 1);
    assert_eq!(guard.request_count, 0);
    // Teardown happens on drop
}

#[test]
fn test_app_test_client_integration() {
    // Build a simple app with closures
    let app = App::builder()
        .route(
            "/hello",
            Method::Get,
            |_ctx: &RequestContext, _req: &mut Request| async {
                Response::ok().body(ResponseBody::Bytes(b"Hello, World!".to_vec()))
            },
        )
        .route(
            "/user",
            Method::Get,
            |_ctx: &RequestContext, _req: &mut Request| async {
                Response::json(&serde_json::json!({
                    "id": 42,
                    "name": "Test User"
                }))
                .unwrap()
            },
        )
        .build();

    // Create test client from Arc<App>
    let app = Arc::new(app);
    let client = app.clone().test_client();

    // Test GET request
    let response = client.get("/hello").send();
    response.assert_status(StatusCode::OK);
    assert_eq!(response.text(), "Hello, World!");

    // Test JSON response
    let response = client.get("/user").send();
    response.assert_status(StatusCode::OK);
    let json: serde_json::Value = response.json().unwrap();
    assert_eq!(json["id"], 42);
    assert_eq!(json["name"], "Test User");
}

#[test]
fn app_body_limit_applies_without_extractors_and_keeps_middleware() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for limit in [0, 4] {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&calls);
        let app = App::builder()
            .config(fastapi_core::AppConfig::new().max_body_size(limit))
            .middleware(
                fastapi_core::middleware::Cors::new().allow_origin("https://client.example"),
            )
            .post(
                "/upload/{id}",
                move |_: &RequestContext, _: &mut Request| {
                    handler_calls.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Response::ok())
                },
            )
            .build();
        let client = TestClient::new(app);

        for (size, status) in [(limit, 200), (limit + 1, 413)] {
            let response = client
                .post("/upload/7")
                .header_str("origin", "https://client.example")
                .body(vec![b'x'; size])
                .send();
            assert_eq!(response.status_code(), status, "limit={limit}, size={size}");
            assert_eq!(
                response.header_str("access-control-allow-origin"),
                Some("https://client.example"),
            );
            if status == 413 {
                let error: serde_json::Value = response.json().unwrap();
                assert!(error["detail"].as_str().unwrap().contains("body too large"));
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn app_body_limit_rejects_known_streams_through_exception_handlers() {
    let app = App::builder()
        .config(fastapi_core::AppConfig::new().max_body_size(4))
        .exception_handler(|_: &RequestContext, _: fastapi_core::HttpError| {
            Response::with_status(StatusCode::PAYLOAD_TOO_LARGE)
                .header("x-body-limit", b"custom".to_vec())
        })
        .post("/upload", |_: &RequestContext, _: &mut Request| {
            std::future::ready(Response::ok())
        })
        .build();
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    let mut request = Request::new(Method::Post, "/upload");
    request.set_body(fastapi_core::Body::streaming_with_size(
        asupersync::stream::iter([Ok(b"12345".to_vec())]),
        5,
    ));
    let response = futures_executor::block_on(app.handle(&ctx, &mut request));
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        response
            .headers()
            .iter()
            .any(|(name, value)| { name == "x-body-limit" && value == b"custom" })
    );
}

fn api_key_route(
    path: &str,
    request_config: Option<fastapi_core::ApiKeyConfig>,
) -> fastapi_core::RouteEntry {
    use fastapi_core::{ApiKey, FromRequest, IntoResponse, RouteEntry};

    RouteEntry::new_boxed(Method::Get, path, move |ctx, req| {
        if let Some(config) = &request_config {
            req.insert_extension(config.clone());
        }
        Box::pin(async move {
            match ApiKey::from_request(ctx, req).await {
                Ok(key) => Response::ok().body_text(key.into_key()),
                Err(error) => error.into_response(),
            }
        })
    })
}

#[test]
fn api_key_configured_sources_use_application_state_without_fallback() {
    use fastapi_core::ApiKeyConfig;

    for (config, path, header, value, expected) in [
        (
            ApiKeyConfig::header("X-Service-Key"),
            "/protected",
            "x-service-key",
            "  header-secret  ",
            "header-secret",
        ),
        (
            ApiKeyConfig::query("access_key"),
            "/protected?access%5Fkey=a%2Bb%3D%2F%25",
            "x-unrelated",
            "ignored",
            "a+b=/%",
        ),
        (
            ApiKeyConfig::cookie("session_key"),
            "/protected",
            "cookie",
            "other=ignored; session_key=opaque%2F+==; tail=ignored",
            "opaque%2F+==",
        ),
    ] {
        let client = TestClient::new(
            App::builder()
                .state(config)
                .route_entry(api_key_route("/protected", None))
                .build(),
        );
        let response = client
            .get(path)
            .header_str(header, value)
            .header_str("X-API-Key", "wrong-source-secret")
            .send();
        response.assert_status(StatusCode::OK);
        assert_eq!(response.text(), expected);

        let response = client
            .get("/protected")
            .header_str("X-API-Key", "wrong-source-secret")
            .send();
        response.assert_status(StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.json::<serde_json::Value>().unwrap(),
            serde_json::json!({"detail": "Not authenticated"}),
        );
    }
}

#[test]
fn api_key_request_configuration_overrides_state_for_only_that_request() {
    use fastapi_core::ApiKeyConfig;

    let client = TestClient::new(
        App::builder()
            .state(ApiKeyConfig::query("access_key"))
            .route_entry(api_key_route("/protected", None))
            .route_entry(api_key_route(
                "/override",
                Some(ApiKeyConfig::header("X-Route-Key")),
            ))
            .build(),
    );
    let response = client
        .get("/override?access_key=application-secret")
        .header_str("x-route-key", "request-secret")
        .send();
    response.assert_status(StatusCode::OK);
    assert_eq!(response.text(), "request-secret");
    client
        .get("/override?access_key=application-secret")
        .send()
        .assert_status(StatusCode::UNAUTHORIZED);
    let response = client
        .get("/protected?access_key=application-secret")
        .header_str("x-route-key", "request-secret")
        .send();
    response.assert_status(StatusCode::OK);
    assert_eq!(response.text(), "application-secret");
}

#[test]
fn api_key_default_header_and_empty_configured_credentials() {
    use fastapi_core::ApiKeyConfig;

    let client = TestClient::new(
        App::builder()
            .route_entry(api_key_route("/protected", None))
            .build(),
    );
    let response = client
        .get("/protected")
        .header_str("x-API-key", "default-secret")
        .send();
    response.assert_status(StatusCode::OK);
    assert_eq!(response.text(), "default-secret");
    client
        .get("/protected")
        .header("x-api-key", vec![0xff])
        .send()
        .assert_status(StatusCode::UNAUTHORIZED);

    for (config, path, header, value) in [
        (ApiKeyConfig::header("X-Key"), "/protected", "x-key", "  "),
        (
            ApiKeyConfig::query("access_key"),
            "/protected?access_key=",
            "x-unrelated",
            "ignored",
        ),
        (
            ApiKeyConfig::cookie("session_key"),
            "/protected",
            "cookie",
            "session_key= ; other=ignored",
        ),
    ] {
        let client = TestClient::new(
            App::builder()
                .state(config)
                .route_entry(api_key_route("/protected", None))
                .build(),
        );
        client
            .get(path)
            .header_str(header, value)
            .header_str("x-api-key", "wrong-source-secret")
            .send()
            .assert_status(StatusCode::UNAUTHORIZED);
    }
}

#[test]
fn test_integration_test_with_fixtures() {
    let app = Arc::new(
        App::builder()
            .route(
                "/user",
                Method::Get,
                |_ctx: &RequestContext, _req: &mut Request| async {
                    Response::json(&serde_json::json!({
                        "id": 42,
                        "name": "Test User"
                    }))
                    .unwrap()
                },
            )
            .build(),
    );

    IntegrationTest::new("User API Test", app)
        .with_fixture::<UserFixture>()
        .run(|ctx| {
            // Access fixture data
            let user_fixture = ctx.fixture::<UserFixture>().unwrap();
            assert_eq!(user_fixture.user_id, 42);
            assert_eq!(user_fixture.username, "test_user");

            // Make request
            let response = ctx.get("/user").send();
            response.assert_success();

            let json: serde_json::Value = response.json().unwrap();
            assert_eq!(json["id"], user_fixture.user_id);
        });
}

#[test]
fn test_full_request_lifecycle() {
    // Tests the complete flow: request -> routing -> handler -> response
    let app = Arc::new(
        App::builder()
            .route(
                "/hello",
                Method::Get,
                |_ctx: &RequestContext, _req: &mut Request| async {
                    Response::ok().body(ResponseBody::Bytes(b"Hello!".to_vec()))
                },
            )
            .route(
                "/error",
                Method::Get,
                |_ctx: &RequestContext, _req: &mut Request| async {
                    Response::with_status(StatusCode::BAD_REQUEST)
                        .body(ResponseBody::Bytes(b"Bad Request".to_vec()))
                },
            )
            .build(),
    );

    let client = TestClient::new(app);

    // Successful request
    let response = client.get("/hello").send();
    assert!(response.is_success());
    assert_eq!(response.status().as_u16(), 200);

    // Error response
    let response = client.get("/error").send();
    assert!(response.is_client_error());
    assert_eq!(response.status().as_u16(), 400);

    // Not found
    let response = client.get("/nonexistent").send();
    assert_eq!(response.status().as_u16(), 404);

    // Method not allowed
    let response = client.post("/hello").send();
    assert_eq!(response.status().as_u16(), 405);
}

#[test]
fn test_options_auto_handling() {
    let app = Arc::new(
        App::builder()
            .route(
                "/resource",
                Method::Get,
                |_ctx: &RequestContext, _req: &mut Request| async {
                    Response::ok().body(ResponseBody::Bytes(b"GET".to_vec()))
                },
            )
            .route(
                "/resource",
                Method::Post,
                |_ctx: &RequestContext, _req: &mut Request| async {
                    Response::ok().body(ResponseBody::Empty)
                },
            )
            .build(),
    );

    let client = TestClient::new(app);

    // OPTIONS should return 204 with Allow header
    let response = client.options("/resource").send();
    assert_eq!(response.status().as_u16(), 204);

    let allow = response.header_str("Allow").unwrap();
    assert!(allow.contains("GET"));
    assert!(allow.contains("POST"));
    assert!(allow.contains("OPTIONS"));
}

#[test]
fn test_parallel_test_isolation() {
    // Verify that tests with seeds are deterministic
    let app = Arc::new(
        App::builder()
            .route(
                "/hello",
                Method::Get,
                |_ctx: &RequestContext, _req: &mut Request| async {
                    Response::ok().body(ResponseBody::Bytes(b"Hello!".to_vec()))
                },
            )
            .build(),
    );

    // Create two clients with same seed
    let client1 = app.clone().test_client_with_seed(42);
    let client2 = app.clone().test_client_with_seed(42);

    // Both should have the same seed
    assert_eq!(client1.seed(), Some(42));
    assert_eq!(client2.seed(), Some(42));

    // Both should work correctly
    let r1 = client1.get("/hello").send();
    let r2 = client2.get("/hello").send();

    assert_eq!(r1.status().as_u16(), r2.status().as_u16());
    assert_eq!(r1.text(), r2.text());
}

#[test]
fn test_state_reset_between_tests() {
    let app = Arc::new(
        App::builder()
            .route(
                "/hello",
                Method::Get,
                |_ctx: &RequestContext, _req: &mut Request| async {
                    Response::ok().body(ResponseBody::Bytes(b"Hello!".to_vec()))
                },
            )
            .build(),
    );

    let client = TestClient::new(app);

    // Set a cookie
    let response = client.get("/hello").cookie("session", "test123").send();
    response.assert_success();

    // Clear state
    client.clear_cookies();
    client.clear_dependency_overrides();

    // Cookies should be cleared
    assert!(client.cookies().is_empty());
}

#[test]
fn test_integration_test_reset_hooks() {
    use std::sync::atomic::{AtomicBool, Ordering};

    static RESET_CALLED: AtomicBool = AtomicBool::new(false);

    let app = Arc::new(
        App::builder()
            .route(
                "/hello",
                Method::Get,
                |_ctx: &RequestContext, _req: &mut Request| async {
                    Response::ok().body(ResponseBody::Bytes(b"Hello!".to_vec()))
                },
            )
            .build(),
    );

    IntegrationTest::new("Reset Hook Test", app)
        .on_reset(|| {
            RESET_CALLED.store(true, Ordering::SeqCst);
        })
        .run(|ctx| {
            let response = ctx.get("/hello").send();
            response.assert_success();
        });

    // Verify reset hook was called
    assert!(RESET_CALLED.load(Ordering::SeqCst));
}

mod serde_enum_schemas {
    use fastapi_core::{App, Json, OpenApiConfig, TestClient};
    use fastapi_macros::{JsonSchema, post};
    use fastapi_openapi::JsonSchema as _;
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};

    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "snake_case", rename_all_fields = "camelCase")]
    enum ExternalMessage {
        NoContent,
        #[serde(rename = "message")]
        Text(String),
        Pair(u32, String),
        Record {
            user_id: u32,
            #[serde(default)]
            count: u32,
            #[serde(skip)]
            internal: bool,
        },
        #[serde(skip)]
        Hidden,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    struct EnumPayload {
        id: u32,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", rename_all = "kebab-case")]
    enum InternalMessage {
        NoContent,
        Record { id: u32 },
        Wrapped(EnumPayload),
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", content = "payload", rename_all = "camelCase")]
    enum AdjacentMessage {
        NoContent,
        Text(String),
        Pair(u32, String),
        Record { id: u32 },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(untagged)]
    enum UntaggedMessage {
        Number(u32),
        Any(Value),
        Pair(u32, String),
        Empty,
    }

    #[post("/enum-message")]
    async fn echo_enum(Json(message): Json<ExternalMessage>) -> Json<ExternalMessage> {
        Json(message)
    }

    fn round_trip<T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug>(
        value: T,
        expected: &Value,
    ) {
        assert_eq!(
            serde_json::from_value::<T>(expected.clone()).unwrap(),
            value
        );
        assert_eq!(&serde_json::to_value(value).unwrap(), expected);
    }

    #[test]
    fn serde_enum_schema_external_matches_requests_and_served_document() {
        let client = TestClient::new(
            App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(echo_enum_route())
                .build(),
        );
        let examples = [
            json!("no_content"),
            json!({"message": "hello"}),
            json!({"pair": [7, "seven"]}),
            json!({"record": {"userId": 7, "count": 0}}),
        ];
        for expected in &examples {
            let response = client.post("/enum-message").json(expected).send();
            assert_eq!(response.status_code(), 200);
            assert_eq!(response.json::<Value>().unwrap(), *expected);
        }
        assert_eq!(
            client
                .post("/enum-message")
                .json(&json!({"Hidden": null}))
                .send()
                .status_code(),
            422,
        );
        let document = client.get("/openapi.json").send().json::<Value>().unwrap();
        let schema = &document["components"]["schemas"]["ExternalMessage"];
        assert_eq!(schema["oneOf"].as_array().unwrap().len(), 4);
        assert_eq!(
            schema["oneOf"][0],
            json!({"type": "string", "enum": ["no_content"]})
        );
        assert_eq!(schema["oneOf"][1]["required"], json!(["message"]));
        assert_eq!(
            schema["oneOf"][1]["properties"]["message"]["type"],
            "string"
        );
        let tuple = &schema["oneOf"][2]["properties"]["pair"];
        assert_eq!(tuple["prefixItems"][0]["type"], "integer");
        assert_eq!(tuple["prefixItems"][1]["type"], "string");
        assert_eq!(tuple["minItems"], 2);
        assert_eq!(tuple["maxItems"], 2);
        let record = &schema["oneOf"][3]["properties"]["record"];
        assert_eq!(record["required"], json!(["userId"]));
        assert_eq!(record["properties"]["userId"]["type"], "integer");
        assert!(record["properties"].get("internal").is_none());
        assert_eq!(
            document["paths"]["/enum-message"]["post"]["requestBody"]["content"]["application/json"]
                ["schema"]["$ref"],
            "#/components/schemas/ExternalMessage",
        );
    }

    #[test]
    fn serde_enum_schema_internal_uses_literal_tag_and_flattened_payload() {
        round_trip(InternalMessage::NoContent, &json!({"kind": "no-content"}));
        round_trip(
            InternalMessage::Record { id: 7 },
            &json!({"kind": "record", "id": 7}),
        );
        round_trip(
            InternalMessage::Wrapped(EnumPayload { id: 8 }),
            &json!({"kind": "wrapped", "id": 8}),
        );
        let schema = serde_json::to_value(InternalMessage::schema()).unwrap();
        assert_eq!(
            schema["oneOf"][0]["properties"]["kind"]["enum"],
            json!(["no-content"])
        );
        assert_eq!(
            schema["oneOf"][1]["properties"]["kind"]["enum"],
            json!(["record"])
        );
        assert_eq!(schema["oneOf"][1]["properties"]["id"]["type"], "integer");
        assert_eq!(
            schema["oneOf"][2]["properties"]["kind"]["enum"],
            json!(["wrapped"])
        );
        assert_eq!(schema["oneOf"][2]["properties"]["id"]["type"], "integer");
        assert!(schema["oneOf"][2]["properties"].get("data").is_none());
    }

    #[test]
    fn serde_enum_schema_adjacent_keeps_configured_tag_and_content() {
        round_trip(AdjacentMessage::NoContent, &json!({"kind": "noContent"}));
        round_trip(
            AdjacentMessage::Text("hello".into()),
            &json!({"kind": "text", "payload": "hello"}),
        );
        round_trip(
            AdjacentMessage::Pair(7, "seven".into()),
            &json!({"kind": "pair", "payload": [7, "seven"]}),
        );
        round_trip(
            AdjacentMessage::Record { id: 7 },
            &json!({"kind": "record", "payload": {"id": 7}}),
        );
        let schema = serde_json::to_value(AdjacentMessage::schema()).unwrap();
        assert_eq!(schema["oneOf"][0]["required"], json!(["kind"]));
        assert!(schema["oneOf"][0]["properties"].get("payload").is_none());
        assert_eq!(schema["oneOf"][1]["required"], json!(["kind", "payload"]));
        assert_eq!(
            schema["oneOf"][1]["properties"]["kind"]["enum"],
            json!(["text"])
        );
        assert_eq!(
            schema["oneOf"][1]["properties"]["payload"]["type"],
            "string"
        );
        assert_eq!(
            schema["oneOf"][2]["properties"]["payload"]["prefixItems"][1]["type"],
            "string"
        );
    }

    #[test]
    fn serde_enum_schema_untagged_allows_overlapping_variants() {
        round_trip(UntaggedMessage::Number(7), &json!(7));
        assert!(serde_json::from_value::<UntaggedMessage>(json!(7)).is_ok());
        let schema = serde_json::to_value(UntaggedMessage::schema()).unwrap();
        assert!(schema.get("oneOf").is_none());
        assert_eq!(schema["anyOf"][0]["type"], "integer");
        assert_eq!(schema["anyOf"][1], true);
        assert_eq!(schema["anyOf"][2]["prefixItems"][0]["type"], "integer");
        assert_eq!(schema["anyOf"][3]["type"], "null");
    }
}
