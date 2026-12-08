//! Health check endpoint helpers for operations.
//!
//! Provides standard health check patterns:
//! - Basic health: returns `{"status":"healthy"}` on `GET /health`
//! - Detailed health with named checks, critical flags, and per-check latency
//! - Kubernetes-style liveness (`/healthz`) and readiness (`/ready`) probes
//!
//! # Example
//!
//! ```
//! use fastapi_core::health::HealthCheckRegistry;
//!
//! let mut registry = HealthCheckRegistry::new();
//! registry.add("database", true, || async {
//!     // Check database connection
//!     Ok(())
//! });
//! registry.add("cache", false, || async {
//!     // Check cache connection (non-critical)
//!     Ok(())
//! });
//!
//! assert_eq!(registry.len(), 2);
//! // In a handler: registry.check_all(ctx).await?
//! ```

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use asupersync::time::{SleepError, sleep_until_cx};
use asupersync::types::Time;
use fastapi_openapi::{JsonSchema, Schema};
use serde::Serialize;

use crate::context::RequestContext;
use crate::request::Request;
use crate::response::{IntoResponse, Response, ResponseBody, StatusCode};

/// Default maximum duration of each individual health check.
pub const DEFAULT_HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(1);

/// Overall health status of the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    /// All checks pass.
    Healthy,
    /// At least one non-critical check failed, but all critical checks pass.
    Degraded,
    /// At least one critical check failed.
    Unhealthy,
}

impl HealthStatus {
    /// Returns the string representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Unhealthy => "unhealthy",
        }
    }

    /// Returns the HTTP status code for this health status.
    #[must_use]
    pub fn status_code(self) -> StatusCode {
        match self {
            Self::Healthy | Self::Degraded => StatusCode::OK,
            Self::Unhealthy => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

impl std::fmt::Display for HealthStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of a single named health check.
#[derive(Debug, Clone, Serialize)]
pub struct HealthCheckResult {
    /// Name of the check.
    pub name: String,
    /// Whether the check passed.
    pub passed: bool,
    /// Whether this is a critical check.
    pub critical: bool,
    /// Time the check took.
    pub latency_ms: u64,
    /// Error message if the check failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Aggregate result of all health checks.
///
/// Returning this value from a handler preserves its computed HTTP status:
/// healthy/degraded reports use 200, unhealthy reports use 503. Route defaults
/// and injected response status cannot turn a failing readiness probe into 200.
#[derive(Debug, Clone, Serialize)]
pub struct HealthReport {
    /// Overall status.
    pub status: HealthStatus,
    /// Individual check results.
    pub checks: Vec<HealthCheckResult>,
    /// Total time for all checks.
    pub total_latency_ms: u64,
}

impl HealthReport {
    /// Serialize the complete report, including arbitrary check names and errors.
    pub fn to_json(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }
}

impl JsonSchema for HealthStatus {
    fn schema() -> Schema {
        Schema::string_enum(vec![
            "healthy".into(),
            "degraded".into(),
            "unhealthy".into(),
        ])
    }
}

impl JsonSchema for HealthCheckResult {
    fn schema() -> Schema {
        Schema::object(
            HashMap::from([
                ("name".into(), String::schema()),
                ("passed".into(), bool::schema()),
                ("critical".into(), bool::schema()),
                ("latency_ms".into(), u64::schema()),
                ("error".into(), String::schema()),
            ]),
            vec![
                "name".into(),
                "passed".into(),
                "critical".into(),
                "latency_ms".into(),
            ],
        )
    }
}

impl JsonSchema for HealthReport {
    fn schema() -> Schema {
        Schema::object(
            HashMap::from([
                ("status".into(), HealthStatus::schema()),
                ("checks".into(), Schema::array(HealthCheckResult::schema())),
                ("total_latency_ms".into(), u64::schema()),
            ]),
            vec!["status".into(), "checks".into(), "total_latency_ms".into()],
        )
    }

    fn schema_name() -> Option<&'static str> {
        Some("HealthReport")
    }
}

impl IntoResponse for HealthReport {
    fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
        Some((
            StatusCode::OK,
            fastapi_openapi::Response {
                description: "Healthy or degraded service".into(),
                content: HashMap::from([(
                    "application/json".into(),
                    fastapi_openapi::MediaType {
                        schema: Some(Self::schema()),
                        example: None,
                    },
                )]),
            },
        ))
    }

    fn into_response(self) -> Response {
        match self.to_json() {
            Ok(body) => Response::with_status(self.status.status_code())
                .header("content-type", b"application/json".to_vec())
                .header("cache-control", b"no-cache, no-store".to_vec())
                .body(ResponseBody::Bytes(body)),
            Err(_) => crate::HttpError::internal().into_response(),
        }
    }
}

/// A probe stopped before it could produce a complete health report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthCheckError {
    /// The owning request was cancelled.
    Cancelled,
    /// The server request deadline or owning runtime budget expired.
    DeadlineExceeded,
    /// A pending bounded check has no authorized runtime timer.
    TimerUnavailable,
}

impl std::fmt::Display for HealthCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "health check request cancelled",
            Self::DeadlineExceeded => "health check request deadline exceeded",
            Self::TimerUnavailable => "health check requires an authorized runtime timer",
        })
    }
}

impl std::error::Error for HealthCheckError {}

impl IntoResponse for HealthCheckError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Cancelled => StatusCode::CLIENT_CLOSED_REQUEST,
            Self::DeadlineExceeded => StatusCode::GATEWAY_TIMEOUT,
            Self::TimerUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        };
        crate::HttpError::new(status)
            .with_detail(self.to_string())
            .into_response()
            .header("cache-control", b"no-cache, no-store".to_vec())
    }
}

/// A boxed future for health check functions.
type CheckFn = Arc<
    dyn Fn(RequestContext) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// A single health check entry.
struct HealthCheckEntry {
    name: String,
    critical: bool,
    check_fn: CheckFn,
}

/// Registry of health checks.
///
/// Collects named health checks that can be evaluated together to produce
/// a [`HealthReport`].
///
/// # Example
///
/// ```
/// use fastapi_core::HealthCheckRegistry;
///
/// let mut registry = HealthCheckRegistry::new();
///
/// // Critical check — failure makes the app "unhealthy"
/// registry.add("database", true, || async {
///     // db.ping().await?;
///     Ok(())
/// });
///
/// // Non-critical check — failure makes the app "degraded"
/// registry.add("cache", false, || async {
///     // cache.ping().await?;
///     Ok(())
/// });
/// ```
pub struct HealthCheckRegistry {
    checks: Vec<HealthCheckEntry>,
    check_timeout: Duration,
}

impl HealthCheckRegistry {
    /// Create a new empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            checks: Vec::new(),
            check_timeout: DEFAULT_HEALTH_CHECK_TIMEOUT,
        }
    }

    /// Set the maximum duration of each check, starting when it is invoked.
    ///
    /// An earlier request or runtime deadline always wins. Zero disables only
    /// this per-check limit; request cancellation and deadlines remain active.
    /// Checks run inline and must yield cooperatively, like other async handlers.
    #[must_use]
    pub fn check_timeout(mut self, timeout: Duration) -> Self {
        self.check_timeout = timeout;
        self
    }

    /// Add a named health check.
    ///
    /// # Parameters
    ///
    /// - `name`: Identifier for the check (e.g., "database", "cache").
    /// - `critical`: If `true`, failure of this check makes the overall status `Unhealthy`.
    ///   If `false`, failure makes it `Degraded` (unless another critical check fails).
    /// - `check_fn`: Async function that returns `Ok(())` on success or `Err(message)` on failure.
    pub fn add<F, Fut>(&mut self, name: impl Into<String>, critical: bool, check_fn: F)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.add_with_context(name, critical, move |_ctx| check_fn());
    }

    /// Add a check that uses the owning request's context for dependency I/O.
    ///
    /// The owned context clone shares request cancellation, budget and state;
    /// no independent runtime or background task is created.
    pub fn add_with_context<F, Fut>(&mut self, name: impl Into<String>, critical: bool, check_fn: F)
    where
        F: Fn(RequestContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        let check_fn = Arc::new(move |ctx| {
            let fut = check_fn(ctx);
            Box::pin(fut) as Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        }) as CheckFn;

        self.checks.push(HealthCheckEntry {
            name: name.into(),
            critical,
            check_fn,
        });
    }

    /// Run all checks in registration order, bounded by the owning request.
    ///
    /// A per-check timeout is a failed dependency check. Cancellation and request
    /// deadline expiry are terminal: the active future is dropped, remaining
    /// checks are not invoked, and no partial healthy report is returned. A
    /// pending bounded check requires a timer in `ctx`; immediately ready checks
    /// do not. Dropping this future releases the active check and its timer.
    pub async fn check_all(&self, ctx: &RequestContext) -> Result<HealthReport, HealthCheckError> {
        health_checkpoint(ctx)?;
        let total_start = ctx.cx().now();
        let mut results = Vec::with_capacity(self.checks.len());
        let mut has_critical_failure = false;
        let mut has_non_critical_failure = false;

        for (index, entry) in self.checks.iter().enumerate() {
            if index != 0 && index.is_multiple_of(32) {
                asupersync::runtime::yield_now().await;
            }
            health_checkpoint(ctx)?;
            let start = ctx.cx().now();
            let outcome = self.run_check(ctx, entry).await?;
            let latency_ms = elapsed_ms(start, ctx.cx().now());

            let (passed, error) = match outcome {
                Ok(()) => (true, None),
                Err(msg) => {
                    if entry.critical {
                        has_critical_failure = true;
                    } else {
                        has_non_critical_failure = true;
                    }
                    (false, Some(msg))
                }
            };

            results.push(HealthCheckResult {
                name: entry.name.clone(),
                passed,
                critical: entry.critical,
                latency_ms,
                error,
            });
        }

        let status = if has_critical_failure {
            HealthStatus::Unhealthy
        } else if has_non_critical_failure {
            HealthStatus::Degraded
        } else {
            HealthStatus::Healthy
        };

        health_checkpoint(ctx)?;
        Ok(HealthReport {
            status,
            checks: results,
            total_latency_ms: elapsed_ms(total_start, ctx.cx().now()),
        })
    }

    async fn run_check(
        &self,
        ctx: &RequestContext,
        entry: &HealthCheckEntry,
    ) -> Result<Result<(), String>, HealthCheckError> {
        let check_deadline =
            (!self.check_timeout.is_zero()).then(|| ctx.cx().now() + self.check_timeout);
        let deadline = check_deadline
            .into_iter()
            .chain(ctx.deadline())
            .chain(ctx.budget().deadline)
            .min();
        let mut timer = deadline.map(|at| Box::pin(sleep_until_cx(ctx.cx(), at)));
        let mut cancelled = std::pin::pin!(ctx.cx().cancelled());
        let mut check = (entry.check_fn)(ctx.clone());

        std::future::poll_fn(|task| {
            health_checkpoint(ctx)?;
            if check_deadline.is_some_and(|at| ctx.cx().now() >= at) {
                return Poll::Ready(Ok(Err("health check timed out".into())));
            }
            let outcome = check.as_mut().poll(task);
            // A callback can cancel its owner or consume the deadline on its
            // final poll. Such a result must not escape as a healthy response.
            health_checkpoint(ctx)?;
            if check_deadline.is_some_and(|at| ctx.cx().now() >= at) {
                return Poll::Ready(Ok(Err("health check timed out".into())));
            }
            if let Poll::Ready(outcome) = outcome {
                return Poll::Ready(Ok(outcome));
            }
            if cancelled.as_mut().poll(task).is_ready() {
                return Poll::Ready(Err(HealthCheckError::Cancelled));
            }
            if let Some(timer) = &mut timer {
                match timer.as_mut().poll(task) {
                    Poll::Ready(Ok(())) => {
                        health_checkpoint(ctx)?;
                        return Poll::Ready(Ok(Err("health check timed out".into())));
                    }
                    Poll::Ready(Err(SleepError::Cancelled(_))) => {
                        health_checkpoint(ctx)?;
                        return Poll::Ready(Err(HealthCheckError::Cancelled));
                    }
                    Poll::Ready(Err(_)) => {
                        return Poll::Ready(Err(HealthCheckError::TimerUnavailable));
                    }
                    Poll::Pending => {}
                }
            }
            // Registering either wake source can race cancellation or a deadline.
            health_checkpoint(ctx)?;
            Poll::Pending
        })
        .await
    }

    /// Returns the number of registered checks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.checks.len()
    }

    /// Returns true if no checks are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.checks.is_empty()
    }
}

fn elapsed_ms(start: Time, end: Time) -> u64 {
    end.as_nanos().saturating_sub(start.as_nanos()) / 1_000_000
}

fn health_checkpoint(ctx: &RequestContext) -> Result<(), HealthCheckError> {
    if ctx.deadline_exceeded() || ctx.budget().is_past_deadline(ctx.cx().now()) {
        return Err(HealthCheckError::DeadlineExceeded);
    }
    if ctx.is_cancelled() {
        return Err(HealthCheckError::Cancelled);
    }
    ctx.checkpoint().map_err(|_| HealthCheckError::Cancelled)
}

impl Default for HealthCheckRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Create a basic health check handler that returns `{"status":"healthy"}`.
///
/// This is the simplest health check — always returns 200 OK. Useful as a
/// basic liveness probe when you just need to confirm the process is running.
pub fn basic_health_handler()
-> impl Fn(&RequestContext, &mut Request) -> std::future::Ready<Response> + Send + Sync + 'static {
    |_ctx: &RequestContext, _req: &mut Request| {
        let body = br#"{"status":"healthy"}"#.to_vec();
        std::future::ready(
            Response::with_status(StatusCode::OK)
                .header("Content-Type", b"application/json".to_vec())
                .header("Cache-Control", b"no-cache, no-store".to_vec())
                .body(ResponseBody::Bytes(body)),
        )
    }
}

/// Create a detailed health check handler from a registry.
///
/// Runs all registered checks and returns:
/// - 200 OK with `{"status":"healthy", ...}` when all checks pass
/// - 200 OK with `{"status":"degraded", ...}` when non-critical checks fail
/// - 503 Service Unavailable with `{"status":"unhealthy", ...}` when critical checks fail
pub fn detailed_health_handler(
    registry: Arc<HealthCheckRegistry>,
) -> impl Fn(&RequestContext, &mut Request) -> Pin<Box<dyn Future<Output = Response> + Send>>
+ Send
+ Sync
+ 'static {
    move |ctx: &RequestContext, _req: &mut Request| {
        let registry = Arc::clone(&registry);
        let ctx = ctx.clone();
        Box::pin(async move { registry.check_all(&ctx).await.into_response() })
    }
}

/// Create a Kubernetes liveness probe handler.
///
/// Returns 200 OK if the process is alive. This is equivalent to `basic_health_handler()`
/// but semantically represents a liveness check.
pub fn liveness_handler()
-> impl Fn(&RequestContext, &mut Request) -> std::future::Ready<Response> + Send + Sync + 'static {
    basic_health_handler()
}

/// Create a Kubernetes readiness probe handler from a registry.
///
/// Runs all checks and returns:
/// - 200 OK when the app is ready to serve traffic
/// - 503 Service Unavailable when critical checks fail
///
/// Kubernetes will stop routing traffic to pods that fail readiness checks.
pub fn readiness_handler(
    registry: Arc<HealthCheckRegistry>,
) -> impl Fn(&RequestContext, &mut Request) -> Pin<Box<dyn Future<Output = Response> + Send>>
+ Send
+ Sync
+ 'static {
    detailed_health_handler(registry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Method;
    use asupersync::runtime::{Runtime, RuntimeBuilder};
    use asupersync::time::{TimerDriverHandle, VirtualClock};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake, Waker};

    fn run_handler<F, Fut>(handler: F) -> Response
    where
        F: Fn(&RequestContext, &mut Request) -> Fut,
        Fut: Future<Output = Response>,
    {
        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/health");
        futures_executor::block_on(handler(&ctx, &mut req))
    }

    fn run_registry(registry: &HealthCheckRegistry) -> HealthReport {
        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        futures_executor::block_on(registry.check_all(&ctx)).unwrap()
    }

    #[test]
    fn health_status_as_str() {
        assert_eq!(HealthStatus::Healthy.as_str(), "healthy");
        assert_eq!(HealthStatus::Degraded.as_str(), "degraded");
        assert_eq!(HealthStatus::Unhealthy.as_str(), "unhealthy");
    }

    #[test]
    fn health_status_display() {
        assert_eq!(format!("{}", HealthStatus::Healthy), "healthy");
        assert_eq!(format!("{}", HealthStatus::Unhealthy), "unhealthy");
    }

    #[test]
    fn health_status_code() {
        assert_eq!(HealthStatus::Healthy.status_code(), StatusCode::OK);
        assert_eq!(HealthStatus::Degraded.status_code(), StatusCode::OK);
        assert_eq!(
            HealthStatus::Unhealthy.status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn empty_registry_is_healthy() {
        let registry = HealthCheckRegistry::new();
        assert!(registry.is_empty());
        let report = run_registry(&registry);
        assert_eq!(report.status, HealthStatus::Healthy);
        assert!(report.checks.is_empty());
    }

    #[test]
    fn all_checks_pass_is_healthy() {
        let mut registry = HealthCheckRegistry::new();
        registry.add("database", true, || async { Ok(()) });
        registry.add("cache", false, || async { Ok(()) });

        let report = run_registry(&registry);
        assert_eq!(report.status, HealthStatus::Healthy);
        assert_eq!(report.checks.len(), 2);
        assert!(report.checks[0].passed);
        assert!(report.checks[1].passed);
    }

    #[test]
    fn non_critical_failure_is_degraded() {
        let mut registry = HealthCheckRegistry::new();
        registry.add("database", true, || async { Ok(()) });
        registry.add("cache", false, || async {
            Err("Cache connection refused".to_string())
        });

        let report = run_registry(&registry);
        assert_eq!(report.status, HealthStatus::Degraded);
        assert!(report.checks[0].passed);
        assert!(!report.checks[1].passed);
        assert_eq!(
            report.checks[1].error.as_deref(),
            Some("Cache connection refused")
        );
    }

    #[test]
    fn critical_failure_is_unhealthy() {
        let mut registry = HealthCheckRegistry::new();
        registry.add("database", true, || async {
            Err("Connection timeout".to_string())
        });
        registry.add("cache", false, || async { Ok(()) });

        let report = run_registry(&registry);
        assert_eq!(report.status, HealthStatus::Unhealthy);
        assert!(!report.checks[0].passed);
        assert!(report.checks[0].critical);
        assert!(report.checks[1].passed);
    }

    #[test]
    fn latency_is_measured() {
        let mut registry = HealthCheckRegistry::new();
        registry.add("fast", true, || async { Ok(()) });

        let report = run_registry(&registry);
        // Latency should be >= 0 (can't be negative)
        assert!(report.checks[0].latency_ms < 1000);
        assert!(report.total_latency_ms < 1000);
    }

    #[test]
    fn report_to_json_healthy() {
        let report = HealthReport {
            status: HealthStatus::Healthy,
            checks: vec![HealthCheckResult {
                name: "database".to_string(),
                passed: true,
                critical: true,
                latency_ms: 5,
                error: None,
            }],
            total_latency_ms: 5,
        };

        let json = String::from_utf8(report.to_json().unwrap()).unwrap();
        assert!(json.contains("\"status\":\"healthy\""));
        assert!(json.contains("\"name\":\"database\""));
        assert!(json.contains("\"passed\":true"));
        assert!(json.contains("\"critical\":true"));
        assert!(json.contains("\"latency_ms\":5"));
    }

    #[test]
    fn report_to_json_unhealthy_with_error() {
        let report = HealthReport {
            status: HealthStatus::Unhealthy,
            checks: vec![HealthCheckResult {
                name: "database".to_string(),
                passed: false,
                critical: true,
                latency_ms: 3000,
                error: Some("Connection refused".to_string()),
            }],
            total_latency_ms: 3000,
        };

        let json = String::from_utf8(report.to_json().unwrap()).unwrap();
        assert!(json.contains("\"status\":\"unhealthy\""));
        assert!(json.contains("\"passed\":false"));
        assert!(json.contains("\"error\":\"Connection refused\""));
    }

    #[test]
    fn report_to_json_escapes_special_chars() {
        let report = HealthReport {
            status: HealthStatus::Unhealthy,
            checks: vec![HealthCheckResult {
                name: "test".to_string(),
                passed: false,
                critical: true,
                latency_ms: 0,
                error: Some("Error with \"quotes\" and \\backslash".to_string()),
            }],
            total_latency_ms: 0,
        };

        let json = String::from_utf8(report.to_json().unwrap()).unwrap();
        assert!(json.contains(r#"\"quotes\""#));
        assert!(json.contains(r"\\backslash"));
    }

    #[test]
    fn basic_health_handler_returns_200() {
        let handler = basic_health_handler();
        let resp = run_handler(handler);
        assert_eq!(resp.status(), StatusCode::OK);

        if let ResponseBody::Bytes(body) = resp.body_ref() {
            let body_str = std::str::from_utf8(body).unwrap();
            assert!(body_str.contains("\"status\":\"healthy\""));
        } else {
            panic!("expected Bytes body");
        }
    }

    #[test]
    fn detailed_health_handler_healthy() {
        let mut registry = HealthCheckRegistry::new();
        registry.add("db", true, || async { Ok(()) });
        let handler = detailed_health_handler(Arc::new(registry));

        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/health");
        let resp = futures_executor::block_on(handler(&ctx, &mut req));
        assert_eq!(resp.status(), StatusCode::OK);

        if let ResponseBody::Bytes(body) = resp.body_ref() {
            let body_str = std::str::from_utf8(body).unwrap();
            assert!(body_str.contains("\"status\":\"healthy\""));
            assert!(body_str.contains("\"name\":\"db\""));
        } else {
            panic!("expected Bytes body");
        }
    }

    #[test]
    fn detailed_health_handler_unhealthy_returns_503() {
        let mut registry = HealthCheckRegistry::new();
        registry.add("db", true, || async { Err("down".to_string()) });
        let handler = detailed_health_handler(Arc::new(registry));

        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/health");
        let resp = futures_executor::block_on(handler(&ctx, &mut req));
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        if let ResponseBody::Bytes(body) = resp.body_ref() {
            let body_str = std::str::from_utf8(body).unwrap();
            assert!(body_str.contains("\"status\":\"unhealthy\""));
        } else {
            panic!("expected Bytes body");
        }
    }

    #[test]
    fn detailed_health_handler_has_cache_headers() {
        let registry = HealthCheckRegistry::new();
        let handler = detailed_health_handler(Arc::new(registry));

        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/health");
        let resp = futures_executor::block_on(handler(&ctx, &mut req));

        let has_no_cache = resp
            .headers()
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("cache-control") && v == b"no-cache, no-store");
        assert!(
            has_no_cache,
            "should have Cache-Control: no-cache, no-store"
        );
    }

    #[test]
    fn registry_len_and_is_empty() {
        let mut registry = HealthCheckRegistry::new();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);

        registry.add("db", true, || async { Ok(()) });
        assert!(!registry.is_empty());
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn liveness_handler_returns_200() {
        let handler = liveness_handler();
        let resp = run_handler(handler);
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn readiness_handler_healthy_returns_200() {
        let mut registry = HealthCheckRegistry::new();
        registry.add("db", true, || async { Ok(()) });
        let handler = readiness_handler(Arc::new(registry));

        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/ready");
        let resp = futures_executor::block_on(handler(&ctx, &mut req));
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn readiness_handler_unhealthy_returns_503() {
        let mut registry = HealthCheckRegistry::new();
        registry.add("db", true, || async { Err("down".to_string()) });
        let handler = readiness_handler(Arc::new(registry));

        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/ready");
        let resp = futures_executor::block_on(handler(&ctx, &mut req));
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn multiple_checks_mixed_results() {
        let mut registry = HealthCheckRegistry::new();
        registry.add("database", true, || async { Ok(()) });
        registry.add("cache", false, || async {
            Err("Cache timeout".to_string())
        });
        registry.add("search", false, || async { Ok(()) });

        let report = run_registry(&registry);
        assert_eq!(report.status, HealthStatus::Degraded);
        assert_eq!(report.checks.len(), 3);

        // Database passed
        assert!(report.checks[0].passed);
        assert!(report.checks[0].critical);

        // Cache failed (non-critical)
        assert!(!report.checks[1].passed);
        assert!(!report.checks[1].critical);
        assert!(report.checks[1].error.is_some());

        // Search passed
        assert!(report.checks[2].passed);
    }

    struct NativeClock {
        clock: Arc<VirtualClock>,
        timers: TimerDriverHandle,
        runtime: Runtime,
    }

    impl NativeClock {
        fn new() -> Self {
            let clock = Arc::new(VirtualClock::starting_at(Time::from_secs(10)));
            let timers = TimerDriverHandle::with_virtual_clock(Arc::clone(&clock));
            let runtime = RuntimeBuilder::current_thread()
                .with_timer_driver(timers.clone())
                .build()
                .unwrap();
            Self {
                clock,
                timers,
                runtime,
            }
        }

        fn context(&self, budget: asupersync::Budget) -> RequestContext {
            RequestContext::new(self.runtime.request_cx_with_budget(budget), 7)
        }

        fn advance(&self, duration: Duration) {
            self.clock.advance_to(self.timers.now() + duration);
            let _ = self.timers.process_timers();
        }
    }

    #[derive(Default)]
    struct ProbeState {
        starts: AtomicUsize,
        polls: AtomicUsize,
        drops: AtomicUsize,
    }

    struct PendingProbe(Arc<ProbeState>);

    impl Future for PendingProbe {
        type Output = Result<(), String>;

        fn poll(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<Self::Output> {
            self.0.polls.fetch_add(1, Ordering::SeqCst);
            Poll::Pending
        }
    }

    impl Drop for PendingProbe {
        fn drop(&mut self) {
            self.0.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn add_pending(registry: &mut HealthCheckRegistry, critical: bool) -> Arc<ProbeState> {
        let state = Arc::new(ProbeState::default());
        let observed = Arc::clone(&state);
        registry.add("waiting", critical, move || {
            observed.starts.fetch_add(1, Ordering::SeqCst);
            PendingProbe(Arc::clone(&observed))
        });
        state
    }

    fn add_success(registry: &mut HealthCheckRegistry) -> Arc<AtomicUsize> {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        registry.add("next", true, move || {
            observed.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(()))
        });
        calls
    }

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn report_serialization_round_trips_arbitrary_names_and_error_bytes() {
        let name = "database\"\\\n\0\u{001f}☃";
        let error = "bad\"name\r\n\t\\\u{0008}\u{000c}\0\u{001f}🙂";
        let report = HealthReport {
            status: HealthStatus::Unhealthy,
            total_latency_ms: u64::MAX,
            checks: vec![HealthCheckResult {
                name: name.into(),
                passed: false,
                critical: true,
                latency_ms: 1,
                error: Some(error.into()),
            }],
        };
        let value: serde_json::Value = serde_json::from_slice(&report.to_json().unwrap()).unwrap();
        assert_eq!(value["checks"][0]["name"], name);
        assert_eq!(value["checks"][0]["error"], error);
        assert_eq!(value["total_latency_ms"].as_u64(), Some(u64::MAX));
        assert_eq!(value["status"], "unhealthy");
    }

    #[test]
    fn check_timeouts_preserve_criticality_and_continue_remaining_probes() {
        for critical in [false, true] {
            let owner = NativeClock::new();
            let ctx = owner.context(asupersync::Budget::INFINITE);
            let mut registry = HealthCheckRegistry::new().check_timeout(Duration::from_millis(250));
            let pending = add_pending(&mut registry, critical);
            let next = add_success(&mut registry);
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut task = Context::from_waker(&waker);
            let mut probe = Box::pin(registry.check_all(&ctx));
            assert!(probe.as_mut().poll(&mut task).is_pending());
            assert_eq!(owner.timers.pending_count(), 1);
            assert_eq!(next.load(Ordering::SeqCst), 0);

            owner.advance(Duration::from_millis(250));
            assert!(wakes.0.load(Ordering::SeqCst) > 0);
            let Poll::Ready(Ok(report)) = probe.as_mut().poll(&mut task) else {
                panic!("expired dependency must complete its health report");
            };
            assert_eq!(
                report.status,
                if critical {
                    HealthStatus::Unhealthy
                } else {
                    HealthStatus::Degraded
                }
            );
            assert_eq!(report.checks.len(), 2);
            assert!(!report.checks[0].passed);
            assert_eq!(
                report.checks[0].error.as_deref(),
                Some("health check timed out")
            );
            assert_eq!(report.checks[0].latency_ms, 250);
            assert_eq!(report.total_latency_ms, 250);
            assert!(report.checks[1].passed);
            assert_eq!(pending.starts.load(Ordering::SeqCst), 1);
            assert_eq!(pending.polls.load(Ordering::SeqCst), 1);
            assert_eq!(pending.drops.load(Ordering::SeqCst), 1);
            assert_eq!(next.load(Ordering::SeqCst), 1);
            assert_eq!(owner.timers.pending_count(), 0);
        }
    }

    #[test]
    fn owner_deadlines_wake_pending_probes_and_stop_later_checks() {
        for server_deadline in [false, true] {
            let owner = NativeClock::new();
            let deadline = owner.timers.now() + Duration::from_millis(100);
            let budget = if server_deadline {
                asupersync::Budget::INFINITE
            } else {
                asupersync::Budget::INFINITE.with_deadline(deadline)
            };
            let mut ctx = owner.context(budget);
            if server_deadline {
                ctx = ctx.with_deadline(deadline);
            }
            let mut registry = HealthCheckRegistry::new().check_timeout(Duration::from_secs(30));
            let pending = add_pending(&mut registry, false);
            let next = add_success(&mut registry);
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut task = Context::from_waker(&waker);
            let mut probe = Box::pin(registry.check_all(&ctx));
            assert!(probe.as_mut().poll(&mut task).is_pending());
            owner.advance(Duration::from_millis(100));
            assert!(wakes.0.load(Ordering::SeqCst) > 0);
            assert!(matches!(
                probe.as_mut().poll(&mut task),
                Poll::Ready(Err(HealthCheckError::DeadlineExceeded))
            ));
            assert_eq!(pending.drops.load(Ordering::SeqCst), 1);
            assert_eq!(next.load(Ordering::SeqCst), 0);
            assert_eq!(owner.timers.pending_count(), 0);
        }
    }

    #[test]
    fn cancellation_wakes_an_unbounded_probe_without_a_timer() {
        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 17);
        let mut registry = HealthCheckRegistry::new().check_timeout(Duration::ZERO);
        let pending = add_pending(&mut registry, false);
        let next = add_success(&mut registry);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);
        let mut probe = Box::pin(registry.check_all(&ctx));
        assert!(probe.as_mut().poll(&mut task).is_pending());
        ctx.cx().set_cancel_requested(true);
        assert!(wakes.0.load(Ordering::SeqCst) > 0);
        assert!(matches!(
            probe.as_mut().poll(&mut task),
            Poll::Ready(Err(HealthCheckError::Cancelled))
        ));
        assert_eq!(pending.drops.load(Ordering::SeqCst), 1);
        assert_eq!(next.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ready_checks_cannot_publish_success_after_cancelling_their_owner() {
        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 23);
        let mut registry = HealthCheckRegistry::new();
        registry.add_with_context("cancel", true, |ctx| async move {
            assert_eq!(ctx.request_id(), 23);
            ctx.cx().set_cancel_requested(true);
            Ok(())
        });
        let next = add_success(&mut registry);
        assert!(matches!(
            futures_executor::block_on(registry.check_all(&ctx)),
            Err(HealthCheckError::Cancelled)
        ));
        assert_eq!(next.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ready_checks_respect_time_consumed_on_their_final_poll() {
        for request_deadline in [false, true] {
            let owner = NativeClock::new();
            let mut ctx = owner.context(asupersync::Budget::INFINITE);
            let deadline = owner.timers.now() + Duration::from_millis(100);
            if request_deadline {
                ctx = ctx.with_deadline(deadline);
            }
            let mut registry = HealthCheckRegistry::new().check_timeout(Duration::from_millis(100));
            let clock = Arc::clone(&owner.clock);
            registry.add("late", true, move || {
                let clock = Arc::clone(&clock);
                async move {
                    clock.advance_to(deadline);
                    Ok(())
                }
            });
            let next = add_success(&mut registry);
            let result = futures_executor::block_on(registry.check_all(&ctx));
            if request_deadline {
                assert!(matches!(result, Err(HealthCheckError::DeadlineExceeded)));
                assert_eq!(next.load(Ordering::SeqCst), 0);
            } else {
                let report = result.unwrap();
                assert_eq!(report.status, HealthStatus::Unhealthy);
                assert_eq!(
                    report.checks[0].error.as_deref(),
                    Some("health check timed out")
                );
                assert_eq!(next.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[test]
    fn dropping_a_probe_releases_its_timer_future_and_own_cancellation_waiters() {
        let owner = NativeClock::new();
        let ctx = owner.context(asupersync::Budget::INFINITE);
        let mut registry = HealthCheckRegistry::new();
        let pending = add_pending(&mut registry, true);
        let next = add_success(&mut registry);
        let probe_wakes = Arc::new(WakeCount::default());
        let probe_waker = Waker::from(Arc::clone(&probe_wakes));
        let other_wakes = Arc::new(WakeCount::default());
        let other_waker = Waker::from(Arc::clone(&other_wakes));
        let mut other = std::pin::pin!(ctx.cx().cancelled());
        assert!(
            other
                .as_mut()
                .poll(&mut Context::from_waker(&other_waker))
                .is_pending()
        );
        let mut probe = Box::pin(registry.check_all(&ctx));
        assert!(
            probe
                .as_mut()
                .poll(&mut Context::from_waker(&probe_waker))
                .is_pending()
        );
        assert_eq!(owner.timers.pending_count(), 1);
        drop(probe);
        assert_eq!(pending.drops.load(Ordering::SeqCst), 1);
        assert_eq!(next.load(Ordering::SeqCst), 0);
        assert_eq!(owner.timers.pending_count(), 0);
        ctx.cx().set_cancel_requested(true);
        assert_eq!(probe_wakes.0.load(Ordering::SeqCst), 0);
        assert!(other_wakes.0.load(Ordering::SeqCst) > 0);
        assert!(
            other
                .as_mut()
                .poll(&mut Context::from_waker(&other_waker))
                .is_ready()
        );
    }

    #[test]
    fn pending_bounded_checks_fail_without_timer_authority() {
        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut registry = HealthCheckRegistry::new();
        let pending = add_pending(&mut registry, false);
        let next = add_success(&mut registry);
        let result = futures_executor::block_on(registry.check_all(&ctx));
        assert!(matches!(result, Err(HealthCheckError::TimerUnavailable)));
        assert_eq!(pending.drops.load(Ordering::SeqCst), 1);
        assert_eq!(next.load(Ordering::SeqCst), 0);
        assert_eq!(
            HealthCheckError::TimerUnavailable.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn abandoned_requests_never_construct_health_checks() {
        for deadline in [false, true] {
            let mut ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
            if deadline {
                ctx = ctx.with_deadline(Time::ZERO);
            } else {
                ctx.cx().set_cancel_requested(true);
            }
            let mut registry = HealthCheckRegistry::new();
            let pending = add_pending(&mut registry, true);
            assert!(futures_executor::block_on(registry.check_all(&ctx)).is_err());
            assert_eq!(pending.starts.load(Ordering::SeqCst), 0);
            assert!(
                futures_executor::block_on(HealthCheckRegistry::new().check_all(&ctx)).is_err()
            );
        }
    }
}
