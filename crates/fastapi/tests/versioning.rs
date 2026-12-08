//! Version policy through generated routes, middleware, and mounted apps.

#![allow(clippy::unused_async)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::{TestClient, TestResponse};
use serde_json::{Value, json};

#[get("/version")]
async fn selected_version(
    version: ApiVersion,
    request: &Request,
    response: ResponseContext,
) -> Json<Value> {
    response.set_header("Vary", b"Origin".to_vec());
    Json(json!({
        "version": version.0,
        "path": request.path(),
        "root": request.root_path(),
        "raw": request.raw_target(),
    }))
}

#[get("/optional")]
async fn optional_version(version: Option<ApiVersion>) -> Json<Option<u32>> {
    Json(version.map(|version| version.0))
}

#[get("/v1/items/{id}")]
async fn prefixed_version(
    version: ApiVersion,
    Path(id): Path<String>,
    request: &Request,
) -> Json<Value> {
    Json(json!({
        "version": version.0,
        "id": id,
        "path": request.path(),
        "root": request.root_path(),
        "raw": request.raw_target(),
    }))
}

fn policy(strategy: VersionStrategy) -> VersionConfig {
    VersionConfig::new()
        .strategy(strategy)
        .current(2)
        .supported(&[1, 2])
        .deprecated(&[1])
        .version_header("X-Service-Version")
        .accept_media_type_prefix("application/vnd.inventory")
}

fn client(strategy: VersionStrategy) -> TestClient<App> {
    TestClient::new(
        App::builder()
            .middleware(VersionMiddleware::new(policy(strategy)).unwrap())
            .route_entry(selected_version_route())
            .route_entry(optional_version_route())
            .get("/star", |_, _| {
                std::future::ready(Response::ok().header("Vary", b"*".to_vec()))
            })
            .get("/already-varies", |_, _| {
                std::future::ready(
                    Response::ok().header("Vary", b"Origin, x-service-version".to_vec()),
                )
            })
            .build(),
    )
}

fn vary_fields(response: &TestResponse) -> Vec<String> {
    response
        .headers()
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("vary"))
        .flat_map(|(_, value)| {
            std::str::from_utf8(value)
                .unwrap()
                .split(',')
                .map(|field| field.trim().to_ascii_lowercase())
        })
        .collect()
}

#[test]
fn header_policy_selects_defaults_and_deprecated_versions_with_cache_metadata() {
    let client = client(VersionStrategy::Header);
    let default = client.get("/version").send();
    assert_eq!(default.status(), StatusCode::OK);
    assert_eq!(default.json::<Value>().unwrap()["version"], 2);
    assert_eq!(default.header_str("x-api-version"), Some("2"));
    assert_eq!(default.header_str("x-api-deprecation"), None);
    assert_eq!(vary_fields(&default), ["origin", "x-service-version"]);

    let legacy = client
        .get("/version?name=%2F")
        .header("x-service-version", " \tV1\t ")
        .send();
    assert_eq!(legacy.status(), StatusCode::OK);
    let body = legacy.json::<Value>().unwrap();
    assert_eq!(body["version"], 1);
    assert_eq!(body["raw"], "/version?name=%2F");
    assert_eq!(legacy.header_str("x-api-version"), Some("1"));
    assert!(
        legacy
            .header_str("x-api-deprecation")
            .unwrap()
            .contains("v2")
    );
    assert_eq!(legacy.header_str("deprecation"), None);
    assert_eq!(vary_fields(&legacy), ["origin", "x-service-version"]);

    assert_eq!(vary_fields(&client.get("/star").send()), ["*"]);
    assert_eq!(
        vary_fields(&client.get("/already-varies").send()),
        ["origin", "x-service-version"]
    );
    let missing = client.get("/not-a-route").send();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(vary_fields(&missing), ["x-service-version"]);
    assert_eq!(missing.header_str("x-api-version"), Some("2"));
}

#[test]
fn malformed_and_unsupported_headers_do_not_become_optional_or_current_versions() {
    let client = client(VersionStrategy::Header);
    for path in ["/version", "/optional"] {
        for value in ["", "+1", "v-1", "1, 2", "v1x", "4294967296", "\u{a0}1"] {
            let response = client.get(path).header("x-service-version", value).send();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{value:?}");
            assert_eq!(response.header_str("x-api-version"), None);
            assert_eq!(vary_fields(&response), ["x-service-version"]);
        }
        for second in ["1", "2"] {
            let response = client
                .get(path)
                .header("x-service-version", "1")
                .header("X-Service-Version", second)
                .send();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(vary_fields(&response), ["x-service-version"]);
        }
        let unsupported = client.get(path).header("x-service-version", "99").send();
        assert_eq!(unsupported.status(), StatusCode::NOT_ACCEPTABLE);
        assert_eq!(unsupported.header_str("x-api-version"), None);
        assert_eq!(
            unsupported.header_str("x-api-supported-versions"),
            Some("1, 2")
        );
        assert_eq!(vary_fields(&unsupported), ["x-service-version"]);
    }
    let optional_default = client.get("/optional").send();
    assert_eq!(optional_default.json::<Value>().unwrap(), 2);
}

#[test]
fn accept_policy_negotiates_supported_vendor_json_and_repeated_fields() {
    let client = client(VersionStrategy::AcceptHeader);
    for (accept, version) in [
        ("*/*", 2),
        ("application/*", 2),
        ("application/vnd.inventory.v1+json", 1),
        (
            "application/vnd.inventory.v1+json;q=0.9, application/vnd.inventory.v2+json;q=0.5",
            1,
        ),
        (
            "application/vnd.inventory.v1+json;q=0.9, application/vnd.inventory.v2+json;q=0.9",
            2,
        ),
        ("application/vnd.inventory.v2+json;q=0, */*", 1),
        ("application/vnd.inventory.v1+json;q=0, */*", 2),
        ("APPLICATION/VND.INVENTORY.V1+JSON; charset=\"utf-8\"", 1),
        (
            "application/vnd.inventory.v1+json;q=0, application/vnd.inventory.v1+json;charset=utf-8;q=1",
            1,
        ),
        (
            "text/plain; note=\"not.a.v99,still;a.parameter\", application/vnd.inventory.v1+json",
            1,
        ),
    ] {
        let response = client.get("/version").header("Accept", accept).send();
        assert_eq!(response.status(), StatusCode::OK, "{accept}");
        assert_eq!(response.json::<Value>().unwrap()["version"], version);
        assert_eq!(
            response.header_str("content-type"),
            Some(format!("application/vnd.inventory.v{version}+json").as_str())
        );
        assert_eq!(vary_fields(&response), ["origin", "accept"]);
    }

    let repeated = client
        .get("/version")
        .header("Accept", "application/vnd.inventory.v1+json;q=0.9")
        .header("accept", "application/vnd.inventory.v2+json;q=0.1")
        .send();
    assert_eq!(repeated.status(), StatusCode::OK);
    assert_eq!(repeated.json::<Value>().unwrap()["version"], 1);
    let default = client.get("/version").send();
    assert_eq!(default.json::<Value>().unwrap()["version"], 2);
    assert_eq!(vary_fields(&default), ["origin", "accept"]);
    assert_eq!(
        default.header_str("content-type"),
        Some("application/vnd.inventory.v2+json")
    );
}

#[test]
fn accept_refusals_and_invalid_weights_preserve_vary_without_fallback() {
    let client = client(VersionStrategy::AcceptHeader);
    for accept in [
        "application/vnd.inventory.v99+json, */*",
        "application/vnd.other.v1+json",
        "application/json; note=\"application/vnd.inventory.v1+json\"",
        "application/vnd.inventory.v1+json;q=0",
        "application/vnd.inventory.v1+json;q=0, application/vnd.inventory.v2+json;q=0, */*",
        "application/vnd.inventory.v1+json;q=1, application/vnd.inventory.v1+json;q=0, */*",
        "application/vnd.inventory.v1+json;q=1, application/vnd.inventory.v1+json;charset=utf-8;q=0, */*",
        "application/*;q=0, */*",
        "application/vnd.inventory.v1+json; charset=iso-8859-1",
    ] {
        let response = client.get("/optional").header("accept", accept).send();
        assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE, "{accept}");
        assert_eq!(response.header_str("x-api-version"), None);
        assert_eq!(vary_fields(&response), ["accept"]);
    }
    for accept in [
        "",
        "application/vnd.inventory.v1+json;q=NaN",
        "application/vnd.inventory.v1+json;q=1.001",
        "application/vnd.inventory.v1+json;q=0.0001",
        "application/vnd.inventory.v1+json;q=.9",
        "application/vnd.inventory.v1+json;q=\"1\"",
        "application/vnd.inventory.v1+json;q=0;q=1",
        "application/vnd.inventory.v1+json; note=\"unterminated",
        "application/vnd.inventory.v4294967296+json",
        "application/vnd.inventory.v1x+json",
        "application/vnd.inventory.v01+json",
    ] {
        let response = client.get("/version").header("accept", accept).send();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{accept}");
        assert_eq!(vary_fields(&response), ["accept"]);
    }
}

#[test]
fn mounted_policies_preserve_identity_and_inner_metadata_and_reject_before_routing() {
    let child = App::builder()
        .middleware(VersionMiddleware::new(policy(VersionStrategy::UrlPrefix)).unwrap())
        .route_entry(prefixed_version_route())
        .build();
    let client = TestClient::new(
        App::builder()
            .config(AppConfig::new().root_path("/proxy"))
            .middleware(VersionMiddleware::new(policy(VersionStrategy::Header)).unwrap())
            .mount("/api", child)
            .build(),
    );
    let response = client.get("/api/v1/items/it%65m?q=%2F").send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().unwrap(),
        json!({
            "version": 1,
            "id": "item",
            "path": "/v1/items/item",
            "root": "/proxy/api",
            "raw": "/api/v1/items/it%65m?q=%2F",
        })
    );
    assert_eq!(response.header_str("x-api-version"), Some("1"));
    assert!(response.header_str("x-api-deprecation").is_some());
    assert_eq!(vary_fields(&response), ["x-service-version"]);

    for (path, status) in [
        ("/api/v99/items/item", StatusCode::NOT_ACCEPTABLE),
        ("/api/v1x/items/item", StatusCode::BAD_REQUEST),
        ("/api/v+1/items/item", StatusCode::BAD_REQUEST),
        ("/api/v4294967296/items/item", StatusCode::BAD_REQUEST),
    ] {
        let rejected = client.get(path).send();
        assert_eq!(rejected.status(), status);
        assert_eq!(rejected.header_str("x-api-version"), None);
        assert_eq!(rejected.header_str("x-api-deprecation"), None);
        assert_eq!(vary_fields(&rejected), ["x-service-version"]);
    }
}

#[test]
fn typed_exception_handlers_work_for_middleware_and_unconfigured_extractors() {
    let client = TestClient::new(
        App::builder()
            .middleware(VersionMiddleware::new(policy(VersionStrategy::Header)).unwrap())
            .exception_handler::<VersionError, _>(|_, error| {
                Response::with_status(error.status())
                    .header("Vary", b"Origin".to_vec())
                    .body_text(format!("custom version error: {error}"))
            })
            .route_entry(selected_version_route())
            .build(),
    );
    let response = client
        .get("/version")
        .header("x-service-version", "99")
        .send();
    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
    assert!(response.text().contains("custom version error"));
    assert_eq!(vary_fields(&response), ["origin", "x-service-version"]);

    let unconfigured = TestClient::new(
        App::builder()
            .exception_handler::<VersionError, _>(|_, error| {
                assert_eq!(error, VersionError::NotConfigured);
                Response::with_status(StatusCode::INTERNAL_SERVER_ERROR).body_text("missing policy")
            })
            .route_entry(selected_version_route())
            .route_entry(optional_version_route())
            .build(),
    );
    for path in ["/version", "/optional"] {
        let response = unconfigured.get(path).send();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response.text(), "missing policy");
    }
}
