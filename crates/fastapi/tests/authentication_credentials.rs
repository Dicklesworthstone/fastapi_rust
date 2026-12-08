//! Typed handlers must not run with an arbitrarily selected credential when
//! headers, query parameters, or cookies contain competing identities.

#![allow(clippy::unused_async)]

use fastapi_rust::core::DigestAuth;
use fastapi_rust::extract::{ApiKey, ApiKeyConfig, BasicAuth, BearerToken};
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[get("/basic")]
async fn basic(value: BasicAuth, State(calls): State<Arc<AtomicUsize>>) -> Json<String> {
    calls.fetch_add(1, Ordering::SeqCst);
    Json(value.username)
}

#[get("/bearer")]
async fn bearer(value: BearerToken, State(calls): State<Arc<AtomicUsize>>) -> Json<String> {
    calls.fetch_add(1, Ordering::SeqCst);
    Json(value.token().to_owned())
}

#[get("/oauth-password")]
async fn oauth_password(
    value: Option<OAuth2PasswordBearer>,
    State(calls): State<Arc<AtomicUsize>>,
) -> Json<bool> {
    calls.fetch_add(1, Ordering::SeqCst);
    Json(value.is_some())
}

#[get("/oauth-code")]
async fn oauth_code(
    value: Option<OAuth2AuthorizationCodeBearer>,
    State(calls): State<Arc<AtomicUsize>>,
) -> Json<bool> {
    calls.fetch_add(1, Ordering::SeqCst);
    Json(value.is_some())
}

#[get("/openid")]
async fn openid(value: Option<OpenIdConnect>, State(calls): State<Arc<AtomicUsize>>) -> Json<bool> {
    calls.fetch_add(1, Ordering::SeqCst);
    Json(value.is_some())
}

#[get("/digest")]
async fn digest(value: Option<DigestAuth>, State(calls): State<Arc<AtomicUsize>>) -> Json<bool> {
    calls.fetch_add(1, Ordering::SeqCst);
    Json(value.is_some())
}

#[get("/alternatives")]
async fn alternatives(
    basic: Option<BasicAuth>,
    bearer: Option<BearerToken>,
    State(calls): State<Arc<AtomicUsize>>,
) -> Json<(bool, bool)> {
    calls.fetch_add(1, Ordering::SeqCst);
    Json((basic.is_some(), bearer.is_some()))
}

#[get("/key")]
async fn key(value: Option<ApiKey>, State(calls): State<Arc<AtomicUsize>>) -> Json<Option<String>> {
    calls.fetch_add(1, Ordering::SeqCst);
    Json(value.map(|key| key.key))
}

fn client(calls: &Arc<AtomicUsize>) -> TestClient<App> {
    TestClient::new(
        App::builder()
            .state(Arc::clone(calls))
            .route_entry(basic_route())
            .route_entry(bearer_route())
            .route_entry(oauth_password_route())
            .route_entry(oauth_code_route())
            .route_entry(openid_route())
            .route_entry(digest_route())
            .route_entry(alternatives_route())
            .build(),
    )
}

#[test]
fn typed_auth_rejects_repeated_fields_before_entering_any_handler() {
    let calls = Arc::new(AtomicUsize::new(0));
    let client = client(&calls);
    for path in [
        "/basic",
        "/bearer",
        "/oauth-password",
        "/oauth-code",
        "/openid",
        "/digest",
        "/alternatives",
    ] {
        for (first, second) in [
            ("Bearer access-token", "Basic dXNlcjpwYXNz"),
            ("Basic dXNlcjpwYXNz", "Bearer access-token"),
            ("Bearer access-token", "Bearer access-token"),
            ("", "Basic dXNlcjpwYXNz"),
        ] {
            let response = client
                .get(path)
                .header("Authorization", first)
                .header("aUtHoRiZaTiOn", second)
                .send();
            assert_eq!(response.status_code(), 400, "{path}");
            assert_eq!(response.header_str("www-authenticate"), None);
            assert_eq!(
                response.json::<serde_json::Value>().unwrap()["detail"],
                "Multiple Authorization headers are not allowed"
            );
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn typed_auth_rejects_trailing_data_and_combined_single_field_credentials() {
    let calls = Arc::new(AtomicUsize::new(0));
    let client = client(&calls);
    for path in ["/bearer", "/oauth-password", "/oauth-code", "/alternatives"] {
        for value in [
            "Bearer access-token trailing",
            "Bearer access-token, Basic dXNlcjpwYXNz",
            "Bearer token=extra",
        ] {
            let response = client.get(path).header("authorization", value).send();
            assert_eq!(response.status_code(), 401, "{path}");
            assert_eq!(response.header_str("www-authenticate"), Some("Bearer"));
        }
    }
    for path in ["/basic", "/alternatives"] {
        for value in [
            "Basic dXNlcjpwYXNz ignored",
            "Basic dXNlcjpwYXNzA",
            "Basic dXNlcjo==",
            "Basic On==",
            "Basic dXNlcjoAcGFzcw==",
        ] {
            let response = client.get(path).header("authorization", value).send();
            assert_eq!(response.status_code(), 401);
            assert_eq!(
                response.header_str("www-authenticate"),
                Some("Basic realm=\"api\"")
            );
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn valid_single_credentials_and_missing_optional_alternatives_still_run() {
    let calls = Arc::new(AtomicUsize::new(0));
    let client = client(&calls);
    for (header, expected) in [
        (None, (false, false)),
        (Some("Basic dXNlcjpwYXNz"), (true, false)),
        (Some("bEaReR   AZaz09-._~+/=="), (false, true)),
    ] {
        let request = client.get("/alternatives");
        let response = match header {
            Some(header) => request.header("authorization", header).send(),
            None => request.send(),
        };
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.json::<(bool, bool)>().unwrap(), expected);
    }
    let digest = client
        .get("/digest")
        .header(
            "authorization",
            r#"Digest username="user", nonce="nonce", uri="/digest", response="00000000000000000000000000000000""#,
        )
        .send();
    assert_eq!(digest.status_code(), 200);
    assert!(digest.json::<bool>().unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[test]
fn typed_optional_api_keys_reject_duplicate_values_in_the_configured_source() {
    let calls = Arc::new(AtomicUsize::new(0));
    for (config, target, headers) in [
        (
            ApiKeyConfig::header("X-API-Key"),
            "/key",
            vec![("X-API-Key", "secret"), ("x-api-key", "different")],
        ),
        (
            ApiKeyConfig::header("Authorization"),
            "/key",
            vec![("Authorization", "secret"), ("authorization", "secret")],
        ),
        (
            ApiKeyConfig::query("api_key"),
            "/key?api_key=secret&%61pi_key=different",
            vec![],
        ),
        (
            ApiKeyConfig::cookie("session"),
            "/key",
            vec![("cookie", "session=secret; session=different")],
        ),
        (
            ApiKeyConfig::cookie("session"),
            "/key",
            vec![
                ("cookie", "session=secret"),
                ("cookie", "session=different"),
            ],
        ),
    ] {
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&calls))
                .state(config)
                .route_entry(key_route())
                .build(),
        );
        let mut request = client.get(target);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.send();
        assert_eq!(response.status_code(), 400);
        assert_eq!(response.header_str("www-authenticate"), None);
        assert_eq!(
            response.json::<serde_json::Value>().unwrap()["detail"],
            "Multiple API key values are not allowed"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
