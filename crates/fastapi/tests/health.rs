//! Public health probes through real application dispatch and generated routes.

#![allow(clippy::unused_async)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[get("/typed", response(503, HealthReport))]
async fn typed_health(
    ctx: &RequestContext,
    State(registry): State<Arc<HealthCheckRegistry>>,
    response: ResponseContext,
) -> Result<HealthReport, HealthCheckError> {
    response.set_status(StatusCode::ACCEPTED);
    registry.check_all(ctx).await
}

#[test]
fn liveness_is_independent_from_readiness_and_probes_recover_on_next_request() {
    for critical in [false, true] {
        let failing = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut registry = HealthCheckRegistry::new();
        let observed_failure = Arc::clone(&failing);
        let observed_calls = Arc::clone(&calls);
        registry.add("database", critical, move || {
            observed_calls.fetch_add(1, Ordering::SeqCst);
            let result = if observed_failure.load(Ordering::SeqCst) {
                Err("database unavailable".to_owned())
            } else {
                Ok(())
            };
            std::future::ready(result)
        });
        let client = TestClient::new(
            App::builder()
                .get("/health", basic_health_handler())
                .get("/healthz", liveness_handler())
                .get("/ready", readiness_handler(Arc::new(registry)))
                .build(),
        );
        for path in ["/health", "/healthz"] {
            let response = client.get(path).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.json::<Value>().unwrap(),
                json!({"status": "healthy"})
            );
            assert_eq!(
                response.header_str("cache-control"),
                Some("no-cache, no-store")
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let response = client.get("/ready").send();
        assert_eq!(
            response.status(),
            if critical {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        );
        let report = response.json::<Value>().unwrap();
        assert_eq!(
            report["status"],
            if critical { "unhealthy" } else { "degraded" }
        );
        assert_eq!(report["checks"][0]["passed"], false);
        assert_eq!(report["checks"][0]["critical"], critical);
        assert_eq!(
            response.header_str("content-type"),
            Some("application/json")
        );
        assert_eq!(
            response.header_str("cache-control"),
            Some("no-cache, no-store")
        );
        failing.store(false, Ordering::SeqCst);
        let recovered = client.get("/ready").send();
        assert_eq!(recovered.status(), StatusCode::OK);
        let report = recovered.json::<Value>().unwrap();
        assert_eq!(report["status"], "healthy");
        assert_eq!(report["checks"][0]["passed"], true);
        assert!(report["checks"][0].get("error").is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let head = client.head("/healthz").send();
        assert_eq!(head.status(), StatusCode::OK);
        assert!(head.bytes().is_empty());
    }
}

#[test]
fn typed_health_reports_preserve_probe_status_and_publish_their_wire_schema() {
    let failing = Arc::new(AtomicBool::new(true));
    let observed = Arc::clone(&failing);
    let mut registry = HealthCheckRegistry::new();
    registry.add("db\"\\\n\0☃", true, move || {
        std::future::ready(if observed.load(Ordering::SeqCst) {
            Err("invalid\u{001f}\r\n\"response".to_owned())
        } else {
            Ok(())
        })
    });
    let app = App::builder()
        .state(Arc::new(registry))
        .openapi(fastapi_rust::OpenApiConfig::new())
        .route_entry(typed_health_route())
        .build();
    let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    let operation = &spec["paths"]["/typed"]["get"];
    let schema = &operation["responses"]["200"]["content"]["application/json"]["schema"];
    assert_eq!(
        schema["properties"]["status"]["enum"],
        json!(["healthy", "degraded", "unhealthy"])
    );
    assert_eq!(schema["properties"]["checks"]["type"], "array");
    assert_eq!(
        schema["properties"]["checks"]["items"]["properties"]["error"]["type"],
        "string"
    );
    let unhealthy = &operation["responses"]["503"]["content"]["application/json"]["schema"];
    assert_eq!(unhealthy["$ref"], "#/components/schemas/HealthReport");
    assert_eq!(
        spec["components"]["schemas"]["HealthReport"]["properties"],
        schema["properties"]
    );

    let client = TestClient::new(app);
    let response = client.get("/typed").send();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let report = response.json::<Value>().unwrap();
    assert_eq!(report["checks"][0]["name"], "db\"\\\n\0☃");
    assert_eq!(
        report["checks"][0]["error"],
        "invalid\u{001f}\r\n\"response"
    );
    failing.store(false, Ordering::SeqCst);
    assert_eq!(client.get("/typed").send().status(), StatusCode::OK);
}

#[test]
fn context_aware_checks_share_the_actual_request_and_cannot_hide_cancellation() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let mut registry = HealthCheckRegistry::new();
    registry.add_with_context("request", true, move |ctx| {
        observed.fetch_add(1, Ordering::SeqCst);
        async move {
            assert!(ctx.request_id() > 0);
            ctx.cx().set_cancel_requested(true);
            Ok(())
        }
    });
    let later = Arc::new(AtomicUsize::new(0));
    let later_observed = Arc::clone(&later);
    registry.add("never", true, move || {
        later_observed.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(()))
    });
    let client = TestClient::new(
        App::builder()
            .get("/ready", readiness_handler(Arc::new(registry)))
            .build(),
    );
    let response = client.get("/ready").send();
    assert_eq!(response.status(), StatusCode::CLIENT_CLOSED_REQUEST);
    assert_eq!(
        response.json::<Value>().unwrap()["detail"],
        "health check request cancelled"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(later.load(Ordering::SeqCst), 0);
}

#[test]
fn timerless_public_probe_fails_closed_instead_of_hanging_or_reporting_healthy() {
    let mut registry = HealthCheckRegistry::new();
    registry.add("pending", false, std::future::pending::<Result<(), String>>);
    let client = TestClient::new(
        App::builder()
            .state(Arc::new(registry))
            .route_entry(typed_health_route())
            .build(),
    );
    // TestClient intentionally supplies no timer driver. Ready checks work;
    // a pending bounded check must report that missing authority promptly.
    let response = client.get("/typed").send();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.json::<Value>().unwrap()["detail"],
        "health check requires an authorized runtime timer"
    );
    assert_eq!(
        response.header_str("cache-control"),
        Some("no-cache, no-store")
    );
}
