//! End-to-end coverage of the proc-macro route path as a *consumer* sees it:
//! `use fastapi_rust::prelude::*`, `#[get]`/`#[post]` handlers taking `&Cx`
//! and extractors, returning `Json<T>`, registered via the generated
//! `<name>_route()` entries, and exercised through `TestClient`.
//!
//! This is the README's headline example. It guards three things that were
//! broken together before 0.4.3: macro expansions resolving `fastapi_core::`
//! paths through the facade, `Json<T>` as a response type, and handler
//! futures being allowed to borrow the request for the call's duration.

// Optional extractors have Infallible errors; their generated wrappers must
// also compile cleanly for consumers that deny unreachable code.
#![deny(unreachable_code)]
// The handlers below intentionally mirror the README signatures (`async fn` that may
// not await, `Result<_, HttpError>`), so the pedantic lints about them are noise here.
#![allow(clippy::unused_async, clippy::result_large_err)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{PathParams, ResponseBody};
use std::sync::{Arc, Mutex};

mod cors_policy {
    use super::*;
    use fastapi_rust::testing::TestResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[post("/cors-change")]
    async fn change(
        State(calls): State<Arc<AtomicUsize>>,
        response: ResponseContext,
    ) -> Json<usize> {
        let calls = calls.fetch_add(1, Ordering::SeqCst) + 1;
        response.set_header("Vary", b"Accept-Encoding".to_vec());
        response.set_header("X-Shared", b"shared".to_vec());
        response.set_header("X-Parent", b"parent".to_vec());
        response.set_header("X-Child", b"child".to_vec());
        // CORS must replace stale grants, including when a disallowed ordinary
        // request still invokes this handler and injects response metadata.
        response.append_header("Access-Control-Allow-Origin", b"*".to_vec());
        response.append_header("Access-Control-Allow-Credentials", b"true".to_vec());
        response.append_header(
            "Access-Control-Expose-Headers",
            b"X-Parent, X-Child".to_vec(),
        );
        Json(calls)
    }

    fn tokens(response: &TestResponse, name: &str) -> Vec<String> {
        let mut values: Vec<_> = response
            .headers()
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .flat_map(|(_, value)| std::str::from_utf8(value).unwrap().split(','))
            .map(|value| value.trim().to_ascii_lowercase())
            .collect();
        values.sort();
        values
    }

    fn singleton(response: &TestResponse, name: &str, expected: Option<&str>) {
        let values: Vec<_> = response
            .headers()
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| std::str::from_utf8(value).unwrap())
            .collect();
        assert_eq!(values, expected.into_iter().collect::<Vec<_>>(), "{name}");
    }

    #[test]
    fn regex_preflights_authorize_requested_headers_without_invoking_typed_handlers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&calls))
                .middleware(
                    Cors::new()
                        .allow_origin_regex(r"https://[a-z0-9-]+\.example\.com")
                        .allow_credentials(true)
                        .allow_methods([Method::Post])
                        .allow_headers(["*"]),
                )
                .route_entry(change_route())
                .build(),
        );
        let origin = "https://tenant-7.example.com";
        let preflight = client
            .options("/cors-change")
            .header("Origin", origin)
            .header("Access-Control-Request-Method", "POST")
            .header("Access-Control-Request-Headers", "Authorization, X-Trace")
            .header("access-control-request-headers", "x-trace, Content-Type")
            .send();
        assert_eq!(preflight.status_code(), 204);
        assert!(preflight.bytes().is_empty());
        singleton(&preflight, "access-control-allow-origin", Some(origin));
        singleton(&preflight, "access-control-allow-credentials", Some("true"));
        assert_eq!(
            tokens(&preflight, "access-control-allow-headers"),
            ["authorization", "content-type", "x-trace"]
        );
        assert_eq!(tokens(&preflight, "access-control-allow-methods"), ["post"]);
        assert_eq!(
            tokens(&preflight, "vary"),
            [
                "access-control-request-headers",
                "access-control-request-method",
                "origin"
            ]
        );

        for (origin, method, headers, status) in [
            (
                "https://tenant-7.example.com.evil",
                "POST",
                "Authorization",
                403,
            ),
            (origin, "DELETE", "Authorization", 403),
            (origin, "POST, GET", "Authorization", 400),
            (origin, "POST", "bad header", 400),
            (
                "https://tenant-7.example.com/path",
                "POST",
                "Authorization",
                400,
            ),
        ] {
            let response = client
                .options("/cors-change")
                .header("origin", origin)
                .header("access-control-request-method", method)
                .header("access-control-request-headers", headers)
                .send();
            assert_eq!(response.status_code(), status);
            singleton(&response, "access-control-allow-origin", None);
            assert_eq!(response.header_str("cache-control"), Some("no-store"));
        }
        let repeated = client
            .options("/cors-change")
            .header("Origin", origin)
            .header("origin", origin)
            .header("Access-Control-Request-Method", "POST")
            .send();
        assert_eq!(repeated.status_code(), 400);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let response = client
            .post("/cors-change")
            .header("Origin", origin)
            .header("Authorization", "Bearer access-token")
            .send();
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.json::<usize>().unwrap(), 1);
        singleton(&response, "access-control-allow-origin", Some(origin));
        singleton(&response, "access-control-allow-credentials", Some("true"));
        assert_eq!(tokens(&response, "vary"), ["accept-encoding", "origin"]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn mounted_policies_intersect_actual_response_grants_and_preserve_ordinary_requests() {
        for (parent_credentials, child_credentials) in [(true, true), (true, false), (false, true)]
        {
            let calls = Arc::new(AtomicUsize::new(0));
            let child = App::builder()
                .state(Arc::clone(&calls))
                .middleware(
                    Cors::new()
                        .allow_origin("https://app.example")
                        .allow_origin("https://child-only.example")
                        .allow_credentials(child_credentials)
                        .expose_headers(["x-shared", "X-Child"]),
                )
                .route_entry(change_route())
                .build();
            let client = TestClient::new(
                App::builder()
                    .middleware(
                        Cors::new()
                            .allow_origin("https://app.example")
                            .allow_origin("https://parent-only.example")
                            .allow_credentials(parent_credentials)
                            .allow_headers(["*"])
                            .expose_headers(["X-Shared", "X-Parent"]),
                    )
                    .mount("/api", child)
                    .build(),
            );

            // The first entered policy answers a preflight at its own scope.
            let preflight = client
                .options("/api/cors-change")
                .header("Origin", "https://parent-only.example")
                .header("Access-Control-Request-Method", "POST")
                .header("Access-Control-Request-Headers", "Authorization")
                .send();
            assert_eq!(preflight.status_code(), 204);
            assert_eq!(calls.load(Ordering::SeqCst), 0);

            let accepted = client
                .post("/api/cors-change")
                .header("Origin", "https://app.example")
                .send();
            assert_eq!(accepted.status_code(), 200);
            assert_eq!(accepted.json::<usize>().unwrap(), 1);
            singleton(
                &accepted,
                "access-control-allow-origin",
                Some("https://app.example"),
            );
            singleton(
                &accepted,
                "access-control-allow-credentials",
                (parent_credentials && child_credentials).then_some("true"),
            );
            singleton(&accepted, "access-control-expose-headers", Some("x-shared"));
            assert_eq!(tokens(&accepted, "vary"), ["accept-encoding", "origin"]);

            for (index, origin) in ["https://parent-only.example", "https://child-only.example"]
                .into_iter()
                .enumerate()
            {
                let denied = client
                    .post("/api/cors-change")
                    .header("Origin", origin)
                    .send();
                assert_eq!(denied.status_code(), 200);
                assert_eq!(denied.json::<usize>().unwrap(), index + 2);
                singleton(&denied, "access-control-allow-origin", None);
                singleton(&denied, "access-control-allow-credentials", None);
                singleton(&denied, "access-control-expose-headers", None);
                assert_eq!(tokens(&denied, "vary"), ["accept-encoding", "origin"]);
            }
            assert_eq!(calls.load(Ordering::SeqCst), 3);
        }
    }
}

mod csrf_rotation {
    use super::*;
    use fastapi_rust::middleware::{CsrfConfig, CsrfMiddleware, CsrfToken};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[get("/csrf-form")]
    async fn form(request: &Request) -> Json<String> {
        Json(
            request
                .get_extension::<CsrfToken>()
                .unwrap()
                .as_str()
                .to_owned(),
        )
    }

    #[post("/csrf-change")]
    async fn change(request: &Request, State(calls): State<Arc<AtomicUsize>>) -> Json<String> {
        calls.fetch_add(1, Ordering::SeqCst);
        Json(
            request
                .get_extension::<CsrfToken>()
                .unwrap()
                .as_str()
                .to_owned(),
        )
    }

    fn client(calls: &Arc<AtomicUsize>, rotate: bool) -> TestClient<App> {
        TestClient::new(
            App::builder()
                .state(Arc::clone(calls))
                .middleware(CsrfMiddleware::with_config(
                    CsrfConfig::new().production(false).rotate_token(rotate),
                ))
                .route_entry(form_route())
                .route_entry(change_route())
                .build(),
        )
    }

    #[test]
    fn client_follows_rotated_cookie_through_typed_state_changing_requests() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = client(&calls, true);
        let first = client.get("/csrf-form").send().json::<String>().unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(client.cookies().get("csrf_token"), Some(first.as_str()));

        let accepted = client
            .post("/csrf-change")
            .header("x-csrf-token", &first)
            .send();
        assert_eq!(accepted.status_code(), 200);
        let second = accepted.json::<String>().unwrap();
        assert_ne!(second, first);
        assert_eq!(client.cookies().get("csrf_token"), Some(second.as_str()));
        assert_eq!(
            accepted.header_str("set-cookie"),
            Some(format!("csrf_token={second}; Path=/; SameSite=Strict").as_str())
        );

        // Once the browser has replaced its cookie, an older form/header must
        // fail without calling the state-changing handler or rotating again.
        let stale = client
            .post("/csrf-change")
            .header("x-csrf-token", &first)
            .send();
        assert_eq!(stale.status_code(), 403);
        assert_eq!(stale.header_str("set-cookie"), None);
        assert_eq!(client.cookies().get("csrf_token"), Some(second.as_str()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let next = client
            .post("/csrf-change")
            .header("x-csrf-token", &second)
            .send();
        assert_eq!(next.status_code(), 200);
        let third = next.json::<String>().unwrap();
        assert_ne!(third, second);
        assert_eq!(client.cookies().get("csrf_token"), Some(third.as_str()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn default_policy_keeps_a_valid_token_and_repairs_an_empty_cookie() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = client(&calls, false);
        client.cookies().set("csrf_token", "");
        let issued = client.get("/csrf-form").send();
        assert_eq!(issued.status_code(), 200);
        let token = issued.json::<String>().unwrap();
        assert_eq!(token.len(), 64);
        assert!(issued.header_str("set-cookie").is_some());

        let unchanged = client.get("/csrf-form").send();
        assert_eq!(unchanged.json::<String>().unwrap(), token);
        assert_eq!(unchanged.header_str("set-cookie"), None);
        let changed = client
            .post("/csrf-change")
            .header("x-csrf-token", &token)
            .send();
        assert_eq!(changed.status_code(), 200);
        assert_eq!(changed.json::<String>().unwrap(), token);
        assert_eq!(changed.header_str("set-cookie"), None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn duplicate_tokens_never_reach_a_typed_state_changing_handler() {
        let calls = Arc::new(AtomicUsize::new(0));
        for fields in [
            vec![
                ("cookie", "csrf_token=valid; csrf_token=other"),
                ("x-csrf-token", "valid"),
            ],
            vec![
                ("cookie", "csrf_token=valid"),
                ("cookie", "csrf_token=valid"),
                ("x-csrf-token", "valid"),
            ],
            vec![
                ("cookie", "csrf_token=valid"),
                ("x-csrf-token", "other"),
                ("X-CSRF-Token", "valid"),
            ],
        ] {
            let client = client(&calls, true);
            let mut request = client.post("/csrf-change");
            for (name, value) in fields {
                request = request.header(name, value);
            }
            let response = request.send();
            assert_eq!(response.status_code(), 403);
            assert_eq!(response.header_str("set-cookie"), None);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

mod digest_request_targets {
    use super::*;
    use fastapi_rust::core::DigestAuth;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const REALM: &str = "testrealm@host.com";
    const NONCE: &str = "dcd98b7102dd2f0e8b11d0f600bfb0c093";
    const PASSWORD: &str = "Circle Of Life";
    const RFC_TARGET: &str = "/dir/index.html";
    const RFC_RESPONSE: &str = "6629fae49393a05397450978507c4ef1";
    const PUBLIC_TARGET: &str = "/api/dir/index%2Ehtml?tag=a&tag=b&next=%2F";
    // Independent hashlib vector using the RFC 2617 credentials and PUBLIC_TARGET.
    const PUBLIC_RESPONSE: &str = "03637d5ecbdffc2da9d65c93a57d92f0";

    fn authorization(uri: &str, response: &str) -> String {
        format!(
            r#"Digest username="Mufasa", realm="{REALM}", nonce="{NONCE}", uri="{uri}", qop=auth, nc=00000001, cnonce="0a4f113b", response="{response}""#
        )
    }

    #[get("/dir/index.html")]
    async fn document(
        credential: DigestAuth,
        State(calls): State<Arc<AtomicUsize>>,
        request: &Request,
    ) -> Result<Json<Value>, HttpError> {
        calls.fetch_add(1, Ordering::SeqCst);
        if !credential
            .verify_for_request(request, REALM, NONCE, PASSWORD)
            .map_err(|_| HttpError::unauthorized())?
        {
            return Err(HttpError::unauthorized());
        }
        Ok(Json(json!({
            "path": request.path(),
            "target": request.raw_target(),
            "query": request.query(),
            "root": request.root_path(),
        })))
    }

    #[get("/optional")]
    async fn optional(
        credential: Option<DigestAuth>,
        State(calls): State<Arc<AtomicUsize>>,
    ) -> Json<bool> {
        calls.fetch_add(1, Ordering::SeqCst);
        Json(credential.is_some())
    }

    fn client(calls: &Arc<AtomicUsize>) -> TestClient<App> {
        let child = App::builder()
            .state(Arc::clone(calls))
            .route_entry(document_route())
            .build();
        TestClient::new(
            App::builder()
                .state(Arc::clone(calls))
                .route_entry(document_route())
                .route_entry(optional_route())
                .mount("/api", child)
                .build(),
        )
    }

    #[test]
    fn typed_digest_verifies_the_rfc_response_and_an_explicitly_empty_query() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = client(&calls);
        for (target, digest, query) in [
            (RFC_TARGET, RFC_RESPONSE, Value::Null),
            (
                "/dir/index.html?",
                "9bf0692745ecf6df9daa3d38bd0d6611",
                json!(""),
            ),
        ] {
            let response = client
                .get(target)
                .header("authorization", authorization(target, digest))
                .send();
            assert_eq!(response.status_code(), 200);
            assert_eq!(
                response.json::<Value>().unwrap(),
                json!({"path": RFC_TARGET, "target": target, "query": query, "root": ""}),
            );
        }
        let wrong_credentials = client
            .get(RFC_TARGET)
            .header(
                "authorization",
                authorization(RFC_TARGET, "00000000000000000000000000000000"),
            )
            .send();
        assert_eq!(wrong_credentials.status_code(), 401);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn typed_digest_rejects_retargeting_before_the_handler_runs() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = client(&calls);
        for target in [
            "/dir/%69ndex.html",
            "/dir/index.html?admin=true",
            "/dir/index.html?",
            "/api/dir/index.html",
        ] {
            let response = client
                .get(target)
                .header("authorization", authorization(RFC_TARGET, RFC_RESPONSE))
                .header("x-original-url", RFC_TARGET)
                .send();
            assert_eq!(response.status_code(), 400, "{target}");
            assert_eq!(response.header_str("www-authenticate"), None);
            assert_eq!(
                response.json::<Value>().unwrap()["detail"],
                "Digest URI does not match the request target",
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn mounted_digest_uses_the_public_encoded_target_and_complete_query() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = client(&calls);
        let response = client
            .get(PUBLIC_TARGET)
            .header(
                "authorization",
                authorization(PUBLIC_TARGET, PUBLIC_RESPONSE),
            )
            .send();
        assert_eq!(response.status_code(), 200);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({
                "path": RFC_TARGET,
                "target": PUBLIC_TARGET,
                "query": "tag=a&tag=b&next=%2F",
                "root": "/api",
            }),
        );
        for (target, uri, digest) in [
            (PUBLIC_TARGET, RFC_TARGET, RFC_RESPONSE),
            (
                PUBLIC_TARGET,
                "/dir/index%2Ehtml?tag=a&tag=b&next=%2F",
                "094a54e3bb54c8c0b206192dfb6b56ed",
            ),
            (
                "/api/dir/index%2Ehtml?tag=b&tag=a&next=%2F",
                PUBLIC_TARGET,
                PUBLIC_RESPONSE,
            ),
            (
                "/api/dir/index%2ehtml?tag=a&tag=b&next=%2F",
                PUBLIC_TARGET,
                PUBLIC_RESPONSE,
            ),
        ] {
            let response = client
                .get(target)
                .header("authorization", authorization(uri, digest))
                .send();
            assert_eq!(response.status_code(), 400, "{target}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn optional_digest_does_not_turn_a_supplied_target_mismatch_into_absence() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = client(&calls);
        for value in [None, Some("Basic dXNlcjpwYXNz")] {
            let request = client.get("/optional");
            let response = if let Some(value) = value {
                request.header("authorization", value).send()
            } else {
                request.send()
            };
            assert_eq!(response.status_code(), 200);
            assert!(!response.json::<bool>().unwrap());
        }
        let mismatch = client
            .get("/optional")
            .header("authorization", authorization(RFC_TARGET, RFC_RESPONSE))
            .send();
        assert_eq!(mismatch.status_code(), 400);
        assert_eq!(mismatch.header_str("www-authenticate"), None);
        let malformed = client
            .get("/optional")
            .header("authorization", "Digest")
            .send();
        assert_eq!(malformed.status_code(), 401);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

mod route_status_defaults {
    use super::*;
    use fastapi_rust::core::{Redirect, Text};
    use serde_json::{Value, json};

    #[derive(Serialize, Deserialize, JsonSchema, Validate)]
    struct CreatedItem {
        #[validate(range(min = 1))]
        quantity: u32,
    }

    #[post(
        "/created",
        status_code = 201,
        response(201, CreatedItem, "Created item")
    )]
    async fn created(Json(item): Json<CreatedItem>) -> Result<Json<CreatedItem>, HttpError> {
        if item.quantity == 0 {
            Err(HttpError::bad_request())
        } else {
            Ok(Json(item))
        }
    }

    #[post("/inferred", status_code = 201)]
    async fn inferred() -> Json<CreatedItem> {
        Json(CreatedItem { quantity: 2 })
    }

    #[post("/validated", status_code = 201)]
    async fn validated() -> ValidatedResponse<CreatedItem> {
        ValidatedResponse::new(CreatedItem { quantity: 0 })
    }

    #[post("/accepted", status_code = 202)]
    async fn accepted() -> Text {
        Text::new("queued")
    }

    #[post("/opaque", status_code = 202)]
    async fn opaque() -> impl IntoResponse {
        "queued"
    }

    #[delete("/empty", status_code = 204)]
    async fn empty() -> Json<Value> {
        Json(json!({"discarded": true}))
    }

    #[post("/unit", status_code = 202)]
    async fn unit() {}

    #[post("/explicit", status_code = 201)]
    async fn explicit() -> Response {
        Response::ok().body_text("explicit 200")
    }

    #[post("/redirect", status_code = 201)]
    async fn redirect() -> Redirect {
        Redirect::see_other("/created")
    }

    struct AcceptedError;

    impl IntoResponse for AcceptedError {
        fn into_response(self) -> Response {
            Response::with_status(StatusCode::ACCEPTED)
        }
    }

    #[post("/custom-error", status_code = 201)]
    async fn custom_error() -> Result<Json<CreatedItem>, AcceptedError> {
        Err(AcceptedError)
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

    #[post("/serialization-error", status_code = 201)]
    async fn serialization_error() -> Json<CannotSerialize> {
        Json(CannotSerialize)
    }

    fn app() -> App {
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(created_route())
            .route_entry(inferred_route())
            .route_entry(validated_route())
            .route_entry(accepted_route())
            .route_entry(opaque_route())
            .route_entry(empty_route())
            .route_entry(unit_route())
            .route_entry(explicit_route())
            .route_entry(redirect_route())
            .route_entry(custom_error_route())
            .route_entry(serialization_error_route())
            .exception_handler::<AcceptedError, _>(|_, _| Response::ok().body_text("handled"))
            .exception_handler::<fastapi_rust::ResponseValidationError, _>(|_, _| {
                Response::ok().body_text("invalid output")
            })
            .build()
    }

    #[test]
    fn declared_status_applies_to_values_and_matches_served_and_exported_openapi() {
        let app = app();
        let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
        let client = TestClient::new(app);
        let response = client.post("/created").json(&json!({"quantity": 3})).send();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.json::<Value>().unwrap(), json!({"quantity": 3}));
        assert_eq!(
            client.post("/inferred").send().status(),
            StatusCode::CREATED
        );
        for path in ["/accepted", "/opaque", "/unit"] {
            assert_eq!(
                client.post(path).send().status(),
                StatusCode::ACCEPTED,
                "{path}"
            );
        }
        let served = client.get("/openapi.json").send().json::<Value>().unwrap();
        assert_eq!(served, exported);
        for (path, status) in [
            ("/created", "201"),
            ("/inferred", "201"),
            ("/accepted", "202"),
            ("/opaque", "202"),
            ("/unit", "202"),
        ] {
            let responses = &served["paths"][path]["post"]["responses"];
            assert!(responses.get(status).is_some(), "{path}: {responses}");
            assert!(responses.get("200").is_none(), "{path}: {responses}");
            assert!(responses.get("204").is_none(), "{path}: {responses}");
        }
        let created = &served["paths"]["/created"]["post"]["responses"]["201"];
        assert_eq!(created["description"], "Created item");
        let reference = created["content"]["application/json"]["schema"]["$ref"]
            .as_str()
            .unwrap();
        assert!(
            served
                .pointer(reference.strip_prefix('#').unwrap())
                .is_some()
        );
        assert_eq!(
            served["paths"]["/accepted"]["post"]["responses"]["202"]["content"]["text/plain"]["schema"]
                ["type"],
            "string"
        );
    }

    #[test]
    fn declared_status_preserves_errors_custom_handlers_and_explicit_responses() {
        let client = TestClient::new(app());
        assert_eq!(
            client
                .post("/created")
                .json(&json!({"quantity": 0}))
                .send()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post("/created")
                .json(&json!({"quantity": "bad"}))
                .send()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(client.post("/custom-error").send().status(), StatusCode::OK);
        assert_eq!(client.post("/validated").send().status(), StatusCode::OK);
        assert_eq!(client.post("/explicit").send().status(), StatusCode::OK);
        assert_eq!(
            client.post("/redirect").send().status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            client.post("/serialization-error").send().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn bodyless_route_status_suppresses_json_and_its_openapi_content() {
        let client = TestClient::new(app());
        let response = client.delete("/empty").send();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(response.bytes().is_empty());
        let spec = client.get("/openapi.json").send().json::<Value>().unwrap();
        let responses = &spec["paths"]["/empty"]["delete"]["responses"];
        assert!(responses.get("200").is_none());
        assert!(responses["204"].get("content").is_none());
    }
}

mod multiple_json_body_parameters {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Deserialize, JsonSchema, Validate)]
    struct CompoundItem {
        #[serde(rename = "unitCount")]
        #[validate(range(min = 1))]
        units: u32,
    }

    #[derive(Deserialize, JsonSchema)]
    struct CompoundActor {
        name: String,
    }

    #[derive(Deserialize, JsonSchema, Validate)]
    struct CompoundNote {
        #[validate(length(min = 1))]
        text: String,
    }

    #[post("/compound-body")]
    async fn compound(
        Valid(Json(item)): Valid<Json<CompoundItem>>,
        actor: fastapi_rust::Json<CompoundActor>,
        note: Option<Valid<Json<CompoundNote>>>,
    ) -> Json<Value> {
        Json(json!({
            "units": item.units,
            "actor": actor.0.name,
            "note": note.map(|value| value.0.0.text),
        }))
    }

    #[post("/optional-compound-body")]
    async fn optional_compound(
        first: Option<Json<i64>>,
        second: Option<Json<String>>,
    ) -> Json<Value> {
        Json(json!({
            "first": first.map(|value| value.0),
            "second": second.map(|value| value.0),
        }))
    }

    #[post("/nullable-compound-body")]
    async fn nullable_compound(required: Json<Option<String>>, r#type: Json<u32>) -> Json<Value> {
        Json(json!({"required": required.0, "type": r#type.0}))
    }

    #[post("/single-body")]
    async fn single_body(Json(item): Json<CompoundItem>) -> Json<u32> {
        Json(item.units)
    }

    #[post("/embedded-item")]
    async fn embedded_item(
        #[body(alias = "line-item")] Valid(Json(item)): Valid<Json<CompoundItem>>,
    ) -> Json<u32> {
        Json(item.units)
    }

    #[post("/embedded-note")]
    async fn embedded_note(#[body(embed)] note: Option<Json<String>>) -> Json<Option<String>> {
        Json(note.map(|note| note.0))
    }

    #[post("/aliased-pair")]
    async fn aliased_pair(
        #[body(alias = "x-y")] Json((x, y)): Json<(u8, u8)>,
        scale: Json<u8>,
    ) -> Json<u32> {
        Json((u32::from(x) + u32::from(y)) * u32::from(scale.0))
    }

    #[derive(Deserialize, JsonSchema)]
    struct WideNested {
        unsigned: u128,
        signed: i128,
        values: Vec<u128>,
    }

    #[post("/wide-compound-body")]
    async fn wide_compound(
        unsigned: Json<u128>,
        signed: Json<i128>,
        nested: Json<WideNested>,
    ) -> Json<Vec<String>> {
        let mut numbers = vec![
            unsigned.0.to_string(),
            signed.0.to_string(),
            nested.0.unsigned.to_string(),
            nested.0.signed.to_string(),
        ];
        numbers.extend(nested.0.values.iter().map(ToString::to_string));
        Json(numbers)
    }

    fn app() -> App {
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(compound_route())
            .route_entry(optional_compound_route())
            .route_entry(nullable_compound_route())
            .route_entry(single_body_route())
            .route_entry(embedded_item_route())
            .route_entry(embedded_note_route())
            .route_entry(aliased_pair_route())
            .route_entry(wide_compound_route())
            .build()
    }

    #[test]
    fn single_json_envelope_validates_aliased_field_and_serves_matching_schema() {
        let client = TestClient::new(app());
        let send = |payload: Value| client.post("/embedded-item").json(&payload).send();
        assert_eq!(
            send(json!({"line-item":{"unitCount":3}}))
                .json::<Value>()
                .unwrap(),
            json!(3)
        );
        for (payload, loc) in [
            (json!({"unitCount":3}), json!(["body", "line-item"])),
            (
                json!({"item":{"unitCount":3}}),
                json!(["body", "line-item"]),
            ),
            (
                json!({"line-item":{"unitCount":0}}),
                json!(["body", "line-item", "unitCount"]),
            ),
        ] {
            let bad = send(payload);
            assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(bad.json::<Value>().unwrap()["detail"][0]["loc"], loc);
        }
        let spec = client.get("/openapi.json").send().json::<Value>().unwrap();
        let body = &spec["paths"]["/embedded-item"]["post"]["requestBody"];
        assert_eq!(body["required"], true);
        let schema = &body["content"]["application/json"]["schema"];
        assert_eq!(schema["required"], json!(["line-item"]));
        assert_eq!(
            schema["properties"]["line-item"]["$ref"],
            "#/components/schemas/CompoundItem"
        );
        assert!(schema["properties"].get("item").is_none());

        let response = client
            .post("/aliased-pair")
            .json(&json!({"x-y":[2,4],"scale":3}))
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().unwrap(), json!(18));
    }

    #[test]
    fn optional_embedded_json_accepts_absence_and_requires_an_object_when_supplied() {
        let client = TestClient::new(app());
        let absent = client.post("/embedded-note").send();
        assert_eq!(absent.json::<Value>().unwrap(), Value::Null);
        for (payload, result) in [
            (json!({}), Value::Null),
            (json!({"note":null}), Value::Null),
            (json!({"note":"hello"}), json!("hello")),
        ] {
            let response = client.post("/embedded-note").json(&payload).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Value>().unwrap(), result);
        }
        for payload in [json!("hello"), json!({"note":10})] {
            let response = client.post("/embedded-note").json(&payload).send();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
        let spec = client.get("/openapi.json").send().json::<Value>().unwrap();
        let body = &spec["paths"]["/embedded-note"]["post"]["requestBody"];
        assert_eq!(body["required"], false);
        assert_eq!(
            body["content"]["application/json"]["schema"]["properties"]["note"]["nullable"],
            true
        );
    }

    #[test]
    fn grouped_json_extracts_named_models_and_validates_each_supplied_field() {
        let client = TestClient::new(app());
        let response = client
            .post("/compound-body")
            .json(&json!({
                "item": {"unitCount": 3},
                "actor": {"name": "Ada"},
                "note": {"text": "Gift"},
            }))
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({
                "units": 3, "actor": "Ada", "note": "Gift"
            })
        );

        for (payload, location) in [
            (json!({"actor":{"name":"Ada"}}), json!(["body", "item"])),
            (json!({"item":{"unitCount":3}}), json!(["body", "actor"])),
            (
                json!({"item":{"unitCount":0},"actor":{"name":"Ada"}}),
                json!(["body", "item", "unitCount"]),
            ),
            (
                json!({"item":{"unitCount":3},"actor":{"name":"Ada"},"note":{"text":""}}),
                json!(["body", "note", "text"]),
            ),
            (
                json!({"item":{"unitCount":3},"actor":{"name":"Ada"},"note":false}),
                json!(["body", "note"]),
            ),
        ] {
            let response = client.post("/compound-body").json(&payload).send();
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{payload}"
            );
            assert_eq!(
                response.json::<Value>().unwrap()["detail"][0]["loc"],
                location
            );
        }
        for payload in [
            json!({"item":{"unitCount":3},"actor":{"name":"Ada"}}),
            json!({"item":{"unitCount":3},"actor":{"name":"Ada"},"note":null}),
        ] {
            let response = client.post("/compound-body").json(&payload).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Value>().unwrap()["note"], Value::Null);
        }
    }

    #[test]
    fn grouped_optional_fields_accept_absence_without_hiding_invalid_values() {
        let client = TestClient::new(app());
        let response = client.post("/optional-compound-body").send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({"first":null,"second":null})
        );
        for payload in [json!({}), json!({"first":null,"second":null})] {
            let response = client.post("/optional-compound-body").json(&payload).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.json::<Value>().unwrap(),
                json!({"first":null,"second":null})
            );
        }
        let supplied = client
            .post("/optional-compound-body")
            .json(&json!({"first":5,"second":"hello"}))
            .send();
        assert_eq!(supplied.status(), StatusCode::OK);
        assert_eq!(
            supplied.json::<Value>().unwrap(),
            json!({"first":5,"second":"hello"})
        );
        let invalid = client
            .post("/optional-compound-body")
            .json(&json!({"first":"invalid"}))
            .send();
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            invalid.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["body", "first"])
        );

        let nullable = client
            .post("/nullable-compound-body")
            .json(&json!({"required":null,"type":7}))
            .send();
        assert_eq!(nullable.status(), StatusCode::OK);
        assert_eq!(
            nullable.json::<Value>().unwrap(),
            json!({"required":null,"type":7})
        );
        let missing = client
            .post("/nullable-compound-body")
            .json(&json!({"type":7}))
            .send();
        assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            missing.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["body", "required"])
        );
    }

    #[test]
    fn grouped_json_preserves_full_width_integers_in_scalars_and_nested_models() {
        let client = TestClient::new(app());
        // Send literal JSON: json! would itself convert through Value and could
        // lose the range or precision this public route is required to preserve.
        let payload = r#"{
            "unsigned":340282366920938463463374607431768211455,
            "signed":-170141183460469231731687303715884105728,
            "nested":{
                "unsigned":340282366920938463463374607431768211455,
                "signed":170141183460469231731687303715884105727,
                "values":[18446744073709551617,9007199254740993]
            }
        }"#;
        let response = client
            .post("/wide-compound-body")
            .header_str("content-type", "application/json")
            .body_str(payload)
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Vec<String>>().unwrap(),
            vec![
                u128::MAX.to_string(),
                i128::MIN.to_string(),
                u128::MAX.to_string(),
                i128::MAX.to_string(),
                "18446744073709551617".to_owned(),
                "9007199254740993".to_owned(),
            ]
        );
    }

    #[test]
    fn grouped_json_rejects_out_of_range_integers_at_the_correct_body_parameter() {
        let client = TestClient::new(app());
        for (payload, field) in [
            (
                r#"{"unsigned":340282366920938463463374607431768211456,"signed":0,"nested":{"unsigned":0,"signed":0,"values":[]}}"#,
                "unsigned",
            ),
            (
                r#"{"unsigned":0,"signed":-170141183460469231731687303715884105729,"nested":{"unsigned":0,"signed":0,"values":[]}}"#,
                "signed",
            ),
            (
                r#"{"unsigned":0,"signed":0,"nested":{"unsigned":340282366920938463463374607431768211456,"signed":0,"values":[]}}"#,
                "nested",
            ),
        ] {
            let response = client
                .post("/wide-compound-body")
                .header_str("content-type", "application/json")
                .body_str(payload)
                .send();
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{field}"
            );
            assert_eq!(
                response.json::<Value>().unwrap()["detail"][0]["loc"],
                json!(["body", field])
            );
        }
    }

    #[test]
    fn grouped_body_openapi_preserves_each_model_and_optional_properties() {
        let client = TestClient::new(app());
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let operation = &spec["paths"]["/compound-body"]["post"];
        let body = &operation["requestBody"];
        assert_eq!(body["required"], true);
        let schema = &body["content"]["application/json"]["schema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["item", "actor"]));
        assert_eq!(
            schema["properties"]["item"]["$ref"],
            "#/components/schemas/CompoundItem"
        );
        assert_eq!(
            schema["properties"]["actor"]["$ref"],
            "#/components/schemas/CompoundActor"
        );
        assert_eq!(
            schema["properties"]["note"]["anyOf"],
            json!([
                {"$ref":"#/components/schemas/CompoundNote"}, {"type":"null"}
            ])
        );
        assert_eq!(
            spec["components"]["schemas"]["CompoundItem"]["properties"]["unitCount"]["type"],
            "integer"
        );
        assert!(operation["responses"].get("422").is_some());

        let optional = &spec["paths"]["/optional-compound-body"]["post"];
        assert!(
            !optional["requestBody"]["required"]
                .as_bool()
                .unwrap_or(false)
        );
        assert!(optional["responses"].get("422").is_some());
        let single = &spec["paths"]["/single-body"]["post"]["requestBody"];
        assert_eq!(
            single["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/CompoundItem"
        );
        let response = client
            .post("/single-body")
            .json(&json!({"unitCount":6}))
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<u32>().unwrap(), 6);
    }

    #[test]
    fn grouped_body_keeps_parser_media_type_and_total_size_limits() {
        let client = TestClient::new(app());
        for payload in ["[]", "1", "false", "{malformed"] {
            let response = client
                .post("/optional-compound-body")
                .header_str("content-type", "application/json")
                .body_str(payload)
                .send();
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{payload}"
            );
        }
        let wrong_media = client
            .post("/optional-compound-body")
            .header_str("content-type", "text/plain")
            .body_str("{}")
            .send();
        assert_eq!(wrong_media.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let limited = TestClient::new(
            App::builder()
                .state(fastapi_rust::JsonConfig::new().limit(16))
                .route_entry(optional_compound_route())
                .build(),
        );
        let oversized = limited
            .post("/optional-compound-body")
            .json(&json!({"first":1,"second":"too large"}))
            .send();
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    struct BetweenBodies;

    impl FromRequest for BetweenBodies {
        type Error = HttpError;

        async fn from_request(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let count = State::<Arc<AtomicUsize>>::from_request(ctx, req)
                .await
                .map_err(|_| HttpError::internal())?
                .0;
            count.fetch_add(1, Ordering::SeqCst);
            Ok(Self)
        }
    }

    #[post("/ordered-compound-body")]
    async fn ordered_compound(
        first: Json<u32>,
        _between: BetweenBodies,
        last: Json<u32>,
    ) -> Json<u32> {
        Json(first.0 + last.0)
    }

    #[test]
    fn grouped_json_preserves_extractor_order_and_custom_field_error_handling() {
        let count = Arc::new(AtomicUsize::new(0));
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&count))
                .exception_handler::<fastapi_rust::ValidationErrors, _>(|_, errors| {
                    Response::with_status(StatusCode::BAD_REQUEST).body(ResponseBody::Bytes(
                        serde_json::to_vec(&errors.errors[0].loc).unwrap(),
                    ))
                })
                .route_entry(ordered_compound_route())
                .build(),
        );
        let first_invalid = client
            .post("/ordered-compound-body")
            .json(&json!({"first":"bad","last":2}))
            .send();
        assert_eq!(first_invalid.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            first_invalid.json::<Value>().unwrap(),
            json!(["body", "first"])
        );
        assert_eq!(count.load(Ordering::SeqCst), 0);
        let last_invalid = client
            .post("/ordered-compound-body")
            .json(&json!({"first":1,"last":"bad"}))
            .send();
        assert_eq!(last_invalid.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            last_invalid.json::<Value>().unwrap(),
            json!(["body", "last"])
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let success = client
            .post("/ordered-compound-body")
            .json(&json!({"first":1,"last":2}))
            .send();
        assert_eq!(success.status(), StatusCode::OK);
        assert_eq!(success.json::<u32>().unwrap(), 3);
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn grouped_json_exception_metadata_tracks_the_errors_actually_emitted() {
        let client = TestClient::new(
            App::builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .exception_handler::<fastapi_rust::ValidationErrors, _>(|_, _| {
                    Response::with_status(StatusCode::BAD_REQUEST)
                })
                .exception_handler::<fastapi_rust::extract::JsonExtractError, _>(|_, _| {
                    Response::with_status(StatusCode::BAD_REQUEST)
                })
                .route_entry(compound_route())
                .build(),
        );
        let invalid = client
            .post("/compound-body")
            .json(&json!({"item":{"unitCount":0},"actor":{"name":"Ada"}}))
            .send();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        let malformed = client
            .post("/compound-body")
            .header_str("content-type", "application/json")
            .body_str("{broken")
            .send();
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        assert!(
            spec["paths"]["/compound-body"]["post"]["responses"]
                .get("422")
                .is_none()
        );
    }
}

#[get("/download-manifest")]
async fn download_manifest() -> Result<FileResponse, HttpError> {
    let file = std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .map_err(|_| HttpError::internal())?;
    Ok(FileResponse::from_file(file, "logical-name.txt").download_as("manifest.txt"))
}

#[test]
fn file_handler_negotiates_downloads_from_the_opened_handle() {
    let client = TestClient::new(
        App::builder()
            .route_entry(download_manifest_route())
            .build(),
    );
    let path = "/download-manifest";
    let contents = include_bytes!("../Cargo.toml");
    let size = contents.len();
    let full = client.get(path).send();
    assert_eq!(full.status(), StatusCode::OK);
    assert_eq!(full.bytes(), contents);
    let etag = full.header_str("etag").unwrap();
    let modified = full.header_str("last-modified").unwrap();

    let sliced = client
        .get(path)
        .header_str("range", "bytes=2-5")
        .header_str("if-range", modified)
        .send();
    assert_eq!(sliced.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(sliced.bytes(), &contents[2..=5]);
    assert_eq!(sliced.header_str("content-length"), Some("4"));
    assert_eq!(
        sliced.header_str("content-range").unwrap(),
        format!("bytes 2-5/{size}")
    );
    assert_eq!(
        sliced.header_str("content-disposition"),
        Some("attachment; filename=\"manifest.txt\"")
    );

    let past_end = format!("bytes={size}-");
    let unsatisfiable = client.get(path).header_str("range", &past_end).send();
    assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        unsatisfiable.header_str("content-range").unwrap(),
        format!("bytes */{size}")
    );
    assert!(unsatisfiable.bytes().is_empty());

    let cached = client
        .get(path)
        .header_str("range", &past_end)
        .header_str("if-none-match", etag)
        .send();
    assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
    assert!(cached.bytes().is_empty());
    let stale = client
        .get(path)
        .header_str("range", "bytes=2-5")
        .header_str("if-range", "\"stale\"")
        .send();
    assert_eq!(stale.status(), StatusCode::OK);
    assert_eq!(stale.bytes(), contents);
    let head = client.head(path).header_str("range", &past_end).send();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.header_str("content-length").unwrap(), size.to_string());
    assert!(head.bytes().is_empty());
}

#[derive(Serialize, Validate, JsonSchema)]
struct ValidatedOutput {
    #[validate(range(min = 1))]
    count: u32,
}

#[get("/validated-output/{count}")]
async fn validated_output(_cx: &Cx, Path(count): Path<u32>) -> ValidatedResponse<ValidatedOutput> {
    ValidatedResponse::new(ValidatedOutput { count })
}

#[test]
fn facade_routes_validate_response_models_and_publish_their_schema() {
    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(validated_output_route())
            .build(),
    );
    let valid = client.get("/validated-output/2").send();
    assert_eq!(valid.status(), StatusCode::OK);
    assert_eq!(
        valid.json::<serde_json::Value>().unwrap(),
        serde_json::json!({"count": 2})
    );
    assert_eq!(
        client.get("/validated-output/0").send().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let spec: serde_json::Value = client.get("/openapi.json").send().json().unwrap();
    assert_eq!(
        spec["paths"]["/validated-output/{count}"]["get"]["responses"]["200"]["content"]["application/json"]
            ["schema"]["$ref"],
        "#/components/schemas/ValidatedOutput"
    );
}

#[derive(Clone)]
struct CleanupEvents(Arc<Mutex<Vec<&'static str>>>);

impl CleanupEvents {
    fn record(&self, event: &'static str) {
        self.0.lock().expect("cleanup events mutex").push(event);
    }

    fn snapshot(&self) -> Vec<&'static str> {
        self.0.lock().expect("cleanup events mutex").clone()
    }
}

#[derive(Clone)]
struct InnerResource(CleanupEvents);

impl FromDependencyWithCleanup for InnerResource {
    type Value = Self;
    type Error = HttpError;

    async fn setup(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<(Self, Option<CleanupFn>), Self::Error> {
        let events = State::<CleanupEvents>::from_request(ctx, req)
            .await
            .map_err(|err| HttpError::internal().with_detail(err.to_string()))?
            .0;
        events.record("setup inner");
        let cleanup_events = events.clone();
        let cleanup: CleanupFn = Box::new(move || {
            Box::pin(async move {
                cleanup_events.record("cleanup inner");
            })
        });
        Ok((Self(events), Some(cleanup)))
    }
}

#[derive(Clone)]
struct OuterResource(CleanupEvents);

impl FromDependencyWithCleanup for OuterResource {
    type Value = Self;
    type Error = HttpError;

    async fn setup(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<(Self, Option<CleanupFn>), Self::Error> {
        let inner = DependsCleanup::<InnerResource>::from_request(ctx, req).await?;
        let events = inner.0.0;
        events.record("setup outer");
        let cleanup_events = events.clone();
        let cleanup: CleanupFn = Box::new(move || {
            Box::pin(async move {
                cleanup_events.record("cleanup outer");
            })
        });
        Ok((Self(events), Some(cleanup)))
    }
}

#[get("/cleanup")]
async fn cleanup_route(
    _cx: &Cx,
    outer: DependsCleanup<OuterResource>,
    inner: DependsCleanup<InnerResource>,
) -> &'static str {
    assert!(Arc::ptr_eq(&outer.0.0.0, &inner.0.0.0));
    outer.0.0.record("handler");
    "resource used"
}

#[test]
fn test_client_runs_cached_dependency_cleanup_in_lifo_order() {
    let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
    let app = App::builder()
        .state(events.clone())
        .route_entry(cleanup_route_route())
        .build();
    let client = TestClient::new(app);
    let response = client.get("/cleanup").send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text(), "resource used");
    assert_eq!(
        events.snapshot(),
        [
            "setup inner",
            "setup outer",
            "handler",
            "cleanup outer",
            "cleanup inner"
        ]
    );
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
struct Item {
    id: i64,
    name: String,
    price: f64,
}

#[get("/cleanup-error")]
async fn cleanup_error(
    _cx: &Cx,
    inner: DependsCleanup<InnerResource>,
) -> Result<&'static str, HttpError> {
    inner.0.0.record("handler error");
    Err(HttpError::bad_request().with_detail("resource operation failed"))
}

#[get("/cleanup-query")]
async fn cleanup_query(
    _cx: &Cx,
    inner: DependsCleanup<InnerResource>,
    _query: Query<SearchParams>,
) -> &'static str {
    inner.0.0.record("handler");
    "valid query"
}

#[derive(Clone)]
struct FailedOuter;

impl FromDependencyWithCleanup for FailedOuter {
    type Value = Self;
    type Error = HttpError;

    async fn setup(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<(Self, Option<CleanupFn>), Self::Error> {
        let inner = DependsCleanup::<InnerResource>::from_request(ctx, req).await?;
        inner.0.0.record("outer setup error");
        Err(HttpError::bad_request().with_detail("outer acquisition failed"))
    }
}

#[get("/cleanup-setup-error")]
async fn cleanup_setup_error(_cx: &Cx, _outer: DependsCleanup<FailedOuter>) -> &'static str {
    "handler must not run"
}

#[get("/cleanup-uncached")]
async fn cleanup_uncached(
    _cx: &Cx,
    first: DependsCleanup<InnerResource, NoCache>,
    second: DependsCleanup<InnerResource, NoCache>,
) -> &'static str {
    assert!(Arc::ptr_eq(&first.0.0.0, &second.0.0.0));
    first.0.0.record("handler");
    "two acquisitions"
}

fn cleanup_client(events: &CleanupEvents) -> TestClient<App> {
    TestClient::new(
        App::builder()
            .state(events.clone())
            .route_entry(cleanup_error_route())
            .route_entry(cleanup_query_route())
            .route_entry(cleanup_setup_error_route())
            .route_entry(cleanup_uncached_route())
            .build(),
    )
}

#[test]
fn test_client_cleanup_preserves_handler_error_response() {
    let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
    let client = cleanup_client(&events);
    let response = client.get("/cleanup-error").send();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: serde_json::Value = response.json().expect("error JSON");
    assert_eq!(error["detail"], "resource operation failed");
    assert_eq!(
        events.snapshot(),
        ["setup inner", "handler error", "cleanup inner"]
    );
}

#[test]
fn test_client_cleanup_runs_after_later_extractor_rejection() {
    let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
    let client = cleanup_client(&events);
    let response = client.get("/cleanup-query?q=valid&limit=invalid").send();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let error: serde_json::Value = response.json().expect("validation JSON");
    assert!(
        !error["detail"]
            .as_array()
            .expect("validation errors")
            .is_empty()
    );
    assert_eq!(events.snapshot(), ["setup inner", "cleanup inner"]);
}

#[test]
fn test_client_cleanup_releases_inner_when_outer_setup_fails() {
    let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
    let client = cleanup_client(&events);
    let response = client.get("/cleanup-setup-error").send();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: serde_json::Value = response.json().expect("error JSON");
    assert_eq!(error["detail"], "outer acquisition failed");
    assert_eq!(
        events.snapshot(),
        ["setup inner", "outer setup error", "cleanup inner"]
    );
}

#[test]
fn test_client_cleanup_releases_each_uncached_acquisition() {
    let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
    let client = cleanup_client(&events);
    let response = client.get("/cleanup-uncached").send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text(), "two acquisitions");
    assert_eq!(
        events.snapshot(),
        [
            "setup inner",
            "setup inner",
            "handler",
            "cleanup inner",
            "cleanup inner"
        ]
    );
}

struct CleanupMiddleware(CleanupEvents);

struct AcquireAndStopMiddleware;

impl fastapi_rust::core::Middleware for AcquireAndStopMiddleware {
    fn before<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> fastapi_rust::core::BoxFuture<'a, fastapi_rust::core::ControlFlow> {
        Box::pin(async move {
            let inner = DependsCleanup::<InnerResource>::from_request(ctx, req)
                .await
                .expect("middleware resource");
            inner.0.0.record("middleware stop");
            fastapi_rust::core::ControlFlow::Break(
                Response::with_status(StatusCode::FORBIDDEN)
                    .body(ResponseBody::Bytes(b"stopped by middleware".to_vec())),
            )
        })
    }
}

#[test]
fn test_client_cleanup_releases_middleware_resource_after_short_circuit() {
    let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
    let client = TestClient::new(
        App::builder()
            .state(events.clone())
            .middleware(AcquireAndStopMiddleware)
            .route_entry(cleanup_route_route())
            .build(),
    );
    let response = client.get("/cleanup").send();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.text(), "stopped by middleware");
    assert_eq!(
        events.snapshot(),
        ["setup inner", "middleware stop", "cleanup inner"]
    );
}

impl fastapi_rust::core::Middleware for CleanupMiddleware {
    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a Request,
        response: Response,
    ) -> fastapi_rust::core::middleware::BoxFuture<'a, Response> {
        Box::pin(async move {
            self.0.record("middleware after");
            response.header("x-resource-lifecycle", b"completed middleware".to_vec())
        })
    }
}

#[test]
fn test_client_cleanup_waits_for_response_middleware() {
    let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
    let client = TestClient::new(
        App::builder()
            .state(events.clone())
            .middleware(CleanupMiddleware(events.clone()))
            .route_entry(cleanup_route_route())
            .build(),
    );
    let response = client.get("/cleanup").send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text(), "resource used");
    assert_eq!(
        response.header("x-resource-lifecycle"),
        Some(b"completed middleware".as_slice())
    );
    assert_eq!(
        events.snapshot(),
        [
            "setup inner",
            "setup outer",
            "handler",
            "middleware after",
            "cleanup outer",
            "cleanup inner"
        ]
    );
}

mod function_dependency_lifetimes {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    fn ready<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("this probe uses immediately ready callbacks and body chunks"),
        }
    }

    #[derive(Clone)]
    struct FunctionInner(CleanupEvents);

    impl FromDependencyWithCleanup for FunctionInner {
        type Value = Self;
        type Error = HttpError;

        async fn setup(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<(Self, Option<CleanupFn>), HttpError> {
            let events = State::<CleanupEvents>::from_request(ctx, req)
                .await
                .unwrap()
                .0;
            events.record("setup function inner");
            let cleanup_events = events.clone();
            let cleanup: CleanupFn = Box::new(move || {
                Box::pin(async move { cleanup_events.record("cleanup function inner") })
            });
            Ok((Self(events), Some(cleanup)))
        }
    }

    #[derive(Clone)]
    struct FunctionOuter(CleanupEvents);

    impl FromDependencyWithCleanup for FunctionOuter {
        type Value = Self;
        type Error = HttpError;

        async fn setup(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<(Self, Option<CleanupFn>), HttpError> {
            let inner =
                DependsCleanup::<FunctionInner, FunctionScope>::from_request(ctx, req).await?;
            let events = inner.0.0;
            events.record("setup function outer");
            let cleanup_events = events.clone();
            let cleanup: CleanupFn = Box::new(move || {
                Box::pin(async move { cleanup_events.record("cleanup function outer") })
            });
            Ok((Self(events), Some(cleanup)))
        }
    }

    #[get("/scoped-stream")]
    async fn scoped_stream(
        outer: DependsCleanup<FunctionOuter, FunctionScope>,
        inner: DependsCleanup<FunctionInner, FunctionScope>,
        request: DependsCleanup<InnerResource, NoCache>,
        req: &mut Request,
    ) -> Response {
        assert!(Arc::ptr_eq(&outer.0.0.0, &inner.0.0.0));
        outer.0.0.record("handler");
        req.background_tasks().add(move || {
            assert!(request.0.0.snapshot().contains(&"cleanup function inner"));
            assert!(!request.0.0.snapshot().contains(&"cleanup inner"));
            request.0.0.record("background");
        });
        Response::ok().body(ResponseBody::stream(
            fastapi_rust::http::streaming::ChunkedBytes::new(b"streamed".to_vec(), 3),
        ))
    }

    #[test]
    fn direct_app_releases_function_resources_before_returning_the_stream() {
        let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
        let app = App::builder()
            .state(events.clone())
            .route_entry(scoped_stream_route())
            .build();
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/scoped-stream");
        let response = ready(app.handle(&ctx, &mut req));
        assert_eq!(
            events.snapshot(),
            [
                "setup function inner",
                "setup function outer",
                "setup inner",
                "handler",
                "cleanup function outer",
                "cleanup function inner",
            ]
        );
        assert_eq!(ctx.function_cleanup_stack().len(), 0);
        assert_eq!(ctx.cleanup_stack().len(), 1);
        let (_, _, body) = response.into_parts();
        let ResponseBody::Stream(mut stream) = body else {
            panic!("body must remain unconsumed")
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = ready(std::future::poll_fn(|task| {
            fastapi_rust::core::poll_body_chunk(&mut stream, task)
        })) {
            assert!(!events.snapshot().contains(&"cleanup inner"));
            bytes.extend(chunk.unwrap());
        }
        drop(stream);
        assert_eq!(bytes, b"streamed");
        ready(App::take_background_tasks(&mut req).unwrap().execute_all());
        assert_eq!(ready(ctx.run_request_cleanups()), 1);
        assert_eq!(&events.snapshot()[6..], ["background", "cleanup inner"]);
    }

    #[test]
    fn test_client_keeps_uncached_request_resources_through_background_work() {
        let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
        let client = TestClient::new(
            App::builder()
                .state(events.clone())
                .route_entry(scoped_stream_route())
                .build(),
        );
        let response = client.get("/scoped-stream").send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text(), "streamed");
        assert_eq!(
            events.snapshot(),
            [
                "setup function inner",
                "setup function outer",
                "setup inner",
                "handler",
                "cleanup function outer",
                "cleanup function inner",
                "background",
                "cleanup inner",
            ]
        );
    }

    #[get("/scoped-error")]
    async fn scoped_error(
        resource: DependsCleanup<FunctionInner, FunctionScope>,
    ) -> Result<&'static str, HttpError> {
        resource.0.0.record("handler error");
        Err(HttpError::bad_request())
    }

    #[get("/scoped-invalid-query")]
    async fn scoped_invalid_query(
        resource: DependsCleanup<FunctionInner, FunctionScope>,
        _query: Query<SearchParams>,
    ) -> &'static str {
        resource.0.0.record("handler must not run");
        "invalid"
    }

    #[test]
    fn handler_errors_and_later_extractor_failures_finalize_function_resources() {
        for (path, status, expected) in [
            (
                "/scoped-error",
                StatusCode::BAD_REQUEST,
                vec![
                    "setup function inner",
                    "handler error",
                    "cleanup function inner",
                ],
            ),
            (
                "/scoped-invalid-query?q=ok&limit=invalid",
                StatusCode::UNPROCESSABLE_ENTITY,
                vec!["setup function inner", "cleanup function inner"],
            ),
        ] {
            let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
            let app = App::builder()
                .state(events.clone())
                .route_entry(scoped_error_route())
                .route_entry(scoped_invalid_query_route())
                .build();
            let ctx = RequestContext::new(Cx::for_testing(), 1);
            let mut req = Request::from_target(Method::Get, path).unwrap();
            let response = ready(app.handle(&ctx, &mut req));
            assert_eq!(response.status(), status);
            assert_eq!(events.snapshot(), expected);
            assert_eq!(ready(ctx.run_request_cleanups()), 0);
        }
    }

    #[derive(Clone)]
    struct PausingResource;

    impl FromDependencyWithCleanup for PausingResource {
        type Value = Self;
        type Error = HttpError;

        async fn setup(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<(Self, Option<CleanupFn>), HttpError> {
            let events = State::<CleanupEvents>::from_request(ctx, req)
                .await
                .unwrap()
                .0;
            events.record("setup pausing");
            let cleanup: CleanupFn = Box::new(move || {
                Box::pin(async move {
                    events.record("cleanup start");
                    let mut yielded = false;
                    std::future::poll_fn(|_| {
                        if yielded {
                            Poll::Ready(())
                        } else {
                            yielded = true;
                            Poll::Pending
                        }
                    })
                    .await;
                    events.record("cleanup finish");
                })
            });
            Ok((Self, Some(cleanup)))
        }
    }

    #[get("/scoped-pause")]
    async fn scoped_pause(
        _early: DependsCleanup<PausingResource, FunctionScope>,
        _late: DependsCleanup<InnerResource>,
    ) -> &'static str {
        "prepared response"
    }

    #[test]
    fn dropping_app_during_function_teardown_keeps_work_for_its_request_owner() {
        let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
        let app = App::builder()
            .state(events.clone())
            .route_entry(scoped_pause_route())
            .build();
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/scoped-pause");
        let mut handler = Box::pin(app.handle(&ctx, &mut req));
        assert!(
            handler
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert_eq!(
            events.snapshot(),
            ["setup pausing", "setup inner", "cleanup start"]
        );
        drop(handler);
        assert_eq!(ctx.function_cleanup_stack().len(), 1);
        assert_eq!(ctx.cleanup_stack().len(), 1);
        assert_eq!(ready(ctx.run_request_cleanups()), 2);
        assert_eq!(
            events.snapshot(),
            [
                "setup pausing",
                "setup inner",
                "cleanup start",
                "cleanup finish",
                "cleanup inner"
            ]
        );
        assert_eq!(ready(ctx.run_request_cleanups()), 0);
    }
}

#[derive(Deserialize, JsonSchema)]
struct SearchParams {
    q: String,
    limit: Option<usize>,
}

#[derive(Clone)]
struct ConfiguredName(&'static str);

#[get("/configured-state")]
async fn configured_state(_cx: &Cx, name: State<ConfiguredName>) -> String {
    name.0.0.to_string()
}

struct StateObserver(Arc<Mutex<Vec<String>>>);

impl fastapi_rust::core::Middleware for StateObserver {
    fn before<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> fastapi_rust::core::middleware::BoxFuture<'a, fastapi_rust::core::ControlFlow> {
        Box::pin(async move {
            let name = State::<ConfiguredName>::from_request(ctx, req)
                .await
                .expect("configured middleware state");
            self.0
                .lock()
                .expect("observations")
                .push(name.0.0.to_string());
            fastapi_rust::core::ControlFlow::Continue
        })
    }
}

#[test]
fn configured_state_reaches_middleware_and_handler_without_cross_app_leaks() {
    let observations = Arc::new(Mutex::new(Vec::new()));
    let first = TestClient::new(
        App::builder()
            .state(ConfiguredName("first"))
            .middleware(StateObserver(Arc::clone(&observations)))
            .route_entry(configured_state_route())
            .build(),
    );
    let second = TestClient::new(
        App::builder()
            .state(ConfiguredName("second"))
            .middleware(StateObserver(Arc::clone(&observations)))
            .route_entry(configured_state_route())
            .build(),
    );
    for (client, expected) in [(&first, "first"), (&second, "second"), (&first, "first")] {
        let response = client.get("/configured-state").send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text(), expected);
    }
    assert_eq!(
        *observations.lock().expect("observations"),
        ["first", "second", "first"]
    );
}

#[test]
fn missing_configured_state_still_returns_configuration_error() {
    let client = TestClient::new(App::builder().route_entry(configured_state_route()).build());
    let response = client.get("/configured-state").send();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error: serde_json::Value = response.json().expect("configuration error");
    assert!(
        error["detail"]
            .as_str()
            .expect("error detail")
            .contains("State type not found")
    );
}

#[get("/items/{id}")]
async fn get_item(cx: &Cx, id: Path<i64>) -> Json<Item> {
    // `checkpoint` returns `Result<(), asupersync::Error>`; there is no `From`
    // into `HttpError`, so handlers map it explicitly.
    if cx.checkpoint().is_err() {
        return Json(Item {
            id: id.0,
            name: "cancelled".into(),
            price: 29.99,
        });
    }
    Json(Item {
        id: id.0,
        name: "Widget".into(),
        price: 29.99,
    })
}

#[get("/checked/{id}")]
async fn get_checked(ctx: &RequestContext, id: Path<i64>) -> Result<Json<Item>, HttpError> {
    ctx.checkpoint()?; // CancelledError -> HttpError (499)
    Ok(Json(Item {
        id: id.0,
        name: "Checked".into(),
        price: 29.99,
    }))
}

#[post("/items")]
async fn create_item(_cx: &Cx, item: Json<Item>) -> Result<Json<Item>, HttpError> {
    if item.0.price < 0.0 {
        return Err(HttpError::bad_request().with_detail("price must be non-negative"));
    }
    if item.0.name.is_empty() {
        return Err(HttpError::bad_request());
    }
    Ok(item)
}

#[get("/search")]
async fn search(_cx: &Cx, q: Query<SearchParams>, _auth: Option<BearerToken>) -> Json<Vec<Item>> {
    let items = vec![Item {
        id: 1,
        name: q.0.q,
        price: 29.99,
    }];
    Json(items.into_iter().take(q.0.limit.unwrap_or(10)).collect())
}

fn app() -> App {
    App::builder()
        .title("Macro routes")
        .version("0.0.1")
        .openapi(fastapi_rust::OpenApiConfig::new())
        .route_entry(get_item_route())
        .route_entry(get_checked_route())
        .route_entry(create_item_route())
        .route_entry(search_route())
        .middleware(RequestIdMiddleware::new())
        .middleware(Cors::new().allow_any_origin())
        .build()
}

#[test]
fn middleware_routing_cors_preflight_reaches_policy_before_dispatch() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    let client = TestClient::new(
        App::builder()
            .post("/submit", move |_, _| {
                handler_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Response::ok().body(ResponseBody::Bytes(b"submitted".to_vec())))
            })
            .middleware(RequestIdMiddleware::new())
            .middleware(
                Cors::new()
                    .allow_origin("https://client.example")
                    .allow_credentials(true)
                    .allow_methods([Method::Post])
                    .allow_headers(["content-type"]),
            )
            .build(),
    );
    let allowed = client
        .options("/submit")
        .header("origin", "https://client.example")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "content-type")
        .send();
    assert_eq!(allowed.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        allowed.header_str("access-control-allow-origin"),
        Some("https://client.example")
    );
    assert_eq!(
        allowed.header_str("access-control-allow-credentials"),
        Some("true")
    );
    assert_eq!(
        allowed.header_str("access-control-allow-methods"),
        Some("POST")
    );
    assert_eq!(
        allowed.header_str("access-control-allow-headers"),
        Some("content-type")
    );
    assert!(allowed.header_str("x-request-id").is_some());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    let rejected = client
        .options("/submit")
        .header("origin", "https://other.example")
        .header("access-control-request-method", "POST")
        .send();
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    assert!(rejected.header("access-control-allow-origin").is_none());
    assert!(rejected.header_str("x-request-id").is_some());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    let submitted = client
        .post("/submit")
        .header("origin", "https://client.example")
        .send();
    assert_eq!(submitted.status(), StatusCode::OK);
    assert_eq!(submitted.text(), "submitted");
    assert_eq!(
        submitted.header_str("access-control-allow-origin"),
        Some("https://client.example")
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

struct RoutingOrderMiddleware {
    events: CleanupEvents,
    before: &'static str,
    after: &'static str,
}

impl fastapi_rust::core::Middleware for RoutingOrderMiddleware {
    fn before<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> fastapi_rust::core::BoxFuture<'a, fastapi_rust::core::ControlFlow> {
        Box::pin(async move {
            if req.method() == Method::Get && req.path() == "/items/42" {
                assert_eq!(
                    req.get_extension::<PathParams>()
                        .expect("matched parameters")
                        .get("id"),
                    Some("42")
                );
            }
            self.events.record(self.before);
            fastapi_rust::core::ControlFlow::Continue
        })
    }

    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a Request,
        response: Response,
    ) -> fastapi_rust::core::BoxFuture<'a, Response> {
        Box::pin(async move {
            self.events.record(self.after);
            response
        })
    }
}

#[test]
fn middleware_routing_preserves_status_allow_parameters_and_onion_order() {
    for (method, path, status, allow) in [
        (Method::Get, "/items/42", StatusCode::OK, None),
        (Method::Get, "/missing", StatusCode::NOT_FOUND, None),
        (
            Method::Delete,
            "/items/42",
            StatusCode::METHOD_NOT_ALLOWED,
            Some("GET, HEAD"),
        ),
        (
            Method::Options,
            "/items/42",
            StatusCode::NO_CONTENT,
            Some("GET, HEAD, OPTIONS"),
        ),
    ] {
        let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
        let client = TestClient::new(
            App::builder()
                .route_entry(get_item_route())
                .middleware(RoutingOrderMiddleware {
                    events: events.clone(),
                    before: "outer before",
                    after: "outer after",
                })
                .middleware(RoutingOrderMiddleware {
                    events: events.clone(),
                    before: "inner before",
                    after: "inner after",
                })
                .middleware(RequestIdMiddleware::new())
                .middleware(fastapi_rust::core::SecurityHeaders::new())
                .middleware(Cors::new().allow_origin("https://client.example"))
                .build(),
        );
        let response = client
            .request(method, path)
            .header("origin", "https://client.example")
            .send();
        assert_eq!(response.status(), status);
        assert_eq!(response.header_str("allow"), allow);
        assert!(response.header_str("x-request-id").is_some());
        assert_eq!(
            response.header_str("x-content-type-options"),
            Some("nosniff")
        );
        assert_eq!(
            response.header_str("access-control-allow-origin"),
            Some("https://client.example")
        );
        assert_eq!(
            events.snapshot(),
            ["outer before", "inner before", "inner after", "outer after"]
        );
        if status == StatusCode::OK {
            assert_eq!(response.json::<Item>().expect("item response").id, 42);
        }
    }
}

#[test]
fn middleware_routing_missing_route_short_circuit_still_finalizes_dependencies() {
    let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
    let client = TestClient::new(
        App::builder()
            .state(events.clone())
            .middleware(CleanupMiddleware(events.clone()))
            .middleware(AcquireAndStopMiddleware)
            .route_entry(cleanup_route_route())
            .build(),
    );
    let response = client.get("/missing").send();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.text(), "stopped by middleware");
    assert_eq!(
        response.header_str("x-resource-lifecycle"),
        Some("completed middleware")
    );
    assert_eq!(
        events.snapshot(),
        [
            "setup inner",
            "middleware stop",
            "middleware after",
            "cleanup inner"
        ]
    );
}

struct ObservedShortCircuit(CleanupEvents);

impl fastapi_rust::core::Middleware for ObservedShortCircuit {
    fn before<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> fastapi_rust::core::BoxFuture<'a, fastapi_rust::core::ControlFlow> {
        Box::pin(async move {
            let inner = DependsCleanup::<InnerResource>::from_request(ctx, req)
                .await
                .expect("short-circuit resource");
            inner.0.0.record("stop before");
            fastapi_rust::core::ControlFlow::Break(
                Response::with_status(StatusCode::FORBIDDEN)
                    .body(ResponseBody::Bytes(b"stopped".to_vec())),
            )
        })
    }

    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a Request,
        response: Response,
    ) -> fastapi_rust::core::BoxFuture<'a, Response> {
        Box::pin(async move {
            assert!(!self.0.snapshot().contains(&"cleanup inner"));
            self.0.record("own after");
            response.header("x-own-after", b"ran once".to_vec())
        })
    }
}

#[test]
fn middleware_routing_short_circuit_runs_own_after_before_prior_after_and_cleanup() {
    for path in ["/cleanup", "/missing"] {
        let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
        let client = TestClient::new(
            App::builder()
                .state(events.clone())
                .route_entry(cleanup_route_route())
                .middleware(RoutingOrderMiddleware {
                    events: events.clone(),
                    before: "outer before",
                    after: "outer after",
                })
                .middleware(ObservedShortCircuit(events.clone()))
                .middleware(RoutingOrderMiddleware {
                    events: events.clone(),
                    before: "later before",
                    after: "later after",
                })
                .build(),
        );
        let response = client.get(path).send();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.text(), "stopped");
        assert_eq!(response.header_str("x-own-after"), Some("ran once"));
        assert_eq!(
            events.snapshot(),
            [
                "outer before",
                "setup inner",
                "stop before",
                "own after",
                "outer after",
                "cleanup inner"
            ]
        );
    }
}

type ItemAlias = Item;

#[derive(JsonSchema)]
struct MissingItem {
    detail: String,
}

#[post("/batch", response(200, Vec<Item>, "Stored batch"))]
async fn create_batch(_cx: &Cx, items: Json<Vec<Item>>) -> Json<Vec<Item>> {
    items
}

#[post("/optional")]
async fn optional_count(_cx: &Cx, count: Option<Json<u32>>) -> Json<u32> {
    Json(count.map_or(0, |count| count.0))
}

#[post("/nullable-item")]
async fn nullable_item(_cx: &Cx, item: Json<Option<Item>>) -> Json<Option<Item>> {
    item
}

#[post("/counts")]
async fn counts(
    _cx: &Cx,
    counts: Json<std::collections::BTreeMap<String, Option<u32>>>,
) -> Json<std::collections::BTreeMap<String, Option<u32>>> {
    counts
}

#[get(
    "/aliases/{id:int}",
    response(200, ItemAlias, "An aliased item"),
    response(404, self::MissingItem, "Item missing")
)]
async fn aliased_item(_cx: &Cx, id: Path<i64>) -> Result<Json<ItemAlias>, HttpError> {
    if id.0 < 0 {
        let missing = MissingItem {
            detail: "Item missing".into(),
        };
        return Err(HttpError::not_found().with_detail(missing.detail));
    }
    Ok(Json(Item {
        id: id.0,
        name: "Aliased".into(),
        price: 1.0,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct FilterParams {
    search_term: String,
    #[serde(rename = "max", default)]
    page_size: usize,
    cursor: Option<String>,
    r#type: Option<String>,
}

struct PageHeader;
impl fastapi_rust::extract::HeaderName for PageHeader {
    const NAME: &'static str = "X-Page";
}

#[get("/protected/bearer")]
async fn protected_bearer(_cx: &Cx, token: BearerToken) -> Json<String> {
    Json(token.token().to_owned())
}

#[test]
fn required_bearer_extraction_has_served_security_metadata() {
    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(protected_bearer_route())
            .build(),
    );
    let missing = client.get("/protected/bearer").send();
    assert_eq!(missing.status_code(), 401);
    assert_eq!(missing.header_str("www-authenticate"), Some("Bearer"));
    let wrong_scheme = client
        .get("/protected/bearer")
        .header("authorization", "Basic dXNlcjpwYXNz")
        .send();
    assert_eq!(wrong_scheme.status_code(), 401);
    assert_eq!(wrong_scheme.header_str("www-authenticate"), Some("Bearer"));
    let valid = client
        .get("/protected/bearer")
        .header("authorization", "Bearer opaque-token")
        .send();
    assert_eq!(valid.status_code(), 200);
    assert_eq!(
        valid.json::<String>().expect("extracted token"),
        "opaque-token"
    );
    let document = client
        .get("/openapi.json")
        .send()
        .json::<serde_json::Value>()
        .expect("served OpenAPI");
    assert_eq!(
        document["paths"]["/protected/bearer"]["get"]["security"],
        serde_json::json!([{ "BearerToken": [] }]),
    );
    assert_eq!(
        document["components"]["securitySchemes"]["BearerToken"],
        serde_json::json!({ "type": "http", "scheme": "bearer" }),
    );
}

type AuthAlias = fastapi_rust::BearerToken;

#[get("/protected/basic")]
async fn protected_basic(_cx: &Cx, credentials: fastapi_rust::BasicAuth) -> Json<String> {
    Json(credentials.username)
}

#[get("/protected/oauth")]
async fn protected_oauth(_cx: &Cx, token: OAuth2PasswordBearer) -> Json<String> {
    Json(token.token().to_owned())
}

#[get("/protected/key")]
async fn protected_key(key: ApiKey) -> Json<bool> {
    Json(key.key() == "test-key")
}

#[get("/optional/key")]
async fn optional_key(key: Option<fastapi_rust::extract::ApiKey>) -> Json<bool> {
    Json(key.is_some())
}

#[test]
fn api_key_configuration_matches_extraction_and_served_contract() {
    for (config, location, name) in [
        (None, "header", "X-API-Key"),
        (
            Some(ApiKeyConfig::header("X-Service-Key")),
            "header",
            "X-Service-Key",
        ),
        (
            Some(ApiKeyConfig::query("access_key")),
            "query",
            "access_key",
        ),
        (
            Some(ApiKeyConfig::cookie("session_key")),
            "cookie",
            "session_key",
        ),
    ] {
        let mut builder = App::builder()
            .route_entry(protected_key_route())
            .route_entry(optional_key_route())
            .openapi(fastapi_rust::OpenApiConfig::new());
        let configured = config.is_some();
        if let Some(config) = config {
            builder = builder.state(config.with_description("Service credential"));
        }
        let app = builder.build();
        let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
        let client = TestClient::new(app);
        let document = client
            .get("/openapi.json")
            .send()
            .json::<serde_json::Value>()
            .unwrap();
        assert_eq!(exported, document);
        let scheme = &document["components"]["securitySchemes"]["ApiKey"];
        assert_eq!(scheme["type"], "apiKey");
        assert_eq!(scheme["in"], location);
        assert_eq!(scheme["name"], name);
        assert_eq!(
            scheme["description"].as_str(),
            configured.then_some("Service credential")
        );
        assert_eq!(
            document["paths"]["/protected/key"]["get"]["security"],
            serde_json::json!([{"ApiKey": []}])
        );
        assert_eq!(
            document["paths"]["/optional/key"]["get"]["security"],
            serde_json::json!([{}, {"ApiKey": []}])
        );
        assert_eq!(client.get("/protected/key").send().status_code(), 401);
        assert!(!client.get("/optional/key").send().json::<bool>().unwrap());
        let request = match location {
            "query" => client.get(&format!("/protected/key?{name}=test-key")),
            "cookie" => client
                .get("/protected/key")
                .header("cookie", format!("{name}=test-key")),
            _ => client.get("/protected/key").header(name, "test-key"),
        };
        assert!(request.send().json::<bool>().unwrap());
        if configured {
            let wrong = client
                .get("/protected/key")
                .header("X-API-Key", "test-key")
                .send();
            assert_eq!(wrong.status_code(), 401);
        }
    }
}

#[test]
fn password_flow_uses_configured_endpoints_and_available_scopes() {
    let app = App::builder()
        .route_entry(protected_oauth_route())
        .state(
            fastapi_rust::OAuth2PasswordBearerConfig::new("/auth/token")
                .with_refresh_url("/auth/refresh")
                .with_scheme_name("Accounts")
                .with_description("Account authentication")
                .with_scope("read", "Read account"),
        )
        .build();
    let document = serde_json::to_value(app.openapi_builder().build()).unwrap();
    assert_eq!(
        document["components"]["securitySchemes"],
        serde_json::json!({
            "Accounts": {"type": "oauth2", "description": "Account authentication", "flows": {
                "password": {"tokenUrl": "/auth/token", "refreshUrl": "/auth/refresh",
                    "scopes": {"read": "Read account"}}
            }}
        })
    );
    assert_eq!(
        document["paths"]["/protected/oauth"]["get"]["security"],
        serde_json::json!([{"Accounts": []}])
    );
}

#[get("/protected/alias")]
async fn protected_alias(_cx: &Cx, token: AuthAlias) -> Json<String> {
    Json(token.token().to_owned())
}

#[get("/optional/auth")]
async fn optional_auth(_cx: &Cx, token: Option<AuthAlias>) -> Json<Option<String>> {
    Json(token.map(|token| token.token().to_owned()))
}

#[get("/optional/basic")]
async fn optional_basic(_cx: &Cx, credentials: Option<BasicAuth>) -> Json<Option<String>> {
    Json(credentials.map(|credentials| credentials.username))
}

#[get("/protected/mixed")]
async fn mixed_auth(_cx: &Cx, token: AuthAlias, credentials: Option<BasicAuth>) -> Json<String> {
    Json(format!(
        "{}:{}",
        token.token(),
        credentials.map_or_else(String::new, |credentials| credentials.username),
    ))
}

#[get("/protected/conjunction")]
async fn conjoined_auth(_cx: &Cx, token: AuthAlias, oauth: OAuth2PasswordBearer) -> Json<String> {
    Json(format!("{}:{}", token.token(), oauth.token()))
}

fn auth_app() -> App {
    App::builder()
        .openapi(fastapi_rust::OpenApiConfig::new())
        .route_entry(protected_bearer_route())
        .route_entry(protected_basic_route())
        .route_entry(protected_oauth_route())
        .route_entry(protected_alias_route())
        .route_entry(optional_auth_route())
        .route_entry(optional_basic_route())
        .route_entry(mixed_auth_route())
        .route_entry(conjoined_auth_route())
        .route_entry(get_item_route())
        .build()
}

#[test]
fn builtin_authentication_schemes_match_required_runtime_extraction() {
    let client = TestClient::new(auth_app());
    for (path, header, value, scheme, challenge) in [
        (
            "/protected/basic",
            "Basic dXNlcjpwYXNz",
            "user",
            "BasicAuth",
            "Basic realm=\"api\"",
        ),
        (
            "/protected/oauth",
            "Bearer oauth-token",
            "oauth-token",
            "OAuth2PasswordBearer",
            "Bearer",
        ),
        (
            "/protected/alias",
            "Bearer aliased-token",
            "aliased-token",
            "BearerToken",
            "Bearer",
        ),
    ] {
        let missing = client.get(path).send();
        assert_eq!(missing.status_code(), 401);
        assert_eq!(missing.header_str("www-authenticate"), Some(challenge));
        let valid = client.get(path).header("authorization", header).send();
        assert_eq!(valid.status_code(), 200);
        assert_eq!(
            valid.json::<String>().expect("extracted credentials"),
            value
        );
        let document = client
            .get("/openapi.json")
            .send()
            .json::<serde_json::Value>()
            .expect("served auth metadata");
        assert_eq!(
            document["paths"][path]["get"]["security"],
            serde_json::json!([{ (scheme): [] }]),
        );
    }
    for header in ["Bearer wrong-scheme", "Basic !!!!", "Basic dXNlcg=="] {
        let invalid = client
            .get("/protected/basic")
            .header("authorization", header)
            .send();
        assert_eq!(invalid.status_code(), 401);
        assert_eq!(
            invalid.header_str("www-authenticate"),
            Some("Basic realm=\"api\"")
        );
    }
    for header in ["Basic dXNlcjpwYXNz", "Bearer"] {
        let invalid = client
            .get("/protected/oauth")
            .header("authorization", header)
            .send();
        assert_eq!(invalid.status_code(), 401);
        assert_eq!(invalid.header_str("www-authenticate"), Some("Bearer"));
    }
    let document = client
        .get("/openapi.json")
        .send()
        .json::<serde_json::Value>()
        .expect("served schemes");
    let schemes = document["components"]["securitySchemes"]
        .as_object()
        .expect("scheme map");
    assert_eq!(schemes.len(), 3);
    assert_eq!(
        schemes["BasicAuth"],
        serde_json::json!({"type": "http", "scheme": "basic"})
    );
    assert_eq!(
        schemes["BearerToken"],
        serde_json::json!({"type": "http", "scheme": "bearer"})
    );
    assert_eq!(
        schemes["OAuth2PasswordBearer"],
        serde_json::json!({"type": "oauth2", "flows": {"password": {"tokenUrl": "/token", "scopes": {}}}}),
    );
    assert!(
        document["paths"]["/items/{id}"]["get"]
            .get("security")
            .is_none()
    );
}

#[test]
fn optional_authentication_documents_anonymous_access_without_weakening_required_auth() {
    let client = TestClient::new(auth_app());
    for (path, scheme, valid_header, expected, other_scheme, malformed) in [
        (
            "/optional/auth",
            "BearerToken",
            "Bearer optional-token",
            "optional-token",
            "Basic dXNlcjpwYXNz",
            "Bearer",
        ),
        (
            "/optional/basic",
            "BasicAuth",
            "Basic dXNlcjpwYXNz",
            "user",
            "Bearer token",
            "Basic !!!!",
        ),
    ] {
        for header in [None, Some(other_scheme)] {
            let response = match header {
                Some(header) => client.get(path).header("authorization", header).send(),
                None => client.get(path).send(),
            };
            assert_eq!(response.status_code(), 200);
            assert_eq!(
                response
                    .json::<Option<String>>()
                    .expect("optional credentials"),
                None
            );
        }
        let invalid = client.get(path).header("authorization", malformed).send();
        assert_eq!(invalid.status_code(), 401);
        assert!(invalid.header_str("www-authenticate").is_some());
        let valid = client
            .get(path)
            .header("authorization", valid_header)
            .send();
        assert_eq!(valid.status_code(), 200);
        assert_eq!(
            valid
                .json::<Option<String>>()
                .expect("optional valid credentials"),
            Some(expected.to_owned())
        );
        let document = client
            .get("/openapi.json")
            .send()
            .json::<serde_json::Value>()
            .expect("optional metadata");
        assert_eq!(
            document["paths"][path]["get"]["security"],
            serde_json::json!([{}, {(scheme): []}])
        );
    }
    assert_eq!(client.get("/protected/mixed").send().status_code(), 401);
    assert_eq!(
        client
            .get("/protected/mixed")
            .header("authorization", "Basic dXNlcjpwYXNz")
            .send()
            .status_code(),
        401,
    );
    let valid = client
        .get("/protected/mixed")
        .header("authorization", "Bearer required-token")
        .send();
    assert_eq!(valid.status_code(), 200);
    assert_eq!(
        valid
            .json::<String>()
            .expect("required token with absent optional Basic"),
        "required-token:"
    );
    let document = client
        .get("/openapi.json")
        .send()
        .json::<serde_json::Value>()
        .expect("mixed metadata");
    assert_eq!(
        document["paths"]["/protected/mixed"]["get"]["security"],
        serde_json::json!([{"BearerToken": []}])
    );
}

fn explicit_security_app() -> App {
    use fastapi_rust::openapi::{ApiKeyLocation, OAuthFlows, OAuthPasswordFlow, SecurityScheme};

    let manual = fastapi_rust::fastapi_core::RouteEntry::from_route(
        fastapi_rust::fastapi_router::Route::new(Method::Get, "/manual/auth")
            .security_scheme("ApiKey"),
        |_ctx, request| {
            let response = if request
                .headers()
                .get("x-api-key")
                .is_some_and(|key| !key.is_empty())
            {
                Response::ok()
            } else {
                Response::with_status(StatusCode::UNAUTHORIZED)
            };
            Box::pin(std::future::ready(response))
        },
    )
    .security_scheme(
        "ApiKey",
        SecurityScheme::ApiKey {
            name: "x-api-key".to_owned(),
            location: ApiKeyLocation::Header,
            description: Some("Application-provided API key".to_owned()),
        },
    );
    let oauth = protected_oauth_route().security_scheme(
        "OAuth2PasswordBearer",
        SecurityScheme::OAuth2 {
            flows: Box::new(OAuthFlows {
                password: Some(OAuthPasswordFlow {
                    token_url: "/sessions/token".to_owned(),
                    refresh_url: Some("/sessions/refresh".to_owned()),
                    scopes: std::collections::HashMap::from([(
                        "read:reports".to_owned(),
                        "Read reports".to_owned(),
                    )]),
                }),
                ..OAuthFlows::default()
            }),
            description: Some("Explicit application metadata".to_owned()),
        },
    );
    App::builder()
        .openapi(fastapi_rust::OpenApiConfig::new())
        .route_entry(manual)
        .route_entry(oauth)
        .build()
}

#[test]
fn explicit_manual_security_definitions_are_served() {
    let client = TestClient::new(explicit_security_app());
    assert_eq!(client.get("/manual/auth").send().status_code(), 401);
    assert_eq!(
        client
            .get("/manual/auth")
            .header("x-api-key", "")
            .send()
            .status_code(),
        401
    );
    assert_eq!(
        client
            .get("/manual/auth")
            .header("x-api-key", "application-key")
            .send()
            .status_code(),
        200
    );
    let document = client
        .get("/openapi.json")
        .send()
        .json::<serde_json::Value>()
        .expect("explicit metadata");
    assert_eq!(
        document["paths"]["/manual/auth"]["get"]["security"],
        serde_json::json!([{"ApiKey": []}])
    );
    let schemes = &document["components"]["securitySchemes"];
    assert_eq!(schemes["ApiKey"]["type"], "apiKey");
    assert_eq!(schemes["ApiKey"]["name"], "x-api-key");
    assert_eq!(schemes["ApiKey"]["in"], "header");
}

#[test]
fn explicit_oauth_metadata_preserves_runtime_extraction() {
    let client = TestClient::new(explicit_security_app());
    let valid = client
        .get("/protected/oauth")
        .header("authorization", "Bearer opaque-token")
        .send();
    assert_eq!(valid.status_code(), 200);
    assert_eq!(
        valid.json::<String>().expect("unchanged OAuth extraction"),
        "opaque-token"
    );
    let document = client
        .get("/openapi.json")
        .send()
        .json::<serde_json::Value>()
        .expect("explicit OAuth metadata");
    let schemes = &document["components"]["securitySchemes"];
    assert_eq!(
        schemes["OAuth2PasswordBearer"]["flows"]["password"]["tokenUrl"],
        "/sessions/token"
    );
    assert_eq!(
        schemes["OAuth2PasswordBearer"]["flows"]["password"]["refreshUrl"],
        "/sessions/refresh"
    );
    assert_eq!(
        schemes["OAuth2PasswordBearer"]["flows"]["password"]["scopes"]["read:reports"],
        "Read reports"
    );
    assert_eq!(
        document["paths"]["/protected/oauth"]["get"]["security"],
        serde_json::json!([{"OAuth2PasswordBearer": []}])
    );
}

#[test]
fn required_authentication_extractors_form_a_conjunction() {
    let client = TestClient::new(auth_app());
    assert_eq!(
        client.get("/protected/conjunction").send().status_code(),
        401
    );
    let valid = client
        .get("/protected/conjunction")
        .header("authorization", "Bearer shared-token")
        .send();
    assert_eq!(valid.status_code(), 200);
    assert_eq!(
        valid.json::<String>().expect("both extractors ran"),
        "shared-token:shared-token"
    );
    let document = client
        .get("/openapi.json")
        .send()
        .json::<serde_json::Value>()
        .expect("conjoined metadata");
    assert_eq!(
        document["paths"]["/protected/conjunction"]["get"]["security"],
        serde_json::json!([{"BearerToken": [], "OAuth2PasswordBearer": []}]),
    );
}

struct TraceHeader;
impl fastapi_rust::extract::HeaderName for TraceHeader {
    const NAME: &'static str = "X-Trace";
}

#[get("/filters")]
async fn filters(
    _cx: &Cx,
    query: Query<FilterParams>,
    page: fastapi_rust::extract::NamedHeader<u32, PageHeader>,
    trace: Option<fastapi_rust::extract::NamedHeader<String, TraceHeader>>,
) -> Json<String> {
    Json(format!(
        "{}:{}:{}:{}:{}:{}",
        query.0.search_term,
        query.0.page_size,
        query.0.cursor.unwrap_or_default(),
        page.value,
        trace.map_or_else(String::new, |trace| trace.value),
        query.0.r#type.unwrap_or_default()
    ))
}

#[get("/optional-filters")]
async fn optional_filters(_cx: &Cx, query: Option<Query<FilterParams>>) -> Json<bool> {
    Json(query.is_some())
}

fn schema_app() -> App {
    App::builder()
        .openapi(fastapi_rust::OpenApiConfig::new())
        .route_entry(create_batch_route())
        .route_entry(optional_count_route())
        .route_entry(nullable_item_route())
        .route_entry(counts_route())
        .route_entry(aliased_item_route())
        .route_entry(filters_route())
        .route_entry(optional_filters_route())
        .build()
}

#[test]
fn openapi_validation_response_matches_runtime_and_extractor_optionality() {
    use serde_json::{Value, json};

    let client = TestClient::new(schema_app());
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let paths = &spec["paths"];
    let schema =
        &paths["/batch"]["post"]["responses"]["422"]["content"]["application/json"]["schema"];
    for (path, method) in [
        ("/nullable-item", "post"),
        ("/aliases/{id}", "get"),
        ("/filters", "get"),
        ("/optional", "post"),
        ("/optional-filters", "get"),
    ] {
        assert_eq!(
            paths[path][method]["responses"]["422"]["content"]["application/json"]["schema"],
            *schema
        );
    }
    assert_eq!(schema["required"], json!(["detail"]));
    let detail = &schema["properties"]["detail"];
    assert_eq!(detail["type"], "array");
    assert_eq!(detail["items"]["required"], json!(["loc", "msg", "type"]));
    let properties = &detail["items"]["properties"];
    let location = &properties["loc"]["items"]["anyOf"];
    assert_eq!(location[0]["type"], "string");
    assert_eq!(location[1]["type"], "integer");
    assert_eq!(properties["input"], true);
    assert_eq!(properties["ctx"]["type"], "object");

    let response = client.get("/filters").send();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let actual: Value = response.json().unwrap();
    let first = &actual["detail"][0];
    assert!(first["msg"].is_string());
    assert!(first["type"].is_string());
    assert_eq!(first["loc"][0], "query");
}

mod body_read_control {
    use super::*;
    use fastapi_rust::extract::JsonExtractError;
    use fastapi_rust::{Body, Request, RequestContext};
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    #[post("/body-control/optional")]
    async fn optional(body: Option<Json<u32>>, calls: State<Arc<AtomicUsize>>) -> Json<u32> {
        calls.0.fetch_add(1, Ordering::SeqCst);
        Json(body.map_or(0, |value| value.0))
    }

    #[post("/body-control/shared")]
    async fn shared(
        first: Json<u32>,
        second: Json<u32>,
        calls: State<Arc<AtomicUsize>>,
    ) -> Json<u32> {
        calls.0.fetch_add(1, Ordering::SeqCst);
        Json(first.0 + second.0)
    }

    fn app() -> App {
        App::builder()
            .state(Arc::new(AtomicUsize::new(0)))
            .exception_handler::<JsonExtractError, _>(|_, error| {
                let (status, detail) = match error {
                    JsonExtractError::Cancelled => (StatusCode::CLIENT_CLOSED_REQUEST, "cancelled"),
                    JsonExtractError::DeadlineExceeded => (StatusCode::GATEWAY_TIMEOUT, "deadline"),
                    other => return other.into_response(),
                };
                Response::with_status(status)
                    .header("x-body-control", detail.as_bytes().to_vec())
                    .body_text(detail)
            })
            .route_entry(optional_route())
            .route_entry(shared_route())
            .build()
    }

    fn request(path: &str, body: Body) -> Request {
        let mut request = Request::new(Method::Post, path);
        request
            .headers_mut()
            .insert("content-type", b"application/json".to_vec());
        request.set_body(body);
        request
    }

    fn assert_rejection(response: &Response, status: StatusCode, detail: &[u8]) {
        assert_eq!(response.status(), status);
        assert!(
            response
                .headers()
                .iter()
                .any(|(name, value)| name == "x-body-control" && value == detail),
            "the exact JsonExtractError must reach its registered exception handler"
        );
    }

    const CASES: [(&str, &[u8]); 2] = [
        ("/body-control/optional", b"42"),
        ("/body-control/shared", br#"{"first":40,"second":2}"#),
    ];

    #[test]
    fn macro_body_readers_reject_cancellation_during_a_ready_read_before_calling_handlers() {
        let app = app();
        for (path, wire) in CASES {
            let ctx = RequestContext::new(Cx::for_testing(), 1);
            let cancel = ctx.cx().clone();
            let chunks = [Ok(wire.to_vec())].into_iter().inspect(move |_| {
                cancel.cancel_fast(asupersync::types::CancelKind::User);
            });
            let mut request = request(path, Body::streaming(asupersync::stream::iter(chunks)));
            let response = futures_executor::block_on(async {
                let response = app.handle(&ctx, &mut request).await;
                ctx.run_request_cleanups().await;
                response
            });
            assert_rejection(&response, StatusCode::CLIENT_CLOSED_REQUEST, b"cancelled");
        }
        assert_eq!(
            app.get_state::<Arc<AtomicUsize>>()
                .unwrap()
                .load(Ordering::SeqCst),
            0
        );

        let client = TestClient::new(app);
        for (path, wire) in CASES {
            let response = client
                .post(path)
                .header("content-type", "application/json")
                .body(wire.to_vec())
                .send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<u32>().unwrap(), 42);
        }
    }

    #[test]
    fn macro_body_readers_preserve_typed_deadlines_without_consuming_input() {
        let app = app();
        for (path, wire) in CASES {
            let reads = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&reads);
            let chunks = [Ok(wire.to_vec())].into_iter().inspect(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            });
            let mut request = request(path, Body::streaming(asupersync::stream::iter(chunks)));
            let ctx =
                RequestContext::new(Cx::for_testing(), 1).with_deadline(asupersync::Time::ZERO);
            let response = futures_executor::block_on(async {
                let response = app.handle(&ctx, &mut request).await;
                ctx.run_request_cleanups().await;
                response
            });
            assert_rejection(&response, StatusCode::GATEWAY_TIMEOUT, b"deadline");
            assert_eq!(reads.load(Ordering::SeqCst), 0);
        }
        assert_eq!(
            app.get_state::<Arc<AtomicUsize>>()
                .unwrap()
                .load(Ordering::SeqCst),
            0
        );
    }

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn macro_body_readers_return_control_before_draining_a_ready_upload() {
        let app = app();
        for (path, wire) in CASES {
            let reads = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&reads);
            let chunks = (0..1024)
                .map(move |_| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(Vec::new())
                })
                .chain([Ok(wire.to_vec())]);
            let mut request = request(path, Body::streaming(asupersync::stream::iter(chunks)));
            let ctx = RequestContext::new(Cx::for_testing(), 1);
            let mut handling = Box::pin(app.handle(&ctx, &mut request));
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut task = Context::from_waker(&waker);
            assert!(handling.as_mut().poll(&mut task).is_pending());
            let before = reads.load(Ordering::SeqCst);
            assert!((1..1024).contains(&before));
            assert!(wakes.0.load(Ordering::SeqCst) > 0);
            ctx.cx().cancel_fast(asupersync::types::CancelKind::User);
            let Poll::Ready(response) = handling.as_mut().poll(&mut task) else {
                panic!("cancelled request must finish without another body read");
            };
            assert_rejection(&response, StatusCode::CLIENT_CLOSED_REQUEST, b"cancelled");
            assert_eq!(reads.load(Ordering::SeqCst), before);
            drop(handling);
            futures_executor::block_on(ctx.run_request_cleanups());
        }
        assert_eq!(
            app.get_state::<Arc<AtomicUsize>>()
                .unwrap()
                .load(Ordering::SeqCst),
            0
        );
    }
}

#[test]
fn optional_json_preserves_typed_exception_handlers_and_absence() {
    use fastapi_rust::extract::JsonExtractError;
    let client = TestClient::new(
        App::builder()
            .exception_handler::<JsonExtractError, _>(|_, error| {
                let detail = match error {
                    JsonExtractError::DeserializeError { .. } => "invalid optional JSON",
                    JsonExtractError::UnsupportedMediaType { .. } => "wrong optional media type",
                    _ => "other JSON rejection",
                };
                Response::with_status(StatusCode::CONFLICT).body_text(detail)
            })
            .route_entry(optional_count_route())
            .build(),
    );
    for body in [None, Some("null")] {
        let response = match body {
            None => client.post("/optional").send(),
            Some(body) => client
                .post("/optional")
                .header("content-type", "application/json")
                .body(body)
                .send(),
        };
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<u32>().unwrap(), 0);
    }
    let malformed = client
        .post("/optional")
        .header("content-type", "application/json")
        .body("{ malformed")
        .send();
    assert_eq!(malformed.status(), StatusCode::CONFLICT);
    assert_eq!(malformed.text(), "invalid optional JSON");
    let wrong_type = client
        .post("/optional")
        .header("content-type", "text/plain")
        .body("1")
        .send();
    assert_eq!(wrong_type.status(), StatusCode::CONFLICT);
    assert_eq!(wrong_type.text(), "wrong optional media type");
}

#[test]
fn openapi_validation_response_respects_declared_responses_and_exception_handlers() {
    use fastapi_rust::core::{PathExtractError, QueryExtractError};
    use serde_json::Value;

    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .exception_handler::<PathExtractError, _>(|_, _| {
                Response::with_status(StatusCode::BAD_REQUEST)
            })
            .exception_handler::<QueryExtractError, _>(|_, _| {
                Response::with_status(StatusCode::BAD_REQUEST)
            })
            .route_entry(small_path_route())
            .route_entry(filters_route())
            .route_entry(create_batch_route().response_schema::<String>(422, "Custom errors"))
            .build(),
    );
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let paths = &spec["paths"];
    assert!(
        paths["/small/{id}"]["get"]["responses"]
            .get("422")
            .is_none()
    );
    assert_eq!(
        client.get("/small/bad").send().status(),
        StatusCode::BAD_REQUEST
    );
    // The header extractor can still reject independently of the query handler.
    assert!(paths["/filters"]["get"]["responses"].get("422").is_some());
    let declared = &paths["/batch"]["post"]["responses"]["422"];
    assert_eq!(declared["description"], "Custom errors");
    assert_eq!(
        declared["content"]["application/json"]["schema"]["type"],
        "string"
    );
}

type SmallPathId = std::primitive::u32;

#[get("/small/{id}")]
async fn small_path(_cx: &Cx, id: Path<SmallPathId>) -> Json<u32> {
    Json(id.0)
}

#[post("/small/{id}")]
async fn string_path(_cx: &Cx, id: Path<String>) -> Json<String> {
    Json(id.0)
}

#[get("/pairs/{label}/{id}")]
async fn tuple_path(_cx: &Cx, values: Path<(String, i64)>) -> Json<String> {
    Json(format!("{}:{}", values.0.0, values.0.1))
}

#[derive(Deserialize, JsonSchema)]
struct NamedPath {
    #[serde(rename = "userId", default)]
    user_id: Option<u32>,
    r#type: String,
}

type NamedPathAlias = NamedPath;

#[get("/named/{type}/{userId}")]
async fn named_path(_cx: &Cx, values: Path<NamedPathAlias>) -> Json<String> {
    Json(format!(
        "{}:{}",
        values.0.r#type,
        values.0.user_id.unwrap_or_default()
    ))
}

#[get("/nullable/{type}/{userId}")]
async fn nullable_path(_cx: &Cx, values: Path<Option<NamedPath>>) -> Json<String> {
    Json(values.0.map_or_else(String::new, |values| {
        format!("{}:{}", values.r#type, values.user_id.unwrap_or_default())
    }))
}

#[get("/maybe/{id}")]
async fn optional_path(_cx: &Cx, value: Option<Path<i64>>) -> Json<Option<i64>> {
    Json(value.map(|value| value.0))
}

#[get("/wild/{*id}")]
async fn wildcard_path(_cx: &Cx, value: Path<i64>) -> Json<i64> {
    Json(value.0)
}

#[get("/uuid/{id:uuid}")]
async fn uuid_path(_cx: &Cx, value: Path<String>) -> Json<String> {
    Json(value.0)
}

fn path_schema_app() -> App {
    App::builder()
        .openapi(fastapi_rust::OpenApiConfig::new())
        .route_entry(small_path_route())
        .route_entry(string_path_route())
        .route_entry(tuple_path_route())
        .route_entry(named_path_route())
        .route_entry(nullable_path_route())
        .route_entry(optional_path_route())
        .route_entry(wildcard_path_route())
        .route_entry(uuid_path_route())
        .build()
}

#[get("/widgets/{id}/{type}")]
async fn inferred_parameters(
    r#type: String,
    verbose: Option<bool>,
    limit: u8,
    id: core::primitive::u128,
) -> Json<serde_json::Value> {
    Json(serde_json::json!([id.to_string(), r#type, limit, verbose]))
}

#[test]
fn plain_scalars_bind_by_name_validate_together_and_describe_the_wire_contract() {
    use serde_json::{Value, json};
    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(inferred_parameters_route())
            .build(),
    );
    let uri = format!("/widgets/{}/cpu?limit=4&limit=8", u128::MAX);
    let success = client.get(&uri).send();
    assert_eq!(success.status().as_u16(), 200);
    assert_eq!(
        success.json::<Value>().unwrap(),
        json!([u128::MAX.to_string(), "cpu", 4, null])
    );
    let explicit = client.get(&format!("{uri}&verbose=true")).send();
    assert_eq!(explicit.json::<Value>().unwrap()[3], true);
    let invalid = client.get("/widgets/oops/cpu?verbose=nope").send();
    assert_eq!(invalid.status().as_u16(), 422);
    let body = invalid.json::<Value>().unwrap();
    let locations: Vec<_> = body["detail"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["loc"])
        .collect();
    assert_eq!(
        locations,
        vec![
            &json!(["query", "verbose"]),
            &json!(["query", "limit"]),
            &json!(["path", "id"])
        ]
    );
    let spec = client.get("/openapi.json").send().json::<Value>().unwrap();
    let operation = &spec["paths"]["/widgets/{id}/{type}"]["get"];
    assert!(operation["responses"]["422"].is_object());
    let parameters = operation["parameters"].as_array().unwrap();
    assert_eq!(parameters.len(), 4);
    for (name, location, required, kind) in [
        ("id", "path", true, "integer"),
        ("type", "path", true, "string"),
        ("limit", "query", true, "integer"),
        ("verbose", "query", false, "boolean"),
    ] {
        let p = parameters.iter().find(|p| p["name"] == name).unwrap();
        assert_eq!(p["in"], location);
        assert_eq!(p["required"], required);
        assert_eq!(p["schema"]["type"], kind);
    }
}

fn assert_path_parameters(spec: &serde_json::Value, path: &str, expected: &[(&str, &str, &str)]) {
    let parameters = spec["paths"][path]["get"]["parameters"]
        .as_array()
        .expect("path parameters");
    assert_eq!(parameters.len(), expected.len(), "{path}");
    for (parameter, (name, kind, format)) in parameters.iter().zip(expected) {
        assert_eq!(parameter["name"], *name, "{path}");
        assert_eq!(parameter["in"], "path");
        assert_eq!(parameter["required"], true);
        assert_eq!(parameter["schema"]["type"], *kind, "{path}");
        assert_eq!(
            parameter["schema"]["format"].as_str().unwrap_or_default(),
            *format,
            "{path}"
        );
        assert!(parameter["schema"]["anyOf"].is_null());
    }
}

#[test]
fn served_path_schemas_follow_scalar_alias_tuple_order_and_named_serde_fields() {
    let client = TestClient::new(path_schema_app());
    let spec: serde_json::Value = client
        .get("/openapi.json")
        .send()
        .json()
        .expect("served OpenAPI");
    assert_path_parameters(&spec, "/small/{id}", &[("id", "integer", "uint32")]);
    assert_path_parameters(
        &spec,
        "/pairs/{label}/{id}",
        &[("label", "string", ""), ("id", "integer", "int64")],
    );
    assert_path_parameters(
        &spec,
        "/named/{type}/{userId}",
        &[("type", "string", ""), ("userId", "integer", "uint32")],
    );
    assert_eq!(
        spec["paths"]["/small/{id}"]["post"]["parameters"][0]["schema"]["type"],
        "string"
    );
    for id in [0, u32::MAX] {
        let response = client.get(&format!("/small/{id}")).send();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.json::<u32>().expect("scalar alias"), id);
    }
    assert_eq!(client.get("/small/-1").send().status().as_u16(), 422);
    assert_eq!(
        client.get("/small/4294967296").send().status().as_u16(),
        422
    );
    assert_eq!(
        client
            .post("/small/raw-text")
            .send()
            .json::<String>()
            .expect("string path"),
        "raw-text"
    );
    assert_eq!(
        client
            .get("/pairs/chapter/-7")
            .send()
            .json::<String>()
            .expect("tuple path"),
        "chapter:-7"
    );
    let invalid_tuple = client.get("/pairs/chapter/not-an-integer").send();
    assert_eq!(invalid_tuple.status().as_u16(), 422);
    assert_eq!(
        invalid_tuple
            .json::<serde_json::Value>()
            .expect("tuple error")["detail"][0]["loc"],
        serde_json::json!(["path", "id"])
    );
    assert_eq!(
        client
            .get("/named/book/19")
            .send()
            .json::<String>()
            .expect("named path"),
        "book:19"
    );
    let invalid_named = client.get("/named/book/not-an-integer").send();
    assert_eq!(invalid_named.status().as_u16(), 422);
    assert_eq!(
        invalid_named
            .json::<serde_json::Value>()
            .expect("named error")["detail"][0]["loc"],
        serde_json::json!(["path", "userId"])
    );
}

#[test]
fn path_schemas_keep_optional_values_required_and_normalize_wildcard_names() {
    let client = TestClient::new(path_schema_app());
    let spec: serde_json::Value = client
        .get("/openapi.json")
        .send()
        .json()
        .expect("served OpenAPI");
    for path in ["/maybe/{id}", "/wild/{id}"] {
        let parameters = spec["paths"][path]["get"]["parameters"]
            .as_array()
            .expect("one typed path parameter");
        assert_eq!(parameters.len(), 1);
        assert_eq!(parameters[0]["name"], "id");
        assert_eq!(parameters[0]["in"], "path");
        assert_eq!(parameters[0]["required"], true);
        assert_eq!(parameters[0]["schema"]["type"], "integer");
        assert_eq!(parameters[0]["schema"]["format"], "int64");
    }
    assert!(spec["paths"]["/wild/{*id}"].is_null());
    let named = &spec["paths"]["/nullable/{type}/{userId}"]["get"]["parameters"];
    assert_eq!(
        named.as_array().expect("nullable named parameters").len(),
        2
    );
    assert_eq!(named[0]["schema"]["type"], "string");
    assert_eq!(named[1]["schema"]["type"], "integer");
    assert_eq!(named[1]["schema"]["format"], "uint32");
    assert_eq!(named[0]["required"], true);
    assert_eq!(named[1]["required"], true);
    assert!(named[0]["schema"]["anyOf"].is_null());
    assert!(named[1]["schema"]["anyOf"].is_null());
    assert_eq!(
        client
            .get("/nullable/book/23")
            .send()
            .json::<String>()
            .expect("nullable named path"),
        "book:23"
    );
    assert_eq!(
        client.get("/nullable/book/bad").send().status().as_u16(),
        422
    );
    assert_eq!(
        client
            .get("/wild/7")
            .send()
            .json::<i64>()
            .expect("wildcard id"),
        7
    );
    assert_eq!(client.get("/wild/a/b").send().status().as_u16(), 422);
    assert_eq!(
        client
            .get("/maybe/42")
            .send()
            .json::<Option<i64>>()
            .expect("optional id"),
        Some(42)
    );
    let malformed_optional = client.get("/maybe/bad").send();
    assert_eq!(malformed_optional.status().as_u16(), 200);
    assert_eq!(
        malformed_optional
            .json::<Option<i64>>()
            .expect("optional extraction policy"),
        None
    );
}

#[test]
fn typed_path_metadata_preserves_manual_examples_and_explicit_converter_guards() {
    let mut route = fastapi_rust::router::Route::new(Method::Get, "/manual/{id}");
    route.path_params[0] = route.path_params[0]
        .clone()
        .with_title("Record identifier")
        .with_description("Identifier supplied by the caller")
        .deprecated()
        .with_named_example("small", serde_json::json!(1));
    let manual = fastapi_rust::fastapi_core::RouteEntry::from_route(route, |_ctx, _req| {
        Box::pin(std::future::ready(Response::ok()))
    })
    .path_schema::<i32>(&["id"]);
    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(manual)
            .route_entry(uuid_path_route())
            .route_entry(aliased_item_route())
            .get("/untyped/{id:int}", |_ctx, _req| async { Response::ok() })
            .build(),
    );
    let spec: serde_json::Value = client
        .get("/openapi.json")
        .send()
        .json()
        .expect("served OpenAPI");
    let parameters = spec["paths"]["/manual/{id}"]["get"]["parameters"]
        .as_array()
        .expect("one manually described path parameter");
    assert_eq!(parameters.len(), 1);
    let parameter = &parameters[0];
    assert_eq!(parameter["name"], "id");
    assert_eq!(parameter["required"], true);
    assert_eq!(parameter["schema"]["type"], "integer");
    assert_eq!(parameter["schema"]["format"], "int32");
    assert_eq!(parameter["title"], "Record identifier");
    assert_eq!(
        parameter["description"],
        "Identifier supplied by the caller"
    );
    assert_eq!(parameter["deprecated"], true);
    assert!(parameter["example"].is_null());
    assert_eq!(parameter["examples"]["small"]["value"], 1);
    for path in ["/aliases/{id}", "/untyped/{id}"] {
        let schema = &spec["paths"][path]["get"]["parameters"][0]["schema"];
        assert_eq!(schema["type"], "integer");
        assert_eq!(schema["format"], "int64");
    }
    let uuid = "123e4567-e89b-12d3-a456-426614174000";
    let uuid_schema = &spec["paths"]["/uuid/{id}"]["get"]["parameters"][0]["schema"];
    assert_eq!(uuid_schema["type"], "string");
    assert_eq!(uuid_schema["format"], "uuid");
    assert_eq!(
        client
            .get(&format!("/uuid/{uuid}"))
            .send()
            .json::<String>()
            .expect("validated UUID"),
        uuid
    );
    assert_eq!(client.get("/uuid/bad").send().status().as_u16(), 404);
    assert_eq!(
        client
            .get("/aliases/not-an-integer")
            .send()
            .status()
            .as_u16(),
        404
    );
    assert_eq!(client.get("/untyped/bad").send().status().as_u16(), 404);
}

#[test]
fn served_openapi_nullable_models_and_map_values_match_real_json_requests() {
    let client = TestClient::new(schema_app());
    let spec: serde_json::Value = client
        .get("/openapi.json")
        .send()
        .json()
        .expect("served OpenAPI");
    let operation = &spec["paths"]["/nullable-item"]["post"];
    assert_eq!(operation["requestBody"]["required"], true);
    let body_schema = &operation["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(body_schema["anyOf"][0]["type"], "object");
    assert_eq!(body_schema["anyOf"][1]["type"], "null");
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"],
        *body_schema
    );
    let absent: Option<Item> = None;
    let null_response = client.post("/nullable-item").json(&absent).send();
    assert_eq!(null_response.status().as_u16(), 200);
    assert_eq!(
        null_response
            .json::<Option<Item>>()
            .expect("null JSON response"),
        None
    );
    let present = Some(Item {
        id: 8,
        name: "Nullable".into(),
        price: 2.0,
    });
    assert_eq!(
        client
            .post("/nullable-item")
            .json(&present)
            .send()
            .json::<Option<Item>>()
            .expect("model JSON response"),
        present
    );
    let map_schema =
        &spec["paths"]["/counts"]["post"]["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(map_schema["type"], "object");
    assert_eq!(
        map_schema["additionalProperties"]["anyOf"][0]["type"],
        "integer"
    );
    assert_eq!(
        map_schema["additionalProperties"]["anyOf"][1]["type"],
        "null"
    );
    assert!(map_schema["additional_properties"].is_null());
    let counts = std::collections::BTreeMap::from([
        ("present".to_string(), Some(9_u32)),
        ("absent".to_string(), None),
    ]);
    assert_eq!(
        client
            .post("/counts")
            .json(&counts)
            .send()
            .json::<std::collections::BTreeMap<String, Option<u32>>>()
            .expect("nullable map values"),
        counts
    );
    let decoded: fastapi_rust::OpenApi =
        serde_json::from_value(spec.clone()).expect("nullable document decode");
    assert_eq!(
        serde_json::to_value(decoded).expect("nullable document encode"),
        spec
    );
}

fn assert_schema_references_resolve(spec: &serde_json::Value, value: &serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            if let Some(reference) = object.get("$ref") {
                let reference = reference.as_str().expect("reference string");
                let pointer = reference
                    .strip_prefix('#')
                    .expect("local component reference");
                assert!(
                    spec.pointer(pointer).is_some(),
                    "unresolved schema: {reference}"
                );
            }
            for child in object.values() {
                assert_schema_references_resolve(spec, child);
            }
        }
        serde_json::Value::Array(array) => {
            for child in array {
                assert_schema_references_resolve(spec, child);
            }
        }
        _ => {}
    }
}

#[test]
fn served_openapi_path_type_matches_integer_handler_without_converter() {
    let client = TestClient::new(app());
    let valid = client.get("/items/42").send();
    assert_eq!(valid.status().as_u16(), 200);
    assert_eq!(valid.json::<Item>().expect("typed item").id, 42);
    assert_eq!(
        client.get("/items/not-an-integer").send().status().as_u16(),
        422
    );

    let spec: serde_json::Value = client
        .get("/openapi.json")
        .send()
        .json()
        .expect("served OpenAPI");
    let parameters = spec["paths"]["/items/{id}"]["get"]["parameters"]
        .as_array()
        .expect("path parameters");
    assert_eq!(parameters.len(), 1);
    assert_eq!(parameters[0]["name"], "id");
    assert_eq!(parameters[0]["in"], "path");
    assert_eq!(parameters[0]["required"], true);
    assert_eq!(parameters[0]["schema"]["type"], "integer");
    assert_eq!(parameters[0]["schema"]["format"], "int64");
}

#[test]
fn served_openapi_registers_models_and_infers_json_success_responses() {
    let client = TestClient::new(app());
    let response = client.get("/openapi.json").send();
    assert_eq!(response.status().as_u16(), 200);
    let spec: serde_json::Value = response.json().expect("served OpenAPI");
    assert_schema_references_resolve(&spec, &spec);
    assert_eq!(
        spec["components"]["schemas"]["Item"]["properties"]["price"]["type"],
        "number"
    );
    assert_eq!(spec["components"]["schemas"]["Item"]["type"], "object");
    let decoded: fastapi_rust::openapi::OpenApi =
        serde_json::from_value(spec.clone()).expect("document round trip");
    let round_trip = serde_json::to_value(decoded).expect("document serialization");
    assert_eq!(round_trip, spec);
    assert_eq!(
        spec["paths"]["/items"]["post"]["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Item"
    );
    assert_eq!(
        spec["paths"]["/items"]["post"]["requestBody"]["required"],
        true
    );
    for path in ["/items/{id}", "/checked/{id}"] {
        assert_eq!(
            spec["paths"][path]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/Item"
        );
    }
    assert_eq!(
        spec["paths"]["/search"]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
            ["items"]["properties"]["name"]["type"],
        "string"
    );
}

#[test]
fn served_openapi_uses_inline_containers_primitives_and_canonical_alias_names() {
    let client = TestClient::new(schema_app());
    let spec: serde_json::Value = client
        .get("/openapi.json")
        .send()
        .json()
        .expect("served OpenAPI");
    assert_schema_references_resolve(&spec, &spec);
    let batch = &spec["paths"]["/batch"]["post"];
    assert_eq!(
        batch["requestBody"]["content"]["application/json"]["schema"]["type"],
        "array"
    );
    assert!(batch["requestBody"]["content"]["application/json"]["schema"]["$ref"].is_null());
    assert_eq!(
        batch["requestBody"]["content"]["application/json"]["schema"]["items"]["properties"]["id"]
            ["type"],
        "integer"
    );
    assert_eq!(batch["responses"]["200"]["description"], "Stored batch");
    assert!(
        batch["responses"]["200"]["content"]["application/json"]["schema"]["items"].is_object()
    );
    let optional = &spec["paths"]["/optional"]["post"];
    assert_eq!(optional["requestBody"]["required"], false);
    assert_eq!(
        optional["requestBody"]["content"]["application/json"]["schema"]["type"],
        "integer"
    );
    assert_eq!(
        optional["responses"]["200"]["content"]["application/json"]["schema"]["type"],
        "integer"
    );
    assert!(spec["paths"]["/aliases/{id:int}"].is_null());
    let alias = &spec["paths"]["/aliases/{id}"]["get"];
    assert_eq!(alias["parameters"][0]["name"], "id");
    assert_eq!(alias["parameters"][0]["schema"]["type"], "integer");
    assert_eq!(alias["responses"]["200"]["description"], "An aliased item");
    assert_eq!(
        alias["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Item"
    );
    assert!(spec["components"]["schemas"]["Item"].is_object());
    assert!(spec["components"]["schemas"]["ItemAlias"].is_null());
    assert_eq!(alias["responses"]["404"]["description"], "Item missing");
    assert_eq!(
        alias["responses"]["404"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/MissingItem"
    );
    assert!(spec["components"]["schemas"]["MissingItem"].is_object());
    assert_eq!(
        client
            .get("/aliases/23")
            .send()
            .json::<Item>()
            .expect("aliased runtime")
            .id,
        23
    );
    assert_eq!(client.get("/aliases/-1").send().status().as_u16(), 404);
    assert_eq!(
        client
            .post("/optional")
            .send()
            .json::<u32>()
            .expect("absent body"),
        0
    );
    assert_eq!(
        client
            .post("/optional")
            .json(&17_u32)
            .send()
            .json::<u32>()
            .expect("primitive body"),
        17
    );
}

#[test]
fn served_openapi_accepts_typed_metadata_on_manual_route_entries() {
    let entry =
        fastapi_rust::fastapi_core::RouteEntry::new(Method::Post, "/manual/{id:int}", |_, _| {
            std::future::ready(Response::json(&7_u32).expect("manual JSON response"))
        })
        .request_schema::<u32>(true)
        .response_schema::<u32>(200, "Manual JSON response");
    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(entry)
            .get("/wild/{*rest}", |_, _| {
                std::future::ready(Response::json(&"wildcard").expect("wildcard JSON response"))
            })
            .build(),
    );
    let spec: serde_json::Value = client
        .get("/openapi.json")
        .send()
        .json()
        .expect("served OpenAPI");
    assert_schema_references_resolve(&spec, &spec);
    assert!(spec["paths"]["/wild/{*rest}"].is_null());
    assert_eq!(
        spec["paths"]["/wild/{rest}"]["get"]["parameters"][0]["name"],
        "rest"
    );
    assert_eq!(
        client
            .get("/wild/a/b")
            .send()
            .json::<String>()
            .expect("wildcard response"),
        "wildcard"
    );
    let operation = &spec["paths"]["/manual/{id}"]["post"];
    assert!(spec["paths"]["/manual/{id:int}"].is_null());
    assert_eq!(operation["parameters"][0]["name"], "id");
    assert_eq!(operation["parameters"][0]["schema"]["type"], "integer");
    assert_eq!(operation["requestBody"]["required"], true);
    assert_eq!(
        operation["requestBody"]["content"]["application/json"]["schema"]["type"],
        "integer"
    );
    assert_eq!(
        operation["responses"]["200"]["description"],
        "Manual JSON response"
    );
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"]["type"],
        "integer"
    );
    assert_eq!(
        client
            .post("/manual/3")
            .json(&3_u32)
            .send()
            .json::<u32>()
            .expect("manual response"),
        7
    );
    assert_eq!(
        client.post("/manual/not-a-number").send().status().as_u16(),
        404
    );
}

#[test]
fn served_openapi_query_and_header_parameters_match_runtime_extraction() {
    let client = TestClient::new(schema_app());
    let spec: serde_json::Value = client
        .get("/openapi.json")
        .send()
        .json()
        .expect("served OpenAPI");
    let parameters = spec["paths"]["/filters"]["get"]["parameters"]
        .as_array()
        .expect("parameter list");
    assert_eq!(parameters.len(), 6);
    assert!(
        parameters
            .iter()
            .all(|parameter| parameter["name"] != "r#type")
    );
    for (name, location, required, kind) in [
        ("searchTerm", "query", true, "string"),
        ("max", "query", false, "integer"),
        ("cursor", "query", false, "string"),
        ("type", "query", false, "string"),
        ("X-Page", "header", true, "integer"),
        ("X-Trace", "header", false, "string"),
    ] {
        let parameter = parameters
            .iter()
            .find(|parameter| parameter["name"] == name)
            .expect("named parameter");
        assert_eq!(parameter["in"], location);
        assert_eq!(parameter["required"], required);
        assert_eq!(parameter["schema"]["type"], kind);
    }
    let optional = spec["paths"]["/optional-filters"]["get"]["parameters"]
        .as_array()
        .expect("optional parameters");
    assert!(
        optional
            .iter()
            .all(|parameter| parameter["required"] == false)
    );
    let valid = client
        .get("/filters?searchTerm=rust&max=4&cursor=next&type=book")
        .header("X-Page", "2")
        .header("X-Trace", "trace")
        .send();
    assert_eq!(valid.status().as_u16(), 200);
    assert_eq!(
        valid.json::<String>().expect("extracted values"),
        "rust:4:next:2:trace:book"
    );
    let defaults = client
        .get("/filters?searchTerm=rust")
        .header("X-Page", "2")
        .send();
    assert_eq!(
        defaults.json::<String>().expect("optional values"),
        "rust:0::2::"
    );
    assert_eq!(
        client
            .get("/filters?searchTerm=rust")
            .send()
            .status()
            .as_u16(),
        422
    );
    assert_eq!(
        client
            .get("/filters?searchTerm=rust")
            .header("X-Page", "invalid")
            .send()
            .status()
            .as_u16(),
        422
    );
    assert_eq!(
        client
            .get("/filters")
            .header("X-Page", "2")
            .send()
            .status()
            .as_u16(),
        422
    );
    assert!(
        !client
            .get("/optional-filters")
            .send()
            .json::<bool>()
            .expect("optional query")
    );
}

#[test]
fn get_route_with_cx_and_path_returns_json() {
    let client = TestClient::new(app());
    let response = client.get("/items/42").send();
    assert_eq!(response.status().as_u16(), 200);
    let item: Item = response.json().expect("JSON body");
    assert_eq!(
        item,
        Item {
            id: 42,
            name: "Widget".into(),
            price: 29.99,
        }
    );
}

#[test]
fn request_context_checkpoint_question_mark_compiles_and_passes() {
    let client = TestClient::new(app());
    let response = client.get("/checked/7").send();
    assert_eq!(response.status().as_u16(), 200);
    let item: Item = response.json().expect("JSON body");
    assert_eq!(item.name, "Checked");
}

#[test]
fn path_extractor_type_mismatch_is_422() {
    let client = TestClient::new(app());
    let response = client.get("/items/not-a-number").send();
    assert_eq!(response.status().as_u16(), 422);
}

#[test]
fn post_route_round_trips_json_body() {
    let client = TestClient::new(app());
    let response = client
        .post("/items")
        .json(&Item {
            id: 1,
            name: "Gadget".into(),
            price: 5.0,
        })
        .send();
    assert_eq!(response.status().as_u16(), 200);
    let item: Item = response.json().expect("JSON body");
    assert_eq!(item.name, "Gadget");
}

#[test]
fn post_route_propagates_http_error() {
    let client = TestClient::new(app());
    let response = client
        .post("/items")
        .json(&Item {
            id: 1,
            name: String::new(),
            price: 0.0,
        })
        .send();
    assert_eq!(response.status().as_u16(), 400);
}

#[test]
fn builder_metadata_lands_in_app_config() {
    let app = app();
    assert_eq!(app.config().name, "Macro routes");
    assert_eq!(app.config().version, "0.0.1");
}

#[test]
fn search_extracts_query_and_accepts_missing_optional_auth() {
    let client = TestClient::new(app());
    let response = client.get("/search?q=Blue%20widget").send();
    assert_eq!(response.status().as_u16(), 200);
    let items: Vec<Item> = response.json().expect("JSON items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "Blue widget");

    let response = client
        .get("/search?q=Widget&limit=0")
        .header("authorization", "Bearer test-token")
        .send();
    assert_eq!(response.status().as_u16(), 200);
    assert!(response.json::<Vec<Item>>().expect("JSON items").is_empty());
}

#[test]
fn search_rejects_missing_or_malformed_required_query_values() {
    let client = TestClient::new(app());
    for path in ["/search", "/search?q=Widget&limit=invalid"] {
        let response = client.get(path).send();
        assert_eq!(response.status().as_u16(), 422);
    }
}

#[test]
fn post_route_rejects_negative_price_with_handler_detail() {
    let client = TestClient::new(app());
    let response = client
        .post("/items")
        .json(&Item {
            id: 1,
            name: "Widget".into(),
            price: -1.0,
        })
        .send();
    assert_eq!(response.status().as_u16(), 400);
    let error: serde_json::Value = response.json().expect("JSON error");
    assert_eq!(error["detail"], "price must be non-negative");
}

// =============================================================================
// Typed exception-handler integration (macro routes, extractors, fallbacks)
// =============================================================================

#[derive(Debug)]
struct DomainConflictError {
    code: &'static str,
}

impl std::fmt::Display for DomainConflictError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "domain conflict: {}", self.code)
    }
}

impl std::error::Error for DomainConflictError {}

impl IntoResponse for DomainConflictError {
    fn into_response(self) -> Response {
        Response::with_status(StatusCode::INTERNAL_SERVER_ERROR).body(ResponseBody::Bytes(
            format!("fallback:{}", self.code).into_bytes(),
        ))
    }
}

#[derive(Debug)]
struct UnregisteredDomainError(&'static str);

impl std::fmt::Display for UnregisteredDomainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for UnregisteredDomainError {}

impl IntoResponse for UnregisteredDomainError {
    fn into_response(self) -> Response {
        Response::with_status(StatusCode::from_u16(418)).body(ResponseBody::Bytes(
            format!("unregistered:{}", self.0).into_bytes(),
        ))
    }
}

/// Intentionally implements neither `std::error::Error` nor `Sync` (`Rc`).
struct NonErrorNotSync(std::rc::Rc<str>);

impl IntoResponse for NonErrorNotSync {
    fn into_response(self) -> Response {
        Response::with_status(StatusCode::from_u16(422)).body(ResponseBody::Bytes(
            format!("non-error:{}", self.0).into_bytes(),
        ))
    }
}

struct LifecycleOrderMiddleware {
    events: CleanupEvents,
}

impl fastapi_rust::fastapi_core::Middleware for LifecycleOrderMiddleware {
    fn before<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a mut Request,
    ) -> fastapi_rust::fastapi_core::BoxFuture<'a, fastapi_rust::fastapi_core::ControlFlow> {
        self.events.record("middleware before");
        Box::pin(async { fastapi_rust::fastapi_core::ControlFlow::Continue })
    }

    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a Request,
        response: Response,
    ) -> fastapi_rust::fastapi_core::BoxFuture<'a, Response> {
        self.events.record("middleware after");
        Box::pin(async move { response.header("x-mw-after", b"seen".to_vec()) })
    }
}

#[get("/eh/result")]
async fn eh_result_route_fn(
    _cx: &Cx,
    inner: DependsCleanup<InnerResource>,
) -> Result<Json<Item>, DomainConflictError> {
    inner.0.0.record("handler");
    Err(DomainConflictError { code: "dup-id" })
}

#[get("/eh/path/{id}")]
async fn eh_path_route_fn(_cx: &Cx, id: Path<i64>) -> Json<i64> {
    Json(id.0)
}

#[get("/eh/optional/{id}")]
async fn eh_optional_path_route_fn(_cx: &Cx, id: Option<Path<i64>>) -> Json<Option<i64>> {
    Json(id.map(|p| p.0))
}

type AliasedConflictResult = Result<Json<Item>, DomainConflictError>;

#[get("/eh/alias")]
async fn eh_alias_route_fn(_cx: &Cx) -> AliasedConflictResult {
    Err(DomainConflictError { code: "alias-dup" })
}

#[get("/eh/opaque")]
async fn eh_opaque_route_fn(_cx: &Cx) -> impl IntoResponse {
    Err::<Json<Item>, DomainConflictError>(DomainConflictError { code: "opaque-dup" })
}

#[get("/eh/unregistered")]
async fn eh_unregistered_route_fn(_cx: &Cx) -> Result<Json<Item>, UnregisteredDomainError> {
    Err(UnregisteredDomainError("keep-fallback"))
}

#[get("/eh/non-error")]
async fn eh_non_error_route_fn(_cx: &Cx) -> Result<Json<Item>, NonErrorNotSync> {
    Err(NonErrorNotSync(std::rc::Rc::from("rc-payload")))
}

#[get("/eh/explicit-response")]
async fn eh_explicit_response_route_fn(_cx: &Cx) -> Response {
    Response::with_status(StatusCode::ACCEPTED).body(ResponseBody::Bytes(b"explicit-202".to_vec()))
}

#[test]
fn exception_handler_intercepts_macro_result_before_middleware_and_cleanup() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let events = CleanupEvents(Arc::new(Mutex::new(Vec::new())));
    let handler_calls = Arc::new(AtomicUsize::new(0));
    let eh_events = events.clone();
    let eh_calls = Arc::clone(&handler_calls);

    let app = App::builder()
        .state(events.clone())
        .middleware(LifecycleOrderMiddleware {
            events: events.clone(),
        })
        .exception_handler::<DomainConflictError, _>(move |_ctx, err| {
            eh_calls.fetch_add(1, Ordering::SeqCst);
            eh_events.record("exception handler");
            Response::with_status(StatusCode::from_u16(409))
                .header("x-handled-by", b"domain-conflict".to_vec())
                .body(ResponseBody::Bytes(
                    format!("handled:{}", err.code).into_bytes(),
                ))
        })
        .route_entry(eh_result_route_fn_route())
        .build();

    let response = TestClient::new(app).get("/eh/result").send();
    assert_eq!(response.status().as_u16(), 409);
    assert_eq!(response.text(), "handled:dup-id");
    assert_eq!(
        response.header("x-handled-by"),
        Some(b"domain-conflict".as_slice())
    );
    assert_eq!(response.header("x-mw-after"), Some(b"seen".as_slice()));
    assert_eq!(handler_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        events.snapshot(),
        vec![
            "middleware before",
            "setup inner",
            "handler",
            "exception handler",
            "middleware after",
            "cleanup inner",
        ]
    );
}

#[test]
fn exception_handler_intercepts_extractor_per_app_and_preserves_optional() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_a_ref = Arc::clone(&calls_a);
    let app_a = App::builder()
        .exception_handler::<fastapi_rust::fastapi_core::PathExtractError, _>(move |_ctx, err| {
            calls_a_ref.fetch_add(1, Ordering::SeqCst);
            Response::with_status(StatusCode::from_u16(409))
                .header("x-app", b"alpha".to_vec())
                .body(ResponseBody::Bytes(format!("alpha:{err}").into_bytes()))
        })
        .route_entry(eh_path_route_fn_route())
        .route_entry(eh_optional_path_route_fn_route())
        .build();

    let app_b = App::builder()
        .exception_handler::<fastapi_rust::fastapi_core::PathExtractError, _>(|_ctx, err| {
            Response::with_status(StatusCode::BAD_REQUEST)
                .header("x-app", b"beta".to_vec())
                .body(ResponseBody::Bytes(format!("beta:{err}").into_bytes()))
        })
        .route_entry(eh_path_route_fn_route())
        .build();

    let app_default = App::builder().route_entry(eh_path_route_fn_route()).build();

    let res_a = TestClient::new(app_a).get("/eh/path/not-an-int").send();
    assert_eq!(res_a.status().as_u16(), 409);
    assert_eq!(res_a.header("x-app"), Some(b"alpha".as_slice()));
    assert!(res_a.text().starts_with("alpha:"));
    assert_eq!(calls_a.load(Ordering::SeqCst), 1);

    // Separate App has its own isolated handler, and unconfigured App keeps 422 fallback.
    let res_b = TestClient::new(app_b).get("/eh/path/not-an-int").send();
    assert_eq!(res_b.status().as_u16(), 400);
    assert_eq!(res_b.header("x-app"), Some(b"beta".as_slice()));
    assert!(res_b.text().starts_with("beta:"));

    let res_default = TestClient::new(app_default)
        .get("/eh/path/not-an-int")
        .send();
    assert_eq!(res_default.status().as_u16(), 422);

    // Option preserves an invalid supplied path's original rejection, so its
    // registered handler is invoked just as it is for a required extractor.
    let calls_opt = Arc::new(AtomicUsize::new(0));
    let calls_opt_ref = Arc::clone(&calls_opt);
    let app_opt = App::builder()
        .exception_handler::<fastapi_rust::fastapi_core::PathExtractError, _>(move |_ctx, _err| {
            calls_opt_ref.fetch_add(1, Ordering::SeqCst);
            Response::with_status(StatusCode::from_u16(409))
        })
        .route_entry(eh_optional_path_route_fn_route())
        .build();
    let res_opt = TestClient::new(app_opt).get("/eh/optional/bad").send();
    assert_eq!(res_opt.status().as_u16(), 409);
    assert_eq!(calls_opt.load(Ordering::SeqCst), 1);
}

#[test]
fn exception_handler_dispatches_alias_opaque_and_preserves_fallbacks() {
    let app = App::builder()
        .exception_handler::<DomainConflictError, _>(|_ctx, err| {
            Response::with_status(StatusCode::from_u16(409)).body(ResponseBody::Bytes(
                format!("custom:{}", err.code).into_bytes(),
            ))
        })
        .route_entry(eh_alias_route_fn_route())
        .route_entry(eh_opaque_route_fn_route())
        .route_entry(eh_unregistered_route_fn_route())
        .route_entry(eh_non_error_route_fn_route())
        .route_entry(eh_explicit_response_route_fn_route())
        .build();

    let client = TestClient::new(app);

    let alias_res = client.get("/eh/alias").send();
    assert_eq!(alias_res.status().as_u16(), 409);
    assert_eq!(alias_res.text(), "custom:alias-dup");

    let opaque_res = client.get("/eh/opaque").send();
    assert_eq!(opaque_res.status().as_u16(), 409);
    assert_eq!(opaque_res.text(), "custom:opaque-dup");

    let unreg_res = client.get("/eh/unregistered").send();
    assert_eq!(unreg_res.status().as_u16(), 418);
    assert_eq!(unreg_res.text(), "unregistered:keep-fallback");

    let non_err_res = client.get("/eh/non-error").send();
    assert_eq!(non_err_res.status().as_u16(), 422);
    assert_eq!(non_err_res.text(), "non-error:rc-payload");

    let explicit_res = client.get("/eh/explicit-response").send();
    assert_eq!(explicit_res.status().as_u16(), 202);
    assert_eq!(explicit_res.text(), "explicit-202");
}

#[test]
fn exception_handler_fluent_routes_accept_into_response_and_results() {
    let app = App::builder()
        .with_default_exception_handlers()
        .exception_handler::<DomainConflictError, _>(|_ctx, err| {
            Response::with_status(StatusCode::from_u16(409))
                .header("x-fluent-eh", b"yes".to_vec())
                .body(ResponseBody::Bytes(
                    format!("fluent:{}", err.code).into_bytes(),
                ))
        })
        .get("/fluent/err", |_ctx, _req| async {
            Err::<&'static str, DomainConflictError>(DomainConflictError { code: "fluent-dup" })
        })
        .get("/fluent/ok", |_ctx, _req| async { "fluent-ok" })
        .get("/fluent/default-http-err", |_ctx, _req| async {
            Err::<&'static str, HttpError>(HttpError::bad_request().with_detail("bad fluent input"))
        })
        .get("/fluent/explicit", |_ctx, _req| async {
            Response::with_status(StatusCode::ACCEPTED)
                .body(ResponseBody::Bytes(b"fluent-explicit".to_vec()))
        })
        .build();

    let client = TestClient::new(app);

    let err_res = client.get("/fluent/err").send();
    assert_eq!(err_res.status().as_u16(), 409);
    assert_eq!(err_res.header("x-fluent-eh"), Some(b"yes".as_slice()));
    assert_eq!(err_res.text(), "fluent:fluent-dup");

    let ok_res = client.get("/fluent/ok").send();
    assert_eq!(ok_res.status().as_u16(), 200);
    assert_eq!(ok_res.text(), "fluent-ok");

    let http_err_res = client.get("/fluent/default-http-err").send();
    assert_eq!(http_err_res.status().as_u16(), 400);
    let body: serde_json::Value = http_err_res.json().expect("default HttpError JSON");
    assert_eq!(body["detail"], "bad fluent input");

    let explicit_res = client.get("/fluent/explicit").send();
    assert_eq!(explicit_res.status().as_u16(), 202);
    assert_eq!(explicit_res.text(), "fluent-explicit");
}

mod validated_extractors {
    use super::*;
    use fastapi_rust::Valid;

    #[derive(Serialize, Deserialize, JsonSchema, Validate)]
    #[serde(rename_all = "camelCase")]
    struct PageInput {
        #[validate(range(ge = 1, le = 100))]
        page_size: u32,
    }

    #[derive(Serialize, Deserialize, JsonSchema, Validate)]
    struct NestedInput {
        #[validate(nested)]
        settings: PageInput,
    }

    #[derive(Deserialize, JsonSchema, Validate)]
    struct BatchInput {
        #[validate(nested)]
        pages: Vec<Option<PageInput>>,
    }

    #[post("/validated-batches")]
    async fn validated_batches(input: Valid<Json<Vec<BatchInput>>>) -> Json<usize> {
        Json(input.0.0.len())
    }

    #[test]
    fn validated_batches_report_all_invalid_indices_through_the_route() {
        use serde_json::{Value, json};
        let client = TestClient::new(
            App::builder()
                .route_entry(validated_batches_route())
                .build(),
        );
        let send = |payload: Value| client.post("/validated-batches").json(&payload).send();
        assert_eq!(send(json!([])).json::<usize>().unwrap(), 0);
        assert_eq!(
            send(json!([{"pages":[null, {"pageSize":1}]}]))
                .json::<usize>()
                .unwrap(),
            1
        );
        let response = send(json!([
            {"pages":[null, {"pageSize":0}, {"pageSize":3}]},
            {"pages":[{"pageSize":101}, {"pageSize":0}]}
        ]));
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let errors: Value = response.json().unwrap();
        let locations: Vec<_> = errors["detail"]
            .as_array()
            .unwrap()
            .iter()
            .map(|error| error["loc"].clone())
            .collect();
        assert_eq!(
            locations,
            [
                json!(["body", 0, "pages", 1, "pageSize"]),
                json!(["body", 1, "pages", 0, "pageSize"]),
                json!(["body", 1, "pages", 1, "pageSize"])
            ]
        );
    }

    #[get("/validated/{pageSize}")]
    async fn validated_path(input: Valid<Path<PageInput>>) -> Json<u32> {
        Json(input.0.0.page_size)
    }

    #[get("/validated-query")]
    async fn validated_query(input: Valid<Query<PageInput>>) -> Json<u32> {
        Json(input.0.0.page_size)
    }

    #[get("/optional-validated-query")]
    async fn optional_validated_query(input: Option<Valid<Query<PageInput>>>) -> Json<Option<u32>> {
        Json(input.map(|input| input.0.0.page_size))
    }

    #[post("/validated-json")]
    async fn validated_json(input: Valid<Json<NestedInput>>) -> Json<u32> {
        Json(input.0.0.settings.page_size)
    }

    #[post("/optional-validated-json")]
    async fn optional_validated_json(input: Option<Valid<Json<NestedInput>>>) -> Json<Option<u32>> {
        Json(input.map(|input| input.0.0.settings.page_size))
    }

    fn app() -> App {
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(validated_path_route())
            .route_entry(validated_query_route())
            .route_entry(optional_validated_query_route())
            .route_entry(validated_json_route())
            .route_entry(optional_validated_json_route())
            .build()
    }

    #[test]
    fn validated_paths_queries_and_json_enforce_constraints_at_the_correct_location() {
        let client = TestClient::new(app());
        for value in [1, 100] {
            let response = client.get(&format!("/validated/{value}")).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<u32>().unwrap(), value);
            let response = client
                .get(&format!("/validated-query?pageSize={value}"))
                .send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<u32>().unwrap(), value);
        }
        for (url, source) in [
            ("/validated/0", "path"),
            ("/validated-query?pageSize=101", "query"),
        ] {
            let response = client.get(url).send();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let error: serde_json::Value = response.json().unwrap();
            assert_eq!(
                error["detail"][0]["loc"],
                serde_json::json!([source, "pageSize"])
            );
        }

        // Validation failure and extraction failure preserve the same source.
        let malformed = client.get("/validated-query?pageSize=bad").send();
        assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            malformed.json::<serde_json::Value>().unwrap()["detail"][0]["loc"],
            serde_json::json!(["query", "pageSize"])
        );
        let invalid_body = client
            .post("/validated-json")
            .json(&serde_json::json!({"settings": {"pageSize": 0}}))
            .send();
        assert_eq!(invalid_body.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            invalid_body.json::<serde_json::Value>().unwrap()["detail"][0]["loc"],
            serde_json::json!(["body", "settings", "pageSize"])
        );
        assert_eq!(
            client
                .post("/validated-json")
                .json(&serde_json::json!({"settings": {"pageSize": 25}}))
                .send()
                .json::<u32>()
                .unwrap(),
            25
        );
    }

    #[test]
    fn optional_validated_inputs_preserve_present_validation_failures() {
        let client = TestClient::new(app());
        for path in [
            "/optional-validated-query?pageSize=bad",
            "/optional-validated-query?pageSize=0",
        ] {
            let response = client.get(path).send();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                response.json::<serde_json::Value>().unwrap()["detail"][0]["loc"],
                serde_json::json!(["query", "pageSize"])
            );
        }
        for body in [
            serde_json::json!({"settings": {"pageSize": 0}}),
            serde_json::json!({"settings": {"pageSize": "bad"}}),
            serde_json::json!({"settings": {}}),
        ] {
            let response = client.post("/optional-validated-json").json(&body).send();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                response.json::<serde_json::Value>().unwrap()["detail"][0]["loc"][0],
                "body"
            );
        }
        for response in [
            client.get("/optional-validated-query").send(),
            client.post("/optional-validated-json").send(),
            client
                .post("/optional-validated-json")
                .json(&serde_json::Value::Null)
                .send(),
        ] {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Option<u32>>().unwrap(), None);
        }
        let limited = TestClient::new(
            App::builder()
                .config(fastapi_rust::AppConfig::new().max_body_size(8))
                .route_entry(optional_validated_json_route())
                .build(),
        );
        let response = limited
            .post("/optional-validated-json")
            .json(&serde_json::json!({"settings": {"pageSize": 20}}))
            .send();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn validated_extractors_retain_served_openapi_types_and_requiredness() {
        let client = TestClient::new(app());
        let spec: serde_json::Value = client.get("/openapi.json").send().json().unwrap();
        let path = &spec["paths"]["/validated/{pageSize}"]["get"]["parameters"][0];
        assert_eq!(path["name"], "pageSize");
        assert_eq!(path["in"], "path");
        assert_eq!(path["required"], true);
        assert_eq!(path["schema"]["type"], "integer");

        for (url, required) in [
            ("/validated-query", true),
            ("/optional-validated-query", false),
        ] {
            let parameter = &spec["paths"][url]["get"]["parameters"][0];
            assert_eq!(parameter["name"], "pageSize");
            assert_eq!(parameter["in"], "query");
            assert_eq!(parameter["required"], required);
            assert_eq!(parameter["schema"]["type"], "integer");
        }
        for (url, required) in [
            ("/validated-json", true),
            ("/optional-validated-json", false),
        ] {
            let body = &spec["paths"][url]["post"]["requestBody"];
            // Optional requiredness is omitted when false in OpenAPI.
            assert_eq!(body["required"].as_bool().unwrap_or(false), required);
            assert_eq!(
                body["content"]["application/json"]["schema"]["$ref"],
                "#/components/schemas/NestedInput"
            );
        }
        assert!(spec["components"]["schemas"]["NestedInput"].is_object());
        assert_eq!(
            client.get("/optional-validated-query").send().status(),
            StatusCode::OK
        );
        assert_eq!(
            client.post("/optional-validated-json").send().status(),
            StatusCode::OK
        );
    }
}

mod typed_forms {
    use super::*;
    use fastapi_rust::{Form, Valid};

    #[derive(Debug, Serialize, Deserialize, JsonSchema, Validate)]
    #[serde(rename_all = "camelCase")]
    struct OrderForm {
        #[validate(range(ge = 1, le = 20))]
        item_count: u16,
        price: f64,
        enabled: bool,
        #[serde(default)]
        labels: Vec<String>,
        #[serde(default)]
        numbers: Vec<i32>,
        note: Option<String>,
    }

    #[post("/typed-form")]
    async fn typed_form(input: Valid<Form<OrderForm>>) -> Json<OrderForm> {
        Json(input.0.0)
    }

    #[post("/optional-typed-form")]
    async fn optional_typed_form(input: Option<Form<OrderForm>>) -> Json<Option<OrderForm>> {
        Json(input.map(|input| input.0))
    }

    #[get("/typed-query")]
    async fn typed_query(input: Query<OrderForm>) -> Json<OrderForm> {
        Json(input.0)
    }

    fn client() -> TestClient<App> {
        TestClient::new(
            App::builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .route_entry(typed_form_route())
                .route_entry(optional_typed_form_route())
                .route_entry(typed_query_route())
                .build(),
        )
    }

    #[test]
    fn typed_forms_parse_numbers_booleans_repeated_values_and_utf8() {
        let client = client();
        for labels in ["labels=red&labels=blue", "labels[]=red&labels[]=blue"] {
            let response = client.post("/typed-form")
                .header("content-type", b"Application/X-WWW-Form-Urlencoded; charset=utf-8".to_vec())
                .body_str(&format!("itemCount=3&price=12.5&enabled=true&{labels}&numbers=7&numbers=-9&note=caf%C3%A9+menu"))
                .send();
            assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
            let body: OrderForm = response.json().unwrap();
            assert_eq!(body.item_count, 3);
            assert!((body.price - 12.5).abs() < f64::EPSILON);
            assert!(body.enabled);
            assert_eq!(body.labels, ["red", "blue"]);
            assert_eq!(body.numbers, [7, -9]);
            assert_eq!(body.note.as_deref(), Some("café menu"));
        }
        let response = client
            .post("/typed-form")
            .header(
                "content-type",
                b"application/x-www-form-urlencoded".to_vec(),
            )
            .body_str("itemCount=1&price=0&enabled=false")
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        let body: OrderForm = response.json().unwrap();
        assert!(!body.enabled);
        assert!(body.labels.is_empty());
        assert!(body.numbers.is_empty());
        assert!(body.note.is_none());
    }

    #[test]
    fn duplicate_scalar_forms_keep_the_last_value_without_changing_query_or_list_order() {
        let client = client();
        let encoded = "itemCount=2&itemCount=5&price=7&price=8&enabled=true&enabled=false&labels=red&labels=blue&note=first&note=last";
        let form = client
            .post("/typed-form")
            .header(
                "content-type",
                b"application/x-www-form-urlencoded".to_vec(),
            )
            .body_str(encoded)
            .send();
        assert_eq!(form.status(), StatusCode::OK, "{}", form.text());
        let form: OrderForm = form.json().unwrap();
        assert_eq!(form.item_count, 5);
        assert!((form.price - 8.0).abs() < f64::EPSILON);
        assert!(!form.enabled);
        assert_eq!(form.labels, ["red", "blue"]);
        assert_eq!(form.note.as_deref(), Some("last"));

        let query = client.get(&format!("/typed-query?{encoded}")).send();
        assert_eq!(query.status(), StatusCode::OK, "{}", query.text());
        let query: OrderForm = query.json().unwrap();
        assert_eq!(query.item_count, 2);
        assert!((query.price - 7.0).abs() < f64::EPSILON);
        assert!(query.enabled);
        assert_eq!(query.labels, ["red", "blue"]);
        assert_eq!(query.note.as_deref(), Some("first"));
    }

    #[test]
    fn typed_forms_report_field_errors_and_apply_validation() {
        let client = client();
        for (body, field) in [
            ("itemCount=bad&price=1&enabled=true", "itemCount"),
            ("itemCount=1&price=1&enabled=invalid", "enabled"),
            ("itemCount=1&price=1&enabled=true&numbers=bad", "numbers"),
            ("price=1&enabled=true", "itemCount"),
            ("itemCount=0&price=1&enabled=true", "itemCount"),
        ] {
            let response = client
                .post("/typed-form")
                .header(
                    "content-type",
                    b"application/x-www-form-urlencoded".to_vec(),
                )
                .body_str(body)
                .send();
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{body}"
            );
            let error: serde_json::Value = response.json().unwrap();
            assert_eq!(
                error["detail"][0]["loc"],
                serde_json::json!(["body", field]),
                "{body}"
            );
        }
        let response = client
            .post("/typed-form")
            .header(
                "content-type",
                b"application/x-www-form-urlencoded-not-a-form".to_vec(),
            )
            .body_str("itemCount=1&price=1&enabled=true")
            .send();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[test]
    fn typed_form_schemas_use_the_actual_media_type_and_preserve_optionality() {
        let client = client();
        let spec: serde_json::Value = client.get("/openapi.json").send().json().unwrap();
        for (path, required) in [("/typed-form", true), ("/optional-typed-form", false)] {
            let body = &spec["paths"][path]["post"]["requestBody"];
            assert_eq!(body["required"].as_bool().unwrap_or(false), required);
            assert_eq!(
                body["content"]["application/x-www-form-urlencoded"]["schema"]["$ref"],
                "#/components/schemas/OrderForm"
            );
            assert!(body["content"]["application/json"].is_null());
        }
        let model = &spec["components"]["schemas"]["OrderForm"];
        assert_eq!(model["properties"]["itemCount"]["type"], "integer");
        assert_eq!(model["properties"]["enabled"]["type"], "boolean");
        assert_eq!(model["properties"]["numbers"]["items"]["type"], "integer");
        assert_eq!(
            client.post("/optional-typed-form").send().status(),
            StatusCode::OK
        );
    }
}

mod openapi_export {
    use super::*;
    use fastapi_rust::openapi::{Schema, SecurityScheme};
    use fastapi_rust::{OpenApiConfig, OpenApiExt};
    use serde_json::Value;

    fn configured_app(enabled: bool) -> App {
        let config = OpenApiConfig::new()
            .title("Export API")
            .version("2.3.0")
            .description("Configured API contract")
            .server("https://api.example.test/v2", Some("Production".to_owned()))
            .tag("items", Some("Item operations".to_owned()));
        let config = if enabled { config } else { config.disable() };
        App::builder()
            .config(
                AppConfig::new()
                    .name("Runtime app")
                    .version("0.0.1")
                    .root_path("/edge/"),
            )
            .openapi(config)
            .enable_docs(fastapi_rust::core::docs::DocsConfig::default())
            .route_entry(get_item_route())
            .route_entry(create_item_route())
            .route_entry(search_route())
            .route_entry(protected_bearer_route())
            .build()
    }

    #[test]
    fn exported_document_matches_served_routes_models_security_and_root_path() {
        let app = configured_app(true);
        let exported = serde_json::to_value(app.openapi()).expect("exported document");
        let client = TestClient::new(app);
        let served: Value = client.get("/openapi.json").send().json().unwrap();
        assert_eq!(exported, served);
        assert_schema_references_resolve(&exported, &exported);
        assert_eq!(exported["info"]["title"], "Export API");
        assert_eq!(exported["info"]["version"], "2.3.0");
        assert_eq!(exported["info"]["description"], "Configured API contract");
        assert_eq!(exported["servers"][0]["url"], "/edge");
        assert_eq!(exported["servers"][1]["url"], "https://api.example.test/v2");
        assert_eq!(exported["tags"][0]["name"], "items");
        assert_eq!(
            exported["paths"]["/items/{id}"]["get"]["parameters"][0]["schema"]["type"],
            "integer"
        );
        assert_eq!(
            exported["paths"]["/items"]["post"]["requestBody"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/Item"
        );
        assert!(exported["components"]["schemas"]["Item"].is_object());
        assert_eq!(
            exported["paths"]["/protected/bearer"]["get"]["security"],
            serde_json::json!([{"BearerToken": []}])
        );
        assert_eq!(
            exported["components"]["securitySchemes"]["BearerToken"]["scheme"],
            "bearer"
        );
        for path in ["/openapi.json", "/docs", "/docs/oauth2-redirect", "/redoc"] {
            assert!(exported["paths"].get(path).is_none(), "{path}");
            assert_eq!(client.get(path).send().status(), StatusCode::OK, "{path}");
        }
    }

    #[test]
    fn customizing_an_export_retains_the_contract_and_leaves_serving_unchanged() {
        let app = configured_app(true);
        let original = serde_json::to_value(app.openapi()).unwrap();
        let customized = serde_json::to_value(app.openapi_with(|builder| {
            builder
                .description("Export copy")
                .server("https://preview.example.test", None)
                .tag("export", None)
                .schema("ExportOnly", Schema::string())
        }))
        .unwrap();
        assert_eq!(customized["paths"], original["paths"]);
        assert_eq!(
            customized["components"]["securitySchemes"],
            original["components"]["securitySchemes"]
        );
        assert_eq!(
            customized["components"]["schemas"]["Item"],
            original["components"]["schemas"]["Item"]
        );
        assert_eq!(customized["info"]["description"], "Export copy");
        assert_eq!(customized["servers"][0], original["servers"][0]);
        assert_eq!(customized["servers"][1], original["servers"][1]);
        assert_eq!(
            customized["servers"][2]["url"],
            "https://preview.example.test"
        );
        assert_eq!(customized["tags"][0], original["tags"][0]);
        assert_eq!(customized["tags"][1]["name"], "export");
        assert_eq!(
            customized["components"]["schemas"]["ExportOnly"]["type"],
            "string"
        );
        let served: Value = TestClient::new(app)
            .get("/openapi.json")
            .send()
            .json()
            .unwrap();
        assert_eq!(served, original);
    }

    #[test]
    fn disabled_serving_preserves_the_same_explicit_export_configuration() {
        let enabled = serde_json::to_value(configured_app(true).openapi()).unwrap();
        let app = configured_app(false);
        assert!(app.openapi_spec().is_none());
        let disabled = serde_json::to_value(app.openapi()).unwrap();
        assert_eq!(disabled, enabled);
        let client = TestClient::new(app);
        for path in ["/openapi.json", "/docs", "/docs/oauth2-redirect", "/redoc"] {
            assert_eq!(
                client.get(path).send().status(),
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
        assert_eq!(client.get("/items/7").send().status(), StatusCode::OK);
    }

    #[test]
    fn exporting_without_docs_retains_app_metadata_and_builder_description() {
        let app = App::builder()
            .config(AppConfig::new().name("Offline API").version("3.1.0"))
            .description("Generated without documentation routes")
            .route_entry(get_item_route())
            .build();
        assert!(app.openapi_spec().is_none());
        let document = app.openapi();
        assert_eq!(document.info.title, "Offline API");
        assert_eq!(document.info.version, "3.1.0");
        assert_eq!(
            document.info.description.as_deref(),
            Some("Generated without documentation routes")
        );
        assert!(document.paths.contains_key("/items/{id}"));
        assert_eq!(
            TestClient::new(app).get("/openapi.json").send().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn disabled_apps_defer_security_validation_until_export_customization_finishes() {
        for explicit_config in [false, true] {
            let route = fastapi_rust::core::RouteEntry::from_route(
                Route::new(Method::Get, "/manual-export").security_scheme("Manual"),
                |_, _| Box::pin(std::future::ready(Response::ok())),
            );
            let builder = App::builder().route_entry(route);
            let app = if explicit_config {
                builder.openapi(OpenApiConfig::new().disable())
            } else {
                builder
            }
            .build();
            assert!(app.openapi_spec().is_none());
            let document = serde_json::to_value(app.openapi_with(|builder| {
                builder.security_scheme("Manual", SecurityScheme::bearer())
            }))
            .unwrap();
            assert_eq!(
                document["paths"]["/manual-export"]["get"]["security"],
                serde_json::json!([{"Manual": []}])
            );
            assert_eq!(
                document["components"]["securitySchemes"]["Manual"]["scheme"],
                "bearer"
            );
        }
    }
}

mod response_media {
    use super::*;
    use fastapi_rust::core::{Binary, Html, NoContent};
    use serde_json::Value;

    #[get("/notice")]
    async fn notice() -> Html {
        Html::new("<p>Ready</p>")
    }

    #[get("/bytes")]
    async fn bytes() -> Binary {
        Binary::new(vec![0xFF])
    }

    type EraseResult = Result<NoContent, HttpError>;

    #[delete("/erase", response(404, String, "Missing record"))]
    async fn erase() -> EraseResult {
        Ok(NoContent)
    }

    #[post("/empty")]
    async fn empty() {}

    #[get("/opaque-return")]
    async fn opaque_return() -> Result<impl IntoResponse, HttpError> {
        Ok("ready")
    }

    #[test]
    fn fixed_responses_publish_the_runtime_status_and_media_type() {
        let client = TestClient::new(
            App::builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .route_entry(notice_route())
                .route_entry(bytes_route())
                .route_entry(erase_route())
                .route_entry(empty_route())
                .route_entry(opaque_return_route())
                .get("/text", |_, _| std::future::ready(String::from("ready")))
                .build(),
        );
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let paths = &spec["paths"];
        for (path, media) in [
            ("/notice", "text/html"),
            ("/text", "text/plain"),
            ("/bytes", "application/octet-stream"),
        ] {
            let response = client.get(path).send();
            assert_eq!(response.status(), StatusCode::OK);
            let header = std::str::from_utf8(response.header("content-type").unwrap()).unwrap();
            assert_eq!(header.split(';').next().unwrap(), media);
            let content = &paths[path]["get"]["responses"]["200"]["content"][media];
            assert!(content.is_object());
            if media.starts_with("text/") {
                assert_eq!(content["schema"]["type"], "string");
            } else {
                assert!(content.get("schema").is_none());
            }
        }
        assert_eq!(client.get("/opaque-return").send().text(), "ready");
        assert_eq!(
            client.post("/empty").send().status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            client.delete("/erase").send().status(),
            StatusCode::NO_CONTENT
        );
        for (path, method) in [("/empty", "post"), ("/erase", "delete")] {
            let responses = &paths[path][method]["responses"];
            assert!(responses.get("200").is_none());
            assert_eq!(responses["204"]["description"], "No Content");
            assert!(responses["204"].get("content").is_none());
        }
        assert_eq!(
            paths["/erase"]["delete"]["responses"]["404"]["description"],
            "Missing record"
        );
    }
}

mod response_projection {
    use super::*;
    use fastapi_rust::ResponseFieldSelection as Selection;
    use fastapi_rust::core::exclude_fields;

    #[derive(
        Default, Serialize, Validate, JsonSchema, fastapi_rust::macros::ResponseModelAliases,
    )]
    #[serde(
        default = "AliasedUser::default",
        rename_all(deserialize = "snake_case", serialize = "camelCase")
    )]
    struct AliasedUser {
        user_name: String,
        #[serde(
            default = "String::new",
            rename(deserialize = "incoming_password", serialize = "privatePassword")
        )]
        password: String,
    }

    #[get("/project-aliased-users")]
    async fn aliased_users() -> ValidatedResponse<Vec<AliasedUser>> {
        ValidatedResponse::new(vec![AliasedUser {
            user_name: "Alice".into(),
            password: "private-password".into(),
        }])
        .with_config(
            ResponseModelConfig::new()
                .with_aliases_from::<AliasedUser>()
                .by_alias(true)
                .exclude(["password".to_string()].into_iter().collect()),
        )
    }

    #[test]
    fn macro_routes_exclude_directionally_renamed_secrets_using_derived_metadata() {
        let client = TestClient::new(App::builder().route_entry(aliased_users_route()).build());
        let response = client.get("/project-aliased-users").send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<serde_json::Value>().unwrap(),
            serde_json::json!([
                {"userName": "Alice"}
            ])
        );
        assert!(!response.text().contains("private-"));
    }

    #[derive(Serialize, Validate, JsonSchema)]
    #[serde(rename_all = "camelCase")]
    struct User {
        #[validate(range(min = 1))]
        id: u32,
        user_name: String,
        password: String,
        #[validate(nested)]
        profile: Profile,
    }

    #[derive(Serialize, Validate, JsonSchema)]
    #[serde(rename_all = "camelCase")]
    struct Profile {
        secret_token: String,
        nickname: Option<String>,
        labels: Vec<Option<String>>,
    }

    fn user(id: u32) -> User {
        User {
            id,
            user_name: format!("user-{id}"),
            password: format!("private-password-{id}"),
            profile: Profile {
                secret_token: format!("private-token-{id}"),
                nickname: None,
                labels: vec![None, Some("public".to_owned())],
            },
        }
    }

    #[get("/project-users")]
    async fn users() -> ValidatedResponse<Vec<User>> {
        exclude_fields(vec![user(1), user(2)], &["password", "profile"])
    }

    #[derive(Serialize, Validate, JsonSchema)]
    #[serde(rename_all = "camelCase")]
    struct Envelope {
        #[validate(nested)]
        user_records: Vec<Option<User>>,
        next_cursor: Option<String>,
        internal_note: String,
    }

    #[get("/project-nested")]
    async fn nested() -> ValidatedResponse<Envelope> {
        let include = Selection::nested([
            (
                "user_records",
                Selection::all_items(Selection::fields(["id", "userName", "password", "profile"])),
            ),
            ("next_cursor", Selection::All),
        ]);
        let exclude = Selection::nested([(
            "user_records",
            Selection::Items {
                all: Some(Box::new(Selection::nested([
                    ("password", Selection::All),
                    ("profile", Selection::fields(["secretToken"])),
                ]))),
                indices: [(-1, Selection::fields(["profile"]))].into_iter().collect(),
            },
        )]);
        ValidatedResponse::new(Envelope {
            user_records: vec![Some(user(1)), None, Some(user(2))],
            next_cursor: None,
            internal_note: "private-note".to_owned(),
        })
        .with_config(
            ResponseModelConfig::new()
                .with_aliases(&[
                    ("user_records", "userRecords"),
                    ("next_cursor", "nextCursor"),
                    ("internal_note", "internalNote"),
                ])
                .by_alias(true)
                .include_selection(include)
                .exclude_selection(exclude)
                .exclude_none(true),
        )
    }

    #[get("/project-indices")]
    async fn indices() -> ValidatedResponse<Vec<User>> {
        ValidatedResponse::new(vec![user(1), user(2), user(3), user(4)]).with_config(
            ResponseModelConfig::new()
                .include(["id", "userName"].into_iter().map(String::from).collect())
                .include_selection(Selection::items([
                    (0, Selection::All),
                    (2, Selection::All),
                    (-1, Selection::All),
                ]))
                .exclude_selection(Selection::items([
                    (0, Selection::All),
                    (-1, Selection::fields(["userName"])),
                ])),
        )
    }

    #[get("/project-invalid")]
    async fn invalid_selection() -> ValidatedResponse<Vec<User>> {
        ValidatedResponse::new(vec![user(1)]).with_config(
            ResponseModelConfig::new().exclude_selection(Selection::fields(["password"])),
        )
    }

    #[get("/project-invalid-model")]
    async fn invalid_model() -> ValidatedResponse<Vec<User>> {
        // Filtering cannot hide a model-validation failure in an excluded field.
        exclude_fields(vec![user(0)], &["id", "password", "profile"])
    }

    #[test]
    fn flat_response_filters_protect_every_model_in_a_collection() {
        let client = TestClient::new(App::builder().route_entry(users_route()).build());
        let response = client.get("/project-users").send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<serde_json::Value>().unwrap(),
            serde_json::json!([
                {"id": 1, "userName": "user-1"},
                {"id": 2, "userName": "user-2"},
            ])
        );
        assert!(!response.text().contains("private-"));
    }

    #[test]
    fn nested_response_projection_handles_aliases_and_preserves_null_array_elements() {
        let client = TestClient::new(App::builder().route_entry(nested_route()).build());
        let response = client.get("/project-nested").send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<serde_json::Value>().unwrap(),
            serde_json::json!({
                "userRecords": [
                    {
                        "id": 1,
                        "userName": "user-1",
                        "profile": {"labels": [null, "public"]},
                    },
                    null,
                    {"id": 2, "userName": "user-2"},
                ]
            })
        );
        assert!(!response.text().contains("private-"));
    }

    #[test]
    fn response_array_inclusion_and_exclusion_use_the_original_indices() {
        let client = TestClient::new(App::builder().route_entry(indices_route()).build());
        let response = client.get("/project-indices").send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<serde_json::Value>().unwrap(),
            serde_json::json!([
                {"id": 3, "userName": "user-3"},
                {"id": 4},
            ])
        );
    }

    #[test]
    fn invalid_response_filters_and_invalid_models_fail_without_exposing_data() {
        let client = TestClient::new(
            App::builder()
                .route_entry(invalid_selection_route())
                .route_entry(invalid_model_route())
                .build(),
        );
        for path in ["/project-invalid", "/project-invalid-model"] {
            let response = client.get(path).send();
            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{path}"
            );
            assert!(!response.text().contains("private-"), "{path}");
            assert!(!response.text().contains("user-"), "{path}");
        }
    }
}

mod global_dependencies {
    use super::*;
    use fastapi_rust::core::middleware::{BoxFuture, ControlFlow, Middleware};
    use fastapi_rust::extract::{HeaderName, NamedHeader};
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    fn ready<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("this test uses immediately ready dependencies"),
        }
    }

    fn events() -> CleanupEvents {
        CleanupEvents(Arc::new(Mutex::new(Vec::new())))
    }

    struct ObserveMiddleware(CleanupEvents);

    impl Middleware for ObserveMiddleware {
        fn before<'a>(
            &'a self,
            _ctx: &'a RequestContext,
            _req: &'a mut Request,
        ) -> BoxFuture<'a, ControlFlow> {
            self.0.record("before");
            Box::pin(std::future::ready(ControlFlow::Continue))
        }

        fn after<'a>(
            &'a self,
            _ctx: &'a RequestContext,
            _req: &'a Request,
            response: Response,
        ) -> BoxFuture<'a, Response> {
            self.0.record("after");
            Box::pin(std::future::ready(
                response.header("x-global-after", b"yes".to_vec()),
            ))
        }
    }

    fn recording_dependency(name: &'static str) -> RouterDependency {
        RouterDependency::new_boxed(name, move |ctx, req| {
            Box::pin(async move {
                let State(events) = State::<CleanupEvents>::from_request(ctx, req)
                    .await
                    .unwrap();
                let Path(id) = Path::<String>::from_request(ctx, req).await.unwrap();
                events.record(name);
                if name == "global" && id == "blocked" {
                    return Err(Response::with_status(StatusCode::FORBIDDEN));
                }
                req.insert_extension(id);
                Ok(())
            })
        })
    }

    #[get("/global-order/{id}")]
    async fn ordered(
        Path(id): Path<String>,
        State(events): State<CleanupEvents>,
        req: &mut Request,
    ) -> Json<String> {
        assert_eq!(req.get_extension::<String>(), Some(&id));
        events.record("handler");
        Json(id)
    }

    #[test]
    fn global_guards_prepend_to_included_routes_and_short_circuit_inside_middleware() {
        let events = events();
        let app = App::builder()
            .dependency(recording_dependency("replaced"))
            .route_entry(ordered_route())
            .dependencies(vec![recording_dependency("global")])
            .include_router_with_config(
                APIRouter::new()
                    .prefix("/included")
                    .dependency(recording_dependency("router"))
                    .route_entry(ordered_route()),
                IncludeConfig::new().dependency(recording_dependency("include")),
            )
            .dependency(recording_dependency("last global"))
            .state(events.clone())
            .middleware(ObserveMiddleware(events.clone()))
            .build();
        let client = TestClient::new(app);
        for (path, expected) in [
            (
                "/global-order/42",
                vec!["before", "global", "last global", "handler", "after"],
            ),
            (
                "/included/global-order/42",
                vec![
                    "before",
                    "global",
                    "last global",
                    "include",
                    "router",
                    "handler",
                    "after",
                ],
            ),
        ] {
            events.0.lock().unwrap().clear();
            let response = client.get(path).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<String>().unwrap(), "42");
            assert_eq!(response.header_str("x-global-after"), Some("yes"));
            assert_eq!(events.snapshot(), expected);
        }
        events.0.lock().unwrap().clear();
        let rejected = client.get("/included/global-order/blocked").send();
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        assert_eq!(rejected.header_str("x-global-after"), Some("yes"));
        assert_eq!(events.snapshot(), ["before", "global", "after"]);
    }

    #[test]
    fn explicit_hidden_static_head_and_options_routes_are_guarded_but_generated_docs_are_public() {
        let events = events();
        let recorded = events.clone();
        let client = TestClient::new(
            App::builder()
                .config(
                    AppConfig::new().trailing_slash_mode(
                        fastapi_rust::core::routing::TrailingSlashMode::Redirect,
                    ),
                )
                .route_entry(ordered_route().include_in_schema(false))
                .static_files(
                    fastapi_rust::StaticFiles::new("missing-global-test-files").prefix("/assets"),
                )
                .route("/explicit-options", Method::Options, |_, _| async {
                    StatusCode::OK
                })
                .dependency(RouterDependency::new("deny", move |_, _| {
                    recorded.record("guard");
                    std::future::ready(Err(Response::with_status(StatusCode::FORBIDDEN)))
                }))
                .enable_docs(fastapi_rust::core::docs::DocsConfig::default())
                .build(),
        );
        for (method, path) in [
            (Method::Get, "/global-order/42"),
            (Method::Head, "/global-order/42"),
            (Method::Get, "/assets/missing.txt"),
            (Method::Options, "/explicit-options"),
        ] {
            assert_eq!(
                client.request(method, path).send().status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(events.snapshot().len(), 4);
        for path in ["/openapi.json", "/docs", "/redoc", "/docs/oauth2-redirect"] {
            assert_eq!(client.get(path).send().status(), StatusCode::OK, "{path}");
        }
        for (method, path, status) in [
            (Method::Get, "/missing", StatusCode::NOT_FOUND),
            (
                Method::Post,
                "/global-order/42",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (Method::Options, "/global-order/42", StatusCode::NO_CONTENT),
            (
                Method::Get,
                "/global-order/42/",
                StatusCode::PERMANENT_REDIRECT,
            ),
        ] {
            assert_eq!(
                client.request(method, path).send().status(),
                status,
                "{path}"
            );
        }
        assert_eq!(
            events.snapshot().len(),
            4,
            "routing and generated docs must skip guards"
        );
    }

    #[derive(Clone)]
    struct User(String);

    impl FromDependency for User {
        type Error = HttpError;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let State(events) = State::<CleanupEvents>::from_request(ctx, req)
                .await
                .unwrap();
            events.record("resolve user");
            let user = req
                .headers()
                .get("x-user")
                .ok_or_else(HttpError::unauthorized)?;
            Ok(Self(String::from_utf8_lossy(user).into_owned()))
        }
    }

    #[get("/global-user")]
    async fn user(user: Depends<User>, State(events): State<CleanupEvents>) -> Json<String> {
        events.record("handler");
        Json(user.into_inner().0)
    }

    #[test]
    fn typed_global_dependencies_share_cache_overrides_and_exact_exception_handlers() {
        let events = events();
        let app = Arc::new(
            App::builder()
                .route_entry(user_route())
                .dependency(RouterDependency::from_extractor::<Depends<User>>())
                .state(events.clone())
                .exception_handler(|_, _: HttpError| {
                    Response::with_status(StatusCode::UNAUTHORIZED)
                        .header("x-global-error", b"typed".to_vec())
                })
                .build(),
        );
        let client = TestClient::new(Arc::clone(&app));
        assert_eq!(
            client
                .get("/global-user")
                .header("x-user", "alice")
                .send()
                .json::<String>()
                .unwrap(),
            "alice",
        );
        assert_eq!(events.snapshot(), ["resolve user", "handler"]);
        events.0.lock().unwrap().clear();
        app.override_dependency_value(User("override".to_owned()));
        assert_eq!(
            client.get("/global-user").send().json::<String>().unwrap(),
            "override"
        );
        assert_eq!(events.snapshot(), ["handler"]);
        app.clear_dependency_overrides();
        events.0.lock().unwrap().clear();
        let rejected = client.get("/global-user").send();
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(rejected.header_str("x-global-error"), Some("typed"));
        assert_eq!(events.snapshot(), ["resolve user"]);
    }

    #[derive(Clone)]
    struct Managed<const FUNCTION: bool>(CleanupEvents);

    impl<const FUNCTION: bool> FromDependencyWithCleanup for Managed<FUNCTION> {
        type Value = Self;
        type Error = HttpError;

        async fn setup(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<(Self, Option<CleanupFn>), Self::Error> {
            let State(events) = State::<CleanupEvents>::from_request(ctx, req)
                .await
                .unwrap();
            events.record(if FUNCTION {
                "setup function"
            } else {
                "setup request"
            });
            let cleanup_events = events.clone();
            let cleanup: CleanupFn = Box::new(move || {
                Box::pin(async move {
                    cleanup_events.record(if FUNCTION {
                        "cleanup function"
                    } else {
                        "cleanup request"
                    });
                })
            });
            Ok((Self(events), Some(cleanup)))
        }
    }

    #[get("/global-managed")]
    async fn managed(
        function: DependsCleanup<Managed<true>, FunctionScope>,
        request: DependsCleanup<Managed<false>>,
        req: &mut Request,
    ) -> Response {
        assert!(Arc::ptr_eq(&function.0.0.0, &request.0.0.0));
        function.0.0.record("handler");
        req.background_tasks().add(move || {
            assert!(request.0.0.snapshot().contains(&"cleanup function"));
            assert!(!request.0.0.snapshot().contains(&"cleanup request"));
            request.0.0.record("background");
        });
        Response::ok().body(ResponseBody::stream(
            fastapi_rust::http::streaming::ChunkedBytes::new(b"protected stream".to_vec(), 5),
        ))
    }

    #[test]
    fn global_managed_dependencies_retain_scopes_on_streams_and_rejections() {
        for rejected in [false, true] {
            let events = events();
            let app = App::builder()
                .state(events.clone())
                .dependency(RouterDependency::from_extractor::<
                    DependsCleanup<Managed<true>, FunctionScope>,
                >())
                .dependency(RouterDependency::from_extractor::<
                    DependsCleanup<Managed<false>>,
                >())
                .dependency(RouterDependency::new("policy", move |_, _| {
                    std::future::ready(if rejected {
                        Err(Response::with_status(StatusCode::FORBIDDEN))
                    } else {
                        Ok(())
                    })
                }))
                .route_entry(managed_route())
                .build();
            let ctx = RequestContext::new(Cx::for_testing(), 1);
            let mut req = Request::new(Method::Get, "/global-managed");
            let response = ready(app.handle(&ctx, &mut req));
            assert_eq!(ctx.function_cleanup_stack().len(), 0);
            assert_eq!(ctx.cleanup_stack().len(), 1);
            if rejected {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                assert_eq!(
                    events.snapshot(),
                    ["setup function", "setup request", "cleanup function"]
                );
                assert!(App::take_background_tasks(&mut req).is_none());
                drop(response);
            } else {
                assert_eq!(
                    events.snapshot(),
                    [
                        "setup function",
                        "setup request",
                        "handler",
                        "cleanup function"
                    ]
                );
                let (_, _, body) = response.into_parts();
                let ResponseBody::Stream(mut stream) = body else {
                    panic!("stream must be unconsumed")
                };
                let mut bytes = Vec::new();
                while let Some(chunk) = ready(std::future::poll_fn(|task| {
                    fastapi_rust::core::poll_body_chunk(&mut stream, task)
                })) {
                    assert!(!events.snapshot().contains(&"cleanup request"));
                    bytes.extend(chunk.unwrap());
                }
                assert_eq!(bytes, b"protected stream");
                drop(stream);
                ready(App::take_background_tasks(&mut req).unwrap().execute_all());
            }
            assert_eq!(ready(ctx.run_request_cleanups()), 1);
            assert_eq!(events.snapshot().last(), Some(&"cleanup request"));
        }
    }

    struct ReadScope;

    impl SecurityScopeConfig for ReadScope {
        const SCOPES: &'static [&'static str] = &["read"];
    }

    #[derive(Clone)]
    struct Account(Vec<String>);

    impl FromDependency for Account {
        type Error = HttpError;

        fn security_metadata_with_state(
            state: &fastapi_rust::StateContainer,
        ) -> Option<fastapi_rust::openapi::SecurityMetadata> {
            OAuth2PasswordBearer::security_metadata_with_state(state)
        }

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let token = OAuth2PasswordBearer::from_request(ctx, req)
                .await
                .map_err(|_| HttpError::unauthorized())?;
            let scopes = ctx.security_scopes().scopes.clone();
            if token.token() != "allowed" || scopes.iter().any(|scope| scope != "read") {
                return Err(HttpError::forbidden());
            }
            let State(events) = State::<CleanupEvents>::from_request(ctx, req)
                .await
                .unwrap();
            events.record("authorize");
            Ok(Self(scopes))
        }
    }

    #[get("/global-security")]
    async fn secured(account: Security<Account, ReadScope>) -> Json<Vec<String>> {
        Json(account.into_inner().0)
    }

    #[test]
    fn global_security_uses_final_state_and_combines_with_router_metadata_and_cached_scopes() {
        let events = events();
        let app = App::builder()
            .dependency(RouterDependency::from_extractor::<
                Security<Account, ReadScope>,
            >())
            .route_entry(secured_route())
            .include_router(
                APIRouter::new()
                    .prefix("/included")
                    .dependency(RouterDependency::from_extractor::<Option<ApiKey>>())
                    .route_entry(secured_route()),
            )
            .state(events.clone())
            .state(
                fastapi_rust::OAuth2PasswordBearerConfig::new("/accounts/token")
                    .with_scheme_name("Accounts")
                    .with_scope("read", "Read accounts"),
            )
            .state(ApiKeyConfig::header("X-Optional-Key"))
            .openapi(fastapi_rust::OpenApiConfig::new())
            .build();
        let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
        let client = TestClient::new(app);
        let document = client
            .get("/openapi.json")
            .send()
            .json::<serde_json::Value>()
            .unwrap();
        assert_eq!(document, exported);
        assert_eq!(
            document["components"]["securitySchemes"]["Accounts"]["flows"]["password"]["tokenUrl"],
            "/accounts/token"
        );
        assert_eq!(
            document["components"]["securitySchemes"]["ApiKey"]["name"],
            "X-Optional-Key"
        );
        assert_eq!(
            document["paths"]["/global-security"]["get"]["security"],
            serde_json::json!([{"Accounts": ["read"]}])
        );
        assert_eq!(
            document["paths"]["/included/global-security"]["get"]["security"],
            serde_json::json!([{"Accounts": ["read"]}])
        );
        for path in ["/global-security", "/included/global-security"] {
            let response = client
                .get(path)
                .header("authorization", "Bearer allowed")
                .send();
            assert_eq!(response.json::<Vec<String>>().unwrap(), ["read"]);
        }
        assert_eq!(
            events.snapshot(),
            ["authorize", "authorize"],
            "guard and handler share the scoped cache"
        );
        assert_eq!(
            client.get("/global-security").send().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    struct TenantRevision;

    impl HeaderName for TenantRevision {
        const NAME: &'static str = "x-tenant-revision";
    }

    #[test]
    fn optional_global_validation_preserves_rejections_and_custom_error_contracts() {
        for custom_error in [false, true] {
            let mut builder = App::builder()
                .dependency(RouterDependency::from_extractor::<
                    Option<NamedHeader<u32, TenantRevision>>,
                >())
                .get("/optional-tenant", |_, _| async { StatusCode::OK })
                .openapi(fastapi_rust::OpenApiConfig::new());
            if custom_error {
                builder = builder.exception_handler(|_, _: fastapi_rust::HeaderExtractError| {
                    Response::with_status(StatusCode::BAD_REQUEST)
                        .header("x-global-error", b"header".to_vec())
                });
            }
            let client = TestClient::new(builder.build());
            assert_eq!(
                client.get("/optional-tenant").send().status(),
                StatusCode::OK
            );
            assert_eq!(
                client
                    .get("/optional-tenant")
                    .header("x-tenant-revision", "7")
                    .send()
                    .status(),
                StatusCode::OK
            );
            let rejected = client
                .get("/optional-tenant")
                .header("x-tenant-revision", "bad")
                .send();
            assert_eq!(
                rejected.status(),
                if custom_error {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::UNPROCESSABLE_ENTITY
                }
            );
            if custom_error {
                assert_eq!(rejected.header_str("x-global-error"), Some("header"));
            }
            let document = client
                .get("/openapi.json")
                .send()
                .json::<serde_json::Value>()
                .unwrap();
            assert_eq!(
                document["paths"]["/optional-tenant"]["get"]["responses"]
                    .get("422")
                    .is_some(),
                !custom_error
            );
        }
    }

    #[test]
    fn global_websocket_dependencies_gate_admission_and_retain_resources_until_finalization() {
        for allowed in [false, true] {
            let events = events();
            let app = App::builder()
                .state(events.clone())
                .middleware(ObserveMiddleware(events.clone()))
                .dependency(RouterDependency::from_extractor::<
                    DependsCleanup<Managed<true>, FunctionScope>,
                >())
                .dependency(RouterDependency::from_extractor::<
                    DependsCleanup<Managed<false>>,
                >())
                .dependency(recording_dependency("ws guard"))
                .dependency(RouterDependency::from_extractor::<
                    NamedHeader<u32, TenantRevision>,
                >())
                .exception_handler(|_, _: fastapi_rust::HeaderExtractError| {
                    Response::with_status(StatusCode::UNAUTHORIZED)
                        .header("x-global-error", b"websocket".to_vec())
                })
                .websocket("/global-ws/{id}", |_, _, _| async { Ok(()) })
                .build();
            let ctx = RequestContext::new(Cx::for_testing(), 1);
            let mut req = Request::new(Method::Get, "/global-ws/42");
            if allowed {
                req.headers_mut().insert("x-tenant-revision", b"7".to_vec());
            }
            let response = ready(app.handle_websocket_upgrade(&ctx, &mut req, "test-accept"));
            assert_eq!(
                response.status(),
                if allowed {
                    StatusCode::SWITCHING_PROTOCOLS
                } else {
                    StatusCode::UNAUTHORIZED
                }
            );
            assert_eq!(
                req.get_extension::<String>().map(String::as_str),
                Some("42")
            );
            assert_eq!(
                events.snapshot(),
                [
                    "before",
                    "setup function",
                    "setup request",
                    "ws guard",
                    "after"
                ]
            );
            assert_eq!(ctx.function_cleanup_stack().len(), 1);
            assert_eq!(ctx.cleanup_stack().len(), 1);
            drop(response);
            assert_eq!(ready(ctx.run_request_cleanups()), 2);
            assert_eq!(
                &events.snapshot()[5..],
                ["cleanup function", "cleanup request"]
            );
        }

        // A guard cannot forge successful admission without reaching the terminal handler.
        let app = App::builder()
            .dependency(RouterDependency::new("forged upgrade", |_, _| async {
                Err(Response::with_status(StatusCode::SWITCHING_PROTOCOLS))
            }))
            .websocket("/forged", |_, _, _| async { Ok(()) })
            .build();
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/forged");
        assert_eq!(
            ready(app.handle_websocket_upgrade(&ctx, &mut req, "test-accept")).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}

mod request_validation_aggregation {
    use super::*;
    use fastapi_rust::core::{
        Body, Cookie, CookieName, FromDependency, HeaderName, JsonExtractError, NamedHeader,
        Request, RequestBodyStreamError, RequestContext, ValidationErrors,
    };
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Calls {
        endpoint: AtomicUsize,
        dependency: AtomicUsize,
        cleanup: AtomicUsize,
    }

    struct Revision;
    impl HeaderName for Revision {
        const NAME: &'static str = "x-revision";
    }

    struct Session;
    impl CookieName for Session {
        const NAME: &'static str = "session";
    }

    #[derive(Deserialize, JsonSchema)]
    struct Filter {
        limit: u32,
    }

    #[derive(Deserialize, JsonSchema, Validate)]
    struct Input {
        #[validate(range(min = 1))]
        quantity: u32,
        #[validate(length(min = 3))]
        label: String,
    }

    #[derive(Clone)]
    struct Between;

    impl FromDependency for Between {
        type Error = HttpError;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let calls = State::<Arc<Calls>>::from_request(ctx, req)
                .await
                .map_err(|_| HttpError::internal())?
                .0;
            calls.dependency.fetch_add(1, Ordering::SeqCst);
            ctx.cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    calls.cleanup.fetch_add(1, Ordering::SeqCst);
                })
            }));
            Ok(Self)
        }
    }

    #[post("/aggregate/{id}")]
    async fn across_sources(
        _id: Path<u32>,
        filter: Query<Filter>,
        _revision: NamedHeader<u32, Revision>,
        _session: Cookie<u32, Session>,
        _body: Valid<Json<Input>>,
        calls: State<Arc<Calls>>,
    ) -> Json<u32> {
        calls.endpoint.fetch_add(1, Ordering::SeqCst);
        Json(filter.limit)
    }

    fn locations(body: &Value) -> Vec<Value> {
        body["detail"]
            .as_array()
            .expect("structured validation errors")
            .iter()
            .map(|error| error["loc"].clone())
            .collect()
    }

    #[test]
    fn combines_request_sources_and_all_model_validators_in_declaration_order() {
        let calls = Arc::new(Calls::default());
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&calls))
                // The outer rejection types are Path/Query/Header/Cookie/Valid.
                // Normalizing them must not redispatch to this inner error type.
                .exception_handler::<ValidationErrors, _>(|_, _| {
                    panic!("normalized errors reached an unrelated exact-type handler")
                })
                .route_entry(across_sources_route())
                .build(),
        );
        let rejected = client
            .post("/aggregate/bad?limit=invalid")
            .header_str("x-revision", "bad")
            .json(&json!({"quantity":0,"label":"x"}))
            .send();
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = rejected.json().unwrap();
        assert_eq!(
            locations(&body),
            vec![
                json!(["path", "id"]),
                json!(["query", "limit"]),
                json!(["header", "x-revision"]),
                json!(["cookie", "session"]),
                json!(["body", "quantity"]),
                json!(["body", "label"]),
            ]
        );
        assert_eq!(body["detail"][0]["input"], "bad");
        assert_eq!(body["detail"][1]["input"], "invalid");
        assert_eq!(body["detail"][5]["ctx"]["min_length"], 3);
        assert_eq!(calls.endpoint.load(Ordering::SeqCst), 0);

        let accepted = client
            .post("/aggregate/4?limit=5")
            .header_str("x-revision", "6")
            .header_str("cookie", "session=7")
            .json(&json!({"quantity":1,"label":"valid"}))
            .send();
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(accepted.json::<u32>().unwrap(), 5);
        assert_eq!(calls.endpoint.load(Ordering::SeqCst), 1);
    }

    #[post("/aggregate-shared")]
    async fn shared(
        first: Json<u32>,
        _between: Depends<Between>,
        optional: Option<Json<u32>>,
        last: Valid<Json<Input>>,
        filter: Query<Filter>,
        calls: State<Arc<Calls>>,
    ) -> Json<u32> {
        calls.endpoint.fetch_add(1, Ordering::SeqCst);
        Json(first.0 + optional.map_or(0, |value| value.0) + last.quantity + filter.limit)
    }

    #[test]
    fn shared_json_collects_fields_with_default_handlers_and_finalizes_dependencies() {
        for defaults in [false, true] {
            let calls = Arc::new(Calls::default());
            let mut builder = App::builder()
                .state(Arc::clone(&calls))
                .openapi(fastapi_rust::OpenApiConfig::new())
                .route_entry(shared_route());
            if defaults {
                builder = builder.with_default_exception_handlers();
            }
            let client = TestClient::new(builder.build());
            let response = client
                .post("/aggregate-shared?limit=no")
                .json(&json!({"optional":"bad","last":{"quantity":0,"label":"x"}}))
                .send();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                locations(&response.json::<Value>().unwrap()),
                vec![
                    json!(["body", "first"]),
                    json!(["body", "optional"]),
                    json!(["body", "last", "quantity"]),
                    json!(["body", "last", "label"]),
                    json!(["query", "limit"]),
                ]
            );
            assert_eq!(calls.endpoint.load(Ordering::SeqCst), 0);
            assert_eq!(calls.dependency.load(Ordering::SeqCst), 1);
            assert_eq!(calls.cleanup.load(Ordering::SeqCst), 1);
            let spec: Value = client.get("/openapi.json").send().json().unwrap();
            assert!(
                spec["paths"]["/aggregate-shared"]["post"]["responses"]
                    .get("422")
                    .is_some()
            );

            let accepted = client
                .post("/aggregate-shared?limit=2")
                .json(&json!({"first":3,"last":{"quantity":1,"label":"valid"}}))
                .send();
            assert_eq!(accepted.status(), StatusCode::OK);
            assert_eq!(accepted.json::<u32>().unwrap(), 6);
            assert_eq!(calls.endpoint.load(Ordering::SeqCst), 1);
            assert_eq!(calls.cleanup.load(Ordering::SeqCst), 2);
        }
    }

    #[test]
    fn malformed_shared_json_is_read_once_and_reports_one_body_error() {
        let calls = Arc::new(Calls::default());
        let app = App::builder()
            .state(Arc::clone(&calls))
            .route_entry(shared_route())
            .build();
        let reads = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&reads);
        let chunks = [Ok(b"{\"first\":".to_vec()), Ok(b"broken}".to_vec())]
            .into_iter()
            .inspect(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
            });
        let mut request = Request::new(Method::Post, "/aggregate-shared?limit=bad");
        request
            .headers_mut()
            .insert("content-type", b"application/json".to_vec());
        request.set_body(Body::streaming(asupersync::stream::iter(chunks)));
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        let response = futures_executor::block_on(async {
            let response = app.handle(&ctx, &mut request).await;
            ctx.run_request_cleanups().await;
            response
        });
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let ResponseBody::Bytes(bytes) = response.body_ref() else {
            panic!("expected JSON error bytes");
        };
        let body: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            locations(&body),
            vec![json!(["body"]), json!(["query", "limit"])]
        );
        assert_eq!(body["detail"][0]["type"], "json_invalid");
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert_eq!(calls.endpoint.load(Ordering::SeqCst), 0);
        assert_eq!(calls.dependency.load(Ordering::SeqCst), 1);
        assert_eq!(calls.cleanup.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn custom_exact_validation_handler_stops_before_later_dependencies() {
        let calls = Arc::new(Calls::default());
        let handled = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&handled);
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&calls))
                .with_default_exception_handlers()
                .exception_handler::<ValidationErrors, _>(move |_, errors| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        errors.errors[0].loc,
                        fastapi_rust::core::error::loc::body_field("first")
                    );
                    Response::with_status(StatusCode::UNPROCESSABLE_ENTITY)
                        .body_text("custom first")
                })
                .route_entry(shared_route())
                .build(),
        );
        let response = client
            .post("/aggregate-shared?limit=bad")
            .json(&json!({}))
            .send();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response.text(), "custom first");
        assert_eq!(handled.load(Ordering::SeqCst), 1);
        assert_eq!(calls.dependency.load(Ordering::SeqCst), 0);
        assert_eq!(calls.endpoint.load(Ordering::SeqCst), 0);
    }

    #[post("/aggregate-optional")]
    async fn optional(
        _filter: Option<Query<Filter>>,
        _body: Option<Json<u32>>,
        calls: State<Arc<Calls>>,
    ) -> &'static str {
        calls.endpoint.fetch_add(1, Ordering::SeqCst);
        "accepted"
    }

    #[test]
    fn optional_absence_succeeds_and_invalid_present_values_aggregate() {
        let calls = Arc::new(Calls::default());
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&calls))
                .route_entry(optional_route())
                .build(),
        );
        assert_eq!(
            client.post("/aggregate-optional").send().status(),
            StatusCode::OK
        );
        let invalid = client
            .post("/aggregate-optional?limit=no")
            .json(&"bad")
            .send();
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            locations(&invalid.json::<Value>().unwrap()),
            vec![json!(["query", "limit"]), json!(["body"])]
        );
        assert_eq!(calls.endpoint.load(Ordering::SeqCst), 1);
    }

    #[get("/aggregate-auth")]
    async fn authenticated(
        _filter: Query<Filter>,
        _token: BearerToken,
        _after: Depends<Between>,
    ) -> &'static str {
        panic!("rejected authentication invoked the handler")
    }

    struct OpaqueRejection;

    impl FromRequest for OpaqueRejection {
        type Error = Response;

        async fn from_request(_: &RequestContext, _: &mut Request) -> Result<Self, Self::Error> {
            Err(Response::with_status(StatusCode::UNPROCESSABLE_ENTITY).body_text("opaque 422"))
        }
    }

    #[get("/aggregate-opaque")]
    async fn opaque(
        _filter: Query<Filter>,
        _opaque: OpaqueRejection,
        _after: Depends<Between>,
    ) -> &'static str {
        panic!("opaque rejection invoked the handler")
    }

    #[test]
    fn authentication_and_opaque_responses_override_collected_validation() {
        let calls = Arc::new(Calls::default());
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&calls))
                .route_entry(authenticated_route())
                .route_entry(opaque_route())
                .build(),
        );
        let auth = client.get("/aggregate-auth?limit=bad").send();
        assert_eq!(auth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(auth.header_str("www-authenticate"), Some("Bearer"));
        let opaque = client.get("/aggregate-opaque?limit=bad").send();
        assert_eq!(opaque.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(opaque.text(), "opaque 422");
        assert_eq!(calls.dependency.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn body_control_failures_keep_their_typed_handler_after_a_query_error() {
        let calls = Arc::new(Calls::default());
        let app = App::builder()
            .state(Arc::clone(&calls))
            .state(fastapi_rust::JsonConfig::new().limit(2))
            .exception_handler::<JsonExtractError, _>(|_, error| {
                assert!(!matches!(error, JsonExtractError::DeserializeError { .. }));
                error
                    .into_response()
                    .header("x-typed-body-error", b"yes".to_vec())
            })
            .route_entry(optional_route())
            .build();
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::PAYLOAD_TOO_LARGE,
            StatusCode::CLIENT_CLOSED_REQUEST,
            StatusCode::GATEWAY_TIMEOUT,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ] {
            let mut ctx = RequestContext::new(Cx::for_testing(), 1);
            if status == StatusCode::CLIENT_CLOSED_REQUEST {
                ctx.cx().cancel_fast(asupersync::types::CancelKind::User);
            } else if status == StatusCode::GATEWAY_TIMEOUT {
                ctx = ctx.with_deadline(asupersync::Time::ZERO);
            }
            let body = if status == StatusCode::BAD_REQUEST {
                Body::streaming(asupersync::stream::iter([Err(RequestBodyStreamError::Io(
                    "broken".into(),
                ))]))
            } else if status == StatusCode::PAYLOAD_TOO_LARGE {
                Body::Bytes(b"123".to_vec())
            } else {
                Body::Bytes(b"1".to_vec())
            };
            let mut request = Request::new(Method::Post, "/aggregate-optional?limit=bad");
            let content_type = if status == StatusCode::UNSUPPORTED_MEDIA_TYPE {
                "text/plain"
            } else {
                "application/json"
            };
            request
                .headers_mut()
                .insert("content-type", content_type.as_bytes().to_vec());
            request.set_body(body);
            let response = futures_executor::block_on(async {
                let response = app.handle(&ctx, &mut request).await;
                ctx.run_request_cleanups().await;
                response
            });
            assert_eq!(response.status(), status);
            assert!(
                response
                    .headers()
                    .iter()
                    .any(|(name, value)| name == "x-typed-body-error" && value == b"yes")
            );
        }
        assert_eq!(calls.endpoint.load(Ordering::SeqCst), 0);
    }

    #[post("/aggregate-files")]
    async fn files(
        _text: Form<Filter>,
        document: UploadFile,
        images: Vec<UploadFile>,
        _after: Depends<Between>,
    ) -> &'static str {
        drop((document, images));
        panic!("invalid multipart fields invoked the handler")
    }

    #[test]
    fn multipart_text_and_named_files_share_one_validation_response() {
        let calls = Arc::new(Calls::default());
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&calls))
                .state(fastapi_rust::MultipartConfig::new().spool_threshold(1))
                .route_entry(files_route())
                .build(),
        );
        let body = concat!(
            "--b\r\nContent-Disposition: form-data; name=\"limit\"\r\n\r\nbad\r\n",
            "--b\r\nContent-Disposition: form-data; name=\"images\"; filename=\"a\"\r\n\r\nabc\r\n",
            "--b\r\nContent-Disposition: form-data; name=\"images\"\r\n\r\ntext\r\n--b--\r\n"
        );
        let response = client
            .post("/aggregate-files")
            .header_str("content-type", "multipart/form-data; boundary=b")
            .body_str(body)
            .send();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            locations(&response.json::<Value>().unwrap()),
            vec![
                json!(["body", "limit"]),
                json!(["body", "document"]),
                json!(["body", "images", 1])
            ]
        );
        assert_eq!(calls.dependency.load(Ordering::SeqCst), 1);
        assert_eq!(calls.cleanup.load(Ordering::SeqCst), 1);
    }

    struct EmptyValidation;

    impl FromRequest for EmptyValidation {
        type Error = ValidationErrors;

        async fn from_request(_: &RequestContext, _: &mut Request) -> Result<Self, Self::Error> {
            Err(ValidationErrors::new())
        }
    }

    #[get("/aggregate-empty")]
    async fn empty_error(_error: EmptyValidation) -> &'static str {
        panic!("a failed extractor invoked the handler with an empty error collection")
    }

    #[test]
    fn an_empty_error_collection_still_prevents_handler_invocation() {
        let client = TestClient::new(App::builder().route_entry(empty_error_route()).build());
        let response = client.get("/aggregate-empty").send();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response.json::<Value>().unwrap(), json!({"detail":[]}));
    }
}

mod mounted_applications {
    use super::*;
    use fastapi_rust::core::middleware::{BoxFuture, ControlFlow, Middleware};
    use fastapi_rust::core::routing::TrailingSlashMode;
    use fastapi_rust::extract::AppState;
    use serde_json::{Value, json};
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    fn ready<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("expected an immediately ready test operation"),
        }
    }

    #[derive(Clone)]
    struct Tenant(&'static str);

    #[derive(Clone, Default)]
    struct Events(Arc<Mutex<Vec<String>>>);

    impl Events {
        fn record(&self, event: impl Into<String>) {
            self.0.lock().unwrap().push(event.into());
        }

        fn snapshot(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    #[get("/items/{id}", operation_id = "mounted_item")]
    async fn item(
        Path(id): Path<String>,
        State(tenant): State<Tenant>,
        req: &mut Request,
    ) -> Json<Value> {
        Json(json!({
            "id": id,
            "tenant": tenant.0,
            "path": req.path(),
            "root": req.root_path(),
            "query": req.query(),
            "raw": req.raw_target(),
            "url": req.url_for("mounted_item", &[("id", &id)], &[("selected", "x/y")]).unwrap(),
            "parent_hidden": req.url_for("parent_operation", &[], &[]).is_err(),
        }))
    }

    #[test]
    fn nested_mounts_preserve_decoded_scope_and_independent_docs_at_each_public_prefix() {
        let child = Arc::new(
            App::builder()
                .config(
                    AppConfig::new()
                        .root_path("/standalone")
                        .trailing_slash_mode(TrailingSlashMode::Redirect),
                )
                .state(Tenant("child"))
                .route_entry(item_route())
                .get("/", |_, _| async { "child root" })
                .enable_docs(fastapi_rust::core::docs::DocsConfig::default())
                .build(),
        );
        let standalone = child.openapi_spec().unwrap().to_owned();
        let middle = App::builder()
            .mount("/café 50%", Arc::clone(&child))
            .build();
        let parent = App::builder()
            .config(AppConfig::new().root_path("/proxy"))
            .mount("/api", middle)
            .mount("/other", Arc::clone(&child))
            .route_entry(fastapi_rust::core::RouteEntry::from_route(
                fastapi_rust::Route::new(Method::Get, "/parent").operation_id("parent_operation"),
                |_, _| Box::pin(async { Response::ok().body_text("parent") }),
            ))
            .enable_docs(fastapi_rust::core::docs::DocsConfig::default())
            .build();
        let client = TestClient::new(parent);
        let target = "/api/caf%C3%A9%2050%25/items/a%20b?tag=x%2Fy&tag=z";
        let value = client.get(target).send().json::<Value>().unwrap();
        assert_eq!(
            value,
            json!({
                "id": "a b", "tenant": "child", "path": "/items/a b",
                "root": "/proxy/api/caf%C3%A9%2050%25", "query": "tag=x%2Fy&tag=z", "raw": target,
                "url": "/proxy/api/caf%C3%A9%2050%25/items/a%20b?selected=x%2Fy", "parent_hidden": true,
            })
        );
        for local in ["/api/caf%C3%A9%2050%25", "/other"] {
            let public = format!("/proxy{local}");
            assert_eq!(client.get(local).send().text(), "child root");
            assert_eq!(client.get(&format!("{local}/")).send().text(), "child root");
            let document = client
                .get(&format!("{local}/openapi.json"))
                .send()
                .json::<Value>()
                .unwrap();
            assert!(document["paths"].get("/items/{id}").is_some());
            assert!(document["paths"].get("/parent").is_none());
            assert_eq!(document["servers"][0]["url"], public);
            let docs = client.get(&format!("{local}/docs")).send();
            assert!(docs.text().contains(&format!("{public}/openapi.json")));
            assert!(
                docs.text()
                    .contains(&format!("{public}/docs/oauth2-redirect"))
            );
            assert!(
                client
                    .get(&format!("{local}/redoc"))
                    .send()
                    .text()
                    .contains(&format!("{public}/openapi.json"))
            );
            let redirect = client
                .get(&format!("{local}/items/42/?tag=a%2Fb&tag=c"))
                .send();
            assert_eq!(redirect.status(), StatusCode::PERMANENT_REDIRECT);
            assert_eq!(
                redirect.header_str("location"),
                Some(format!("{public}/items/42?tag=a%2Fb&tag=c").as_str())
            );
        }
        let parent_doc = client.get("/openapi.json").send().json::<Value>().unwrap();
        assert!(parent_doc["paths"].get("/parent").is_some());
        assert!(parent_doc["paths"].get("/items/{id}").is_none());
        assert!(parent_doc["paths"].get("/api").is_none());
        assert_eq!(child.openapi_spec().unwrap(), standalone);
        assert_eq!(
            child.url_for("mounted_item", &[("id", "42")], &[]).unwrap(),
            "/standalone/items/42"
        );
    }

    #[test]
    fn mounts_use_segment_boundaries_specificity_and_explicit_parent_route_precedence() {
        let client = TestClient::new(
            App::builder()
                .mount(
                    "/api",
                    App::builder()
                        .get("/deep/value", |_, _| async { "broad" })
                        .build(),
                )
                .mount(
                    "/api/deep/",
                    App::builder()
                        .get("/value", |_, _| async { "specific" })
                        .build(),
                )
                .get("/api/deep/owned", |_, _| async { "parent" })
                .mount(
                    "/",
                    App::builder()
                        .get("/fallback", |_, _| async { "fallback" })
                        .build(),
                )
                .build(),
        );
        assert_eq!(client.get("/api/deep/value").send().text(), "specific");
        assert_eq!(client.get("/api/deep/owned").send().text(), "parent");
        assert_eq!(
            client
                .request(Method::Post, "/api/deep/owned")
                .send()
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            client.get("/apix/deep/value").send().status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(client.get("/fallback").send().text(), "fallback");
        for invalid in [
            "relative",
            "//host",
            "/a/../b",
            "/a?b",
            "/{tenant}",
            "/a\\b",
        ] {
            assert!(
                std::panic::catch_unwind(|| {
                    App::builder()
                        .mount(invalid, App::builder().build())
                        .build()
                })
                .is_err(),
                "{invalid}"
            );
        }
        assert!(
            std::panic::catch_unwind(|| {
                App::builder()
                    .mount("/same", App::builder().build())
                    .mount("/same/", App::builder().build())
                    .build()
            })
            .is_err()
        );
    }

    #[derive(Clone)]
    struct Service(&'static str);

    impl FromDependency for Service {
        type Error = HttpError;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let State(tenant) = State::<Tenant>::from_request(ctx, req).await.unwrap();
            let State(events) = State::<Events>::from_request(ctx, req).await.unwrap();
            events.record(format!("{}:provider", tenant.0));
            Ok(Self(tenant.0))
        }
    }

    struct Observe;

    impl Middleware for Observe {
        fn before<'a>(
            &'a self,
            ctx: &'a RequestContext,
            req: &'a mut Request,
        ) -> BoxFuture<'a, ControlFlow> {
            Box::pin(async move {
                let State(tenant) = State::<Tenant>::from_request(ctx, req).await.unwrap();
                let State(events) = State::<Events>::from_request(ctx, req).await.unwrap();
                let service = Depends::<Service>::from_request(ctx, req).await.unwrap();
                events.record(format!(
                    "{}:before:{}:{}",
                    tenant.0,
                    req.path(),
                    service.0.0
                ));
                ctx.response()
                    .set_header(format!("x-staged-{}", tenant.0), b"once".to_vec());
                ControlFlow::Continue
            })
        }

        fn after<'a>(
            &'a self,
            _ctx: &'a RequestContext,
            req: &'a Request,
            response: Response,
        ) -> BoxFuture<'a, Response> {
            let state = req.get_extension::<AppState>().unwrap();
            let tenant = state.get::<Tenant>().unwrap();
            let events = state.get::<Events>().unwrap();
            events.record(format!(
                "{}:after:{}:{}",
                tenant.0,
                req.path(),
                req.root_path()
            ));
            Box::pin(std::future::ready(
                response.header(format!("x-after-{}", tenant.0), b"yes".to_vec()),
            ))
        }
    }

    #[get("/service")]
    async fn service(service: Depends<Service>, response: ResponseContext) -> Json<&'static str> {
        response.set_status(StatusCode::CREATED);
        response.set_cookie(fastapi_rust::core::SetCookie::new("child", "yes"));
        Json(service.0.0)
    }

    #[get("/failure")]
    async fn failure() -> Result<Json<()>, HttpError> {
        Err(HttpError::bad_request())
    }

    #[test]
    fn child_state_overrides_errors_and_response_metadata_are_independent_inside_parent_middleware()
    {
        let events = Events::default();
        let child = Arc::new(
            App::builder()
                .state(Tenant("child"))
                .state(events.clone())
                .middleware(Observe)
                .dependency(RouterDependency::from_extractor::<Depends<Service>>())
                .exception_handler(|_, _: HttpError| {
                    Response::with_status(StatusCode::BAD_REQUEST)
                        .header("x-error-app", b"child".to_vec())
                })
                .route_entry(service_route())
                .route_entry(failure_route())
                .build(),
        );
        let parent = Arc::new(
            App::builder()
                .config(AppConfig::new().root_path("/proxy"))
                .state(Tenant("parent"))
                .state(events.clone())
                .middleware(Observe)
                .dependency(RouterDependency::new("parent-only", |_, _| async {
                    Err(Response::with_status(StatusCode::FORBIDDEN))
                }))
                .exception_handler(|_, _: HttpError| {
                    Response::with_status(StatusCode::FORBIDDEN)
                        .header("x-error-app", b"parent".to_vec())
                })
                .get("/owned", |_, _| async { "owned" })
                .mount("/child", Arc::clone(&child))
                .build(),
        );
        parent.override_dependency_value(Service("parent override"));
        let client = TestClient::new(Arc::clone(&parent));
        let response = client.get("/child/service").send();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.json::<String>().unwrap(), "child");
        assert_eq!(response.header_str("x-staged-child"), Some("once"));
        assert_eq!(response.header_str("x-staged-parent"), None);
        assert_eq!(
            response
                .headers()
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
                .count(),
            1
        );
        assert_eq!(
            events.snapshot(),
            [
                "parent:before:/child/service:parent override",
                "child:provider",
                "child:before:/service:child",
                "child:after:/service:/proxy/child",
                "parent:after:/child/service:/proxy",
            ]
        );
        assert_eq!(client.get("/owned").send().status(), StatusCode::FORBIDDEN);
        let rejected = client.get("/child/failure").send();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        assert_eq!(rejected.header_str("x-error-app"), Some("child"));
        assert_eq!(rejected.header_str("x-staged-child"), None);
        child.override_dependency_value(Service("child override"));
        assert_eq!(
            client
                .get("/child/service")
                .send()
                .json::<String>()
                .unwrap(),
            "child override"
        );
    }

    #[post("/body")]
    async fn body(Json(value): Json<Value>) -> Json<Value> {
        Json(value)
    }

    #[test]
    fn mounted_body_limits_reject_buffered_and_streamed_input_including_direct_stream_reads() {
        use fastapi_rust::core::{Body, RequestBodyStreamError};
        use std::sync::atomic::{AtomicUsize, Ordering};

        for (parent_limit, child_limit, context_limit) in
            [(64, 8, None), (5, 64, None), (64, 64, Some(5))]
        {
            let context = || match context_limit {
                Some(limit) => RequestContext::with_body_limit(Cx::for_testing(), 1, limit),
                None => RequestContext::new(Cx::for_testing(), 1),
            };
            let effective_limit = parent_limit
                .min(child_limit)
                .min(context_limit.unwrap_or(usize::MAX));
            let child = App::builder()
                .config(AppConfig::new().max_body_size(child_limit))
                .route_entry(body_route())
                .post("/unread", |_, _| async { StatusCode::OK })
                .route_entry(fastapi_rust::core::RouteEntry::new_boxed(
                    Method::Post,
                    "/raw",
                    |_, req| {
                        Box::pin(async move {
                            let Body::Stream { stream, .. } = req.take_body() else {
                                panic!("expected streaming input")
                            };
                            let mut stream = stream.into_inner().unwrap();
                            let first =
                                std::future::poll_fn(|task| stream.as_mut().poll_next(task))
                                    .await
                                    .unwrap();
                            let RequestBodyStreamError::TooLarge { received, max } =
                                first.unwrap_err()
                            else {
                                panic!("wrong body rejection")
                            };
                            assert!(
                                std::future::poll_fn(|task| stream.as_mut().poll_next(task))
                                    .await
                                    .is_none()
                            );
                            Response::with_status(StatusCode::PAYLOAD_TOO_LARGE)
                                .body_json(&json!({"received": received, "max": max}))
                        })
                    },
                ))
                .build();
            let app = App::builder()
                .config(AppConfig::new().max_body_size(parent_limit))
                .mount("/child", child)
                .build();
            let payload = br#"{"n":12345}"#.to_vec();
            let ctx = context();
            let mut req = Request::new(Method::Post, "/child/unread");
            req.set_body(Body::Bytes(payload.clone()));
            assert_eq!(
                ready(app.handle(&ctx, &mut req)).status(),
                StatusCode::PAYLOAD_TOO_LARGE
            );
            ready(ctx.run_request_cleanups());
            for streamed in [false, true] {
                let ctx = context();
                let mut req = Request::new(Method::Post, "/child/body");
                req.headers_mut()
                    .insert("content-type", b"application/json".to_vec());
                req.set_body(if streamed {
                    Body::streaming(asupersync::stream::iter([Ok(payload.clone())]))
                } else {
                    Body::Bytes(payload.clone())
                });
                assert_eq!(
                    ready(app.handle(&ctx, &mut req)).status(),
                    StatusCode::PAYLOAD_TOO_LARGE
                );
                ready(ctx.run_request_cleanups());
            }
            let polls = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&polls);
            let chunks = [payload.clone(), b"must not be read".to_vec()]
                .into_iter()
                .map(move |chunk| {
                    observed.fetch_add(1, Ordering::SeqCst);
                    Ok(chunk)
                });
            let ctx = context();
            let mut req = Request::new(Method::Post, "/child/raw");
            req.set_body(Body::streaming(asupersync::stream::iter(chunks)));
            let response = ready(app.handle(&ctx, &mut req));
            let ResponseBody::Bytes(bytes) = response.body_ref() else {
                panic!("expected error detail")
            };
            assert_eq!(
                serde_json::from_slice::<Value>(bytes).unwrap(),
                json!({"received": payload.len(), "max": effective_limit})
            );
            assert_eq!(polls.load(Ordering::SeqCst), 1);
            ready(ctx.run_request_cleanups());
        }
        let client = TestClient::new(
            App::builder()
                .mount(
                    "/child",
                    App::builder()
                        .config(AppConfig::new().max_body_size(8))
                        .route_entry(body_route())
                        .build(),
                )
                .build(),
        );
        assert_eq!(
            client
                .post("/child/body")
                .header("content-type", "application/json")
                .body(br#"{"n":1}"#.to_vec())
                .send()
                .json::<Value>()
                .unwrap(),
            json!({"n": 1})
        );
    }

    #[derive(Clone)]
    struct Resource<const FUNCTION: bool>(Events, &'static str);

    impl<const FUNCTION: bool> FromDependencyWithCleanup for Resource<FUNCTION> {
        type Value = Self;
        type Error = HttpError;

        async fn setup(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<(Self, Option<CleanupFn>), Self::Error> {
            let State(events) = State::<Events>::from_request(ctx, req).await.unwrap();
            let State(tenant) = State::<Tenant>::from_request(ctx, req).await.unwrap();
            let scope = if FUNCTION { "function" } else { "request" };
            events.record(format!("{}:setup:{scope}", tenant.0));
            let cleanup_events = events.clone();
            let cleanup: CleanupFn = Box::new(move || {
                Box::pin(async move {
                    if !FUNCTION {
                        assert!(
                            cleanup_events
                                .snapshot()
                                .contains(&"producer dropped".to_owned())
                        );
                    }
                    cleanup_events.record(format!("{}:cleanup:{scope}", tenant.0));
                })
            });
            Ok((Self(events, tenant.0), Some(cleanup)))
        }
    }

    struct Resources;

    struct Producer {
        body: fastapi_rust::http::streaming::ChunkedBytes,
        events: Events,
    }

    impl asupersync::stream::Stream for Producer {
        type Item = Vec<u8>;

        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            task: &mut Context<'_>,
        ) -> Poll<Option<Self::Item>> {
            let this = self.get_mut();
            assert!(
                this.events
                    .snapshot()
                    .contains(&"child:cleanup:function".to_owned())
            );
            std::pin::Pin::new(&mut this.body).poll_next(task)
        }
    }

    impl Drop for Producer {
        fn drop(&mut self) {
            self.events.record("producer dropped");
        }
    }

    impl Middleware for Resources {
        fn before<'a>(
            &'a self,
            ctx: &'a RequestContext,
            req: &'a mut Request,
        ) -> BoxFuture<'a, ControlFlow> {
            Box::pin(async move {
                let _ = DependsCleanup::<Resource<true>, FunctionScope>::from_request(ctx, req)
                    .await
                    .unwrap();
                let _ = DependsCleanup::<Resource<false>>::from_request(ctx, req)
                    .await
                    .unwrap();
                ControlFlow::Continue
            })
        }

        fn after<'a>(
            &'a self,
            _ctx: &'a RequestContext,
            req: &'a Request,
            response: Response,
        ) -> BoxFuture<'a, Response> {
            let state = req.get_extension::<AppState>().unwrap();
            let events = state.get::<Events>().unwrap();
            let tenant = state.get::<Tenant>().unwrap();
            assert!(
                !events
                    .snapshot()
                    .iter()
                    .any(|event| event.contains(":cleanup:"))
            );
            events.record(format!("{}:after", tenant.0));
            Box::pin(std::future::ready(response))
        }
    }

    #[get("/stream")]
    async fn stream(
        function: DependsCleanup<Resource<true>, FunctionScope>,
        request: DependsCleanup<Resource<false>>,
        req: &mut Request,
    ) -> Response {
        assert_eq!(function.0.1, "child");
        assert_eq!(request.0.1, "child");
        function.0.0.record("handler");
        let events = function.0.0.clone();
        req.background_tasks().add(move || {
            assert!(
                request
                    .0
                    .0
                    .snapshot()
                    .contains(&"child:cleanup:function".to_owned())
            );
            assert!(
                !request
                    .0
                    .0
                    .snapshot()
                    .contains(&"child:cleanup:request".to_owned())
            );
            request.0.0.record("background");
        });
        Response::ok().body(ResponseBody::stream(Producer {
            body: fastapi_rust::http::streaming::ChunkedBytes::new(b"mounted stream".to_vec(), 4),
            events,
        }))
    }

    #[test]
    fn mounted_function_cleanup_waits_for_parent_middleware_and_request_cleanup_waits_for_streams()
    {
        let events = Events::default();
        let child = App::builder()
            .state(Tenant("child"))
            .state(events.clone())
            .middleware(Resources)
            .route_entry(stream_route())
            .build();
        let app = App::builder()
            .state(Tenant("parent"))
            .state(events.clone())
            .middleware(Resources)
            .mount("/child", child)
            .build();
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/child/stream");
        let response = ready(app.handle(&ctx, &mut req));
        assert_eq!(
            events.snapshot(),
            [
                "parent:setup:function",
                "parent:setup:request",
                "child:setup:function",
                "child:setup:request",
                "handler",
                "child:after",
                "parent:after",
                "child:cleanup:function",
                "parent:cleanup:function",
            ]
        );
        assert_eq!(req.path(), "/child/stream");
        assert_eq!(
            req.get_extension::<AppState>()
                .unwrap()
                .get::<Tenant>()
                .unwrap()
                .0,
            "parent"
        );
        let (_, _, body) = response.into_parts();
        let ResponseBody::Stream(mut body) = body else {
            panic!("response should remain streamed")
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = ready(std::future::poll_fn(|task| {
            fastapi_rust::core::poll_body_chunk(&mut body, task)
        })) {
            assert!(
                !events
                    .snapshot()
                    .contains(&"child:cleanup:request".to_owned())
            );
            bytes.extend(chunk.unwrap());
        }
        assert_eq!(bytes, b"mounted stream");
        drop(body);
        ready(App::take_background_tasks(&mut req).unwrap().execute_all());
        ready(ctx.run_request_cleanups());
        assert_eq!(
            &events.snapshot()[9..],
            [
                "producer dropped",
                "background",
                "child:cleanup:request",
                "parent:cleanup:request"
            ]
        );
        assert_eq!(ready(ctx.run_request_cleanups()), 0);
    }

    struct DropProbe(Arc<std::sync::atomic::AtomicUsize>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn interrupted_child<'a>(
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            let State(counter) =
                State::<Arc<std::sync::atomic::AtomicUsize>>::from_request(ctx, req)
                    .await
                    .unwrap();
            let State(tenant) = State::<Tenant>::from_request(ctx, req).await.unwrap();
            assert_eq!(tenant.0, "child");
            assert!(req.path().starts_with("/wait/"));
            assert_eq!(req.root_path(), "/proxy/outer/inner");
            let retained = ctx.clone();
            let probe = DropProbe(counter);
            ctx.cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    std::future::pending::<()>().await;
                    drop((retained, probe));
                })
            }));
            if req.path().ends_with("/panic") {
                panic!("mounted handler panic probe");
            }
            std::future::pending().await
        })
    }

    #[test]
    fn cancelled_and_panicking_nested_mounts_restore_parent_scope_and_discard_child_cycles() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for panic_handler in [false, true] {
            for start_cleanup in [false, true] {
                let dropped = Arc::new(AtomicUsize::new(0));
                let child = App::builder()
                    .state(Tenant("child"))
                    .state(Arc::clone(&dropped))
                    .route_entry(fastapi_rust::core::RouteEntry::new_boxed(
                        Method::Get,
                        "/wait/{kind}",
                        interrupted_child,
                    ))
                    .build();
                let app = App::builder()
                    .config(AppConfig::new().root_path("/proxy"))
                    .state(Tenant("parent"))
                    .mount("/outer", App::builder().mount("/inner", child).build())
                    .build();
                let ctx = RequestContext::new(Cx::for_testing(), 1);
                let target = format!(
                    "/outer/inner/wait/{}?keep=a%2Fb",
                    if panic_handler { "panic" } else { "pending" }
                );
                let mut req = Request::from_target(Method::Get, target.clone()).unwrap();
                {
                    let mut dispatch = Box::pin(app.handle(&ctx, &mut req));
                    let poll = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        dispatch
                            .as_mut()
                            .poll(&mut Context::from_waker(Waker::noop()))
                    }));
                    if panic_handler {
                        assert!(poll.is_err());
                    } else {
                        assert!(poll.unwrap().is_pending());
                    }
                }
                assert_eq!(req.path(), target.split_once('?').unwrap().0);
                assert_eq!(req.root_path(), "/proxy");
                assert_eq!(req.raw_target(), Some(target.as_str()));
                assert_eq!(req.query(), Some("keep=a%2Fb"));
                assert_eq!(
                    req.get_extension::<AppState>()
                        .unwrap()
                        .get::<Tenant>()
                        .unwrap()
                        .0,
                    "parent"
                );
                assert!(req.get_extension::<PathParams>().is_none());
                if start_cleanup {
                    let mut cleanup = Box::pin(ctx.run_request_cleanups());
                    assert!(
                        cleanup
                            .as_mut()
                            .poll(&mut Context::from_waker(Waker::noop()))
                            .is_pending()
                    );
                }
                assert_eq!(dropped.load(Ordering::SeqCst), 0);
                ctx.discard_cleanups();
                assert_eq!(
                    dropped.load(Ordering::SeqCst),
                    1,
                    "nested retained callback cycle must be broken"
                );
            }
        }
    }
}
