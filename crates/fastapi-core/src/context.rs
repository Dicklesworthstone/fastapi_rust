//! Request context with asupersync integration.
//!
//! [`RequestContext`] wraps asupersync's [`Cx`] to provide request-scoped
//! capabilities for HTTP request handling.

use asupersync::types::CancelReason;
use asupersync::{Budget, Cx, Outcome, RegionId, TaskId, Time};
use std::sync::Arc;

use crate::dependency::{
    CleanupStack, DependencyCache, DependencyOverrides, DependencyScope, ResolutionStack,
};
use crate::response::ResponseContext;
use crate::security::SecurityScopes;

/// Default maximum body size: 1MB.
pub const DEFAULT_MAX_BODY_SIZE: usize = 1024 * 1024;

/// Configuration for request body limits.
///
/// This struct holds the body size limit configuration that applies to a request.
/// It can be configured at the application level (via `AppConfig`) and optionally
/// overridden on a per-route basis.
#[derive(Debug, Clone, Copy)]
pub struct BodyLimitConfig {
    /// Maximum body size in bytes.
    max_size: usize,
}

impl Default for BodyLimitConfig {
    fn default() -> Self {
        Self {
            max_size: DEFAULT_MAX_BODY_SIZE,
        }
    }
}

impl BodyLimitConfig {
    /// Creates a new body limit config with the specified maximum size.
    #[must_use]
    pub fn new(max_size: usize) -> Self {
        Self { max_size }
    }

    /// Returns the maximum body size in bytes.
    #[must_use]
    pub fn max_size(self) -> usize {
        self.max_size
    }
}

/// Request context that wraps asupersync's capability context.
///
/// `RequestContext` provides access to:
/// - Request-scoped identity (request ID, trace context)
/// - Cancellation checkpoints for cancel-safe handlers
/// - Budget/deadline awareness for timeout enforcement
/// - Region-scoped spawning for background work
/// - Body size limit configuration for DoS prevention
///
/// # Example
///
/// ```ignore
/// async fn handler(ctx: &RequestContext) -> impl IntoResponse {
///     // Check for client disconnect
///     ctx.checkpoint()?;
///
///     // Get remaining time budget
///     let remaining = ctx.remaining_budget();
///
///     // Check body size limit
///     let max_body = ctx.body_limit().max_size();
///
///     // Do work...
///     "Hello, World!"
/// }
/// ```
#[derive(Debug, Clone)]
pub struct RequestContext {
    /// The underlying capability context.
    cx: Cx,
    /// Unique request identifier for tracing.
    request_id: u64,
    /// Mutable response metadata shared by this request's dependencies and handler.
    response: ResponseContext,
    /// Request-scoped dependency cache.
    dependency_cache: Arc<DependencyCache>,
    /// Values that may only be reused before function-scope teardown.
    function_dependency_cache: Arc<DependencyCache>,
    /// Dependency overrides (primarily for testing).
    dependency_overrides: Arc<DependencyOverrides>,
    /// Stack tracking dependencies currently being resolved (for cycle detection).
    resolution_stack: Arc<ResolutionStack>,
    /// Required OAuth2 scopes for this dependency branch, never token grants.
    security_scopes: Arc<SecurityScopes>,
    /// Canonical scope-set identity shared by dependency cache lookups.
    security_scope_key: Arc<[String]>,
    /// Cleanup functions to run after response and background work (LIFO order).
    cleanup_stack: Arc<CleanupStack>,
    /// Cleanup functions to run before response consumption (LIFO order).
    function_cleanup_stack: Arc<CleanupStack>,
    /// Body size limit configuration for this request.
    body_limit: BodyLimitConfig,
    /// Absolute server deadline for this request, on the runtime clock.
    ///
    /// Set by the server from its configured request timeout. `None` means no
    /// server deadline applies (e.g. WebSocket upgrades or tests that never
    /// set one). Middleware with externally visible side effects (caches,
    /// replay stores) should consult [`Self::deadline_exceeded`] before
    /// publishing, because the server abandons the response once the deadline
    /// passes.
    deadline: Option<Time>,
}

impl RequestContext {
    /// Creates a new request context from an asupersync Cx.
    ///
    /// This is typically called by the server when accepting a new request,
    /// creating a new region for the request lifecycle. Uses the default
    /// body size limit (1MB).
    #[must_use]
    pub fn new(cx: Cx, request_id: u64) -> Self {
        Self {
            cx,
            request_id,
            response: ResponseContext::default(),
            dependency_cache: Arc::new(DependencyCache::new()),
            function_dependency_cache: Arc::new(DependencyCache::new()),
            dependency_overrides: Arc::new(DependencyOverrides::new()),
            resolution_stack: Arc::new(ResolutionStack::new()),
            security_scopes: Arc::new(SecurityScopes::default()),
            security_scope_key: Arc::default(),
            cleanup_stack: Arc::new(CleanupStack::new()),
            function_cleanup_stack: Arc::new(CleanupStack::new()),
            body_limit: BodyLimitConfig::default(),
            deadline: None,
        }
    }

    /// Creates a new request context with a custom body size limit.
    ///
    /// Use this when the application has configured a specific `max_body_size`
    /// in `AppConfig`, or when a route has an override.
    #[must_use]
    pub fn with_body_limit(cx: Cx, request_id: u64, max_body_size: usize) -> Self {
        Self {
            cx,
            request_id,
            response: ResponseContext::default(),
            dependency_cache: Arc::new(DependencyCache::new()),
            function_dependency_cache: Arc::new(DependencyCache::new()),
            dependency_overrides: Arc::new(DependencyOverrides::new()),
            resolution_stack: Arc::new(ResolutionStack::new()),
            security_scopes: Arc::new(SecurityScopes::default()),
            security_scope_key: Arc::default(),
            cleanup_stack: Arc::new(CleanupStack::new()),
            function_cleanup_stack: Arc::new(CleanupStack::new()),
            body_limit: BodyLimitConfig::new(max_body_size),
            deadline: None,
        }
    }

    /// Creates a new request context with shared dependency overrides.
    #[must_use]
    pub fn with_overrides(cx: Cx, request_id: u64, overrides: Arc<DependencyOverrides>) -> Self {
        Self {
            cx,
            request_id,
            response: ResponseContext::default(),
            dependency_cache: Arc::new(DependencyCache::new()),
            function_dependency_cache: Arc::new(DependencyCache::new()),
            dependency_overrides: overrides,
            resolution_stack: Arc::new(ResolutionStack::new()),
            security_scopes: Arc::new(SecurityScopes::default()),
            security_scope_key: Arc::default(),
            cleanup_stack: Arc::new(CleanupStack::new()),
            function_cleanup_stack: Arc::new(CleanupStack::new()),
            body_limit: BodyLimitConfig::default(),
            deadline: None,
        }
    }

    /// Creates a new request context with overrides and a custom body size limit.
    #[must_use]
    pub fn with_overrides_and_body_limit(
        cx: Cx,
        request_id: u64,
        overrides: Arc<DependencyOverrides>,
        max_body_size: usize,
    ) -> Self {
        Self {
            cx,
            request_id,
            response: ResponseContext::default(),
            dependency_cache: Arc::new(DependencyCache::new()),
            function_dependency_cache: Arc::new(DependencyCache::new()),
            dependency_overrides: overrides,
            resolution_stack: Arc::new(ResolutionStack::new()),
            security_scopes: Arc::new(SecurityScopes::default()),
            security_scope_key: Arc::default(),
            cleanup_stack: Arc::new(CleanupStack::new()),
            function_cleanup_stack: Arc::new(CleanupStack::new()),
            body_limit: BodyLimitConfig::new(max_body_size),
            deadline: None,
        }
    }

    /// Isolate an independently mounted application's providers and response metadata.
    /// The transport still owns cancellation, the request identity, and its deadline.
    pub(crate) fn for_application(
        &self,
        overrides: Arc<DependencyOverrides>,
        max_body_size: usize,
        request_timeout_ms: u64,
    ) -> Self {
        let mut child = Self::with_overrides_and_body_limit(
            self.cx.clone(),
            self.request_id,
            overrides,
            self.max_body_size().min(max_body_size),
        );
        // The outer transport owns the request deadline. A child can shorten
        // that budget, never extend it or invent a deadline for a direct call.
        child.deadline = self.deadline.map(|outer| {
            let limit = Time::from_nanos(
                self.cx
                    .now()
                    .as_nanos()
                    .saturating_add(request_timeout_ms.saturating_mul(1_000_000)),
            );
            outer.min(limit)
        });
        child
    }

    /// Sets the absolute server deadline for this request.
    ///
    /// The deadline is on the runtime clock (the same clock as
    /// [`Cx::now`]). The server sets it from its configured request timeout
    /// before invoking the middleware chain and handler, and abandons the
    /// response (returning 504 to the client) once it passes.
    #[must_use]
    pub fn with_deadline(mut self, deadline: Time) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Removes the HTTP request deadline after a successful protocol upgrade.
    ///
    /// A WebSocket session may outlive its handshake timeout. Preserve its request
    /// identity, dependency cache, overrides, and cleanup stack when transitioning
    /// to that session instead of constructing an unrelated context.
    #[must_use]
    pub fn without_deadline(mut self) -> Self {
        self.deadline = None;
        self
    }

    /// Returns the absolute server deadline for this request, if one applies.
    #[must_use]
    pub fn deadline(&self) -> Option<Time> {
        self.deadline
    }

    /// Returns true when the server deadline for this request has passed.
    ///
    /// Middleware with externally visible side effects (replay caches,
    /// coalescers, stores) must check this before publishing a response: once
    /// the deadline passes, the server no longer delivers the handler's
    /// response to the client, so publishing it would let observers replay a
    /// response the original caller never received.
    ///
    /// Returns false when no server deadline was set.
    #[must_use]
    pub fn deadline_exceeded(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| self.cx.now() >= deadline)
    }

    /// Returns the unique request identifier.
    ///
    /// Useful for logging and tracing across the request lifecycle.
    #[must_use]
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Response metadata that dependencies can share with a typed handler.
    ///
    /// Changes apply to successful value responses before response middleware.
    /// Explicit responses and errors preserve their own metadata. Context clones
    /// and scoped dependency branches share this handle; new requests do not.
    #[must_use]
    pub fn response(&self) -> &ResponseContext {
        &self.response
    }

    /// Returns the dependency cache for this request.
    #[must_use]
    pub fn dependency_cache(&self) -> &DependencyCache {
        &self.dependency_cache
    }

    pub(crate) fn dependency_cache_for_scope(&self, scope: DependencyScope) -> &DependencyCache {
        match scope {
            DependencyScope::Function => &self.function_dependency_cache,
            DependencyScope::Request => &self.dependency_cache,
        }
    }

    /// Required OAuth2 scopes accumulated along the current dependency branch.
    ///
    /// These are the application's requirements, not permissions granted by a
    /// token. Authentication providers must validate credentials and enforce
    /// these requirements. A sibling dependency sees its own scope set.
    #[must_use]
    pub fn security_scopes(&self) -> &SecurityScopes {
        &self.security_scopes
    }

    pub(crate) fn security_scope_key(&self) -> &Arc<[String]> {
        &self.security_scope_key
    }

    pub(crate) fn with_security_scopes(&self, scopes: &[&str]) -> Self {
        let security_scopes = self.security_scopes.with_additional(scopes);
        // Even equivalent scope sets can run in overlapping sibling futures.
        // Preserve actual ancestors but isolate this resolution's stack edits.
        let mut child = self.clone();
        child.resolution_stack = Arc::new(self.resolution_stack.fork());
        if security_scopes == *self.security_scopes {
            return child;
        }
        let mut canonical = security_scopes.scopes.clone();
        canonical.sort_unstable();
        Self {
            security_scopes: Arc::new(security_scopes),
            security_scope_key: canonical.into(),
            ..child
        }
    }

    /// Returns the dependency overrides registry.
    #[must_use]
    pub fn dependency_overrides(&self) -> &DependencyOverrides {
        &self.dependency_overrides
    }

    /// Returns the resolution stack for cycle detection.
    #[must_use]
    pub fn resolution_stack(&self) -> &ResolutionStack {
        &self.resolution_stack
    }

    /// Returns the cleanup stack for registering cleanup functions.
    ///
    /// Request owners run these functions in LIFO order after consuming the response
    /// and executing background tasks. Direct `App::handle` callers should await
    /// [`Self::run_request_cleanups`] at that point. Dropping the context does not
    /// execute asynchronous cleanup.
    #[must_use]
    pub fn cleanup_stack(&self) -> &CleanupStack {
        &self.cleanup_stack
    }

    /// Functions to run when the handler ends, before response consumption.
    #[must_use]
    pub fn function_cleanup_stack(&self) -> &CleanupStack {
        &self.function_cleanup_stack
    }

    pub(crate) fn cleanup_stack_for_scope(&self, scope: DependencyScope) -> &CleanupStack {
        match scope {
            DependencyScope::Function => &self.function_cleanup_stack,
            DependencyScope::Request => &self.cleanup_stack,
        }
    }

    /// Release function-scoped resources after a completed or cancelled handler.
    ///
    /// Request owners call this before consuming a response. Repeated calls are
    /// safe: completed callbacks are removed, while an interrupted asynchronous
    /// callback resumes from its retained future. Function-scope cached values
    /// are discarded before teardown so later resolution cannot reuse them.
    /// The result counts callbacks completed successfully by this invocation.
    pub async fn run_function_cleanups(&self) -> usize {
        self.dependency_cache.clear_function_scoped();
        self.function_dependency_cache.clear();
        self.function_cleanup_stack.run_cleanups().await
    }

    /// Finalize a request after its response and background work have ended.
    ///
    /// Any unfinished function teardown runs first, then request-scoped teardown
    /// runs in LIFO order. The owner may wrap this future in its cleanup timeout;
    /// cancellation retains unfinished work without repeating completed callbacks.
    /// The result counts callbacks completed successfully by this invocation.
    pub async fn run_request_cleanups(&self) -> usize {
        let function = self.run_function_cleanups().await;
        function + self.cleanup_stack.run_cleanups().await
    }

    /// Abandon unfinished cleanup only after the final cleanup budget expires.
    ///
    /// First drop the finalization future so it returns unfinished work to the
    /// stacks, then call this method. It discards cached values and callbacks
    /// without polling them, isolating unwinding destructors. Explicit draining
    /// breaks callbacks that retain a clone of this context; dropping only the
    /// outer context cannot break such a reference cycle. The result counts
    /// callbacks whose destruction was attempted.
    pub fn discard_cleanups(&self) -> usize {
        self.function_dependency_cache.clear();
        self.dependency_cache.clear();
        let function = self.function_cleanup_stack.discard_all();
        function + self.cleanup_stack.discard_all()
    }

    /// Returns the body limit configuration for this request.
    ///
    /// This can be used by body extractors (e.g., `Json<T>`) to enforce
    /// size limits and prevent DoS attacks.
    #[must_use]
    pub fn body_limit(&self) -> &BodyLimitConfig {
        &self.body_limit
    }

    /// Returns the maximum body size in bytes for this request.
    ///
    /// This is a convenience method equivalent to `ctx.body_limit().max_size()`.
    #[must_use]
    pub fn max_body_size(&self) -> usize {
        self.body_limit.max_size()
    }

    /// Returns the underlying region ID from asupersync.
    ///
    /// The region represents the request's lifecycle scope - all spawned
    /// tasks belong to this region and will be cleaned up when the
    /// request completes or is cancelled.
    #[must_use]
    pub fn region_id(&self) -> RegionId {
        self.cx.region_id()
    }

    /// Returns the current task ID.
    #[must_use]
    pub fn task_id(&self) -> TaskId {
        self.cx.task_id()
    }

    /// Returns the current budget.
    ///
    /// The budget represents the remaining computational resources (time, polls)
    /// available for this request. When exhausted, the request should be
    /// cancelled gracefully.
    #[must_use]
    pub fn budget(&self) -> Budget {
        self.cx.budget()
    }

    /// Checks if cancellation has been requested.
    ///
    /// This includes client disconnection, timeout, or explicit cancellation.
    /// Handlers should check this periodically and exit early if true.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cx.is_cancel_requested()
    }

    /// Cooperative cancellation checkpoint.
    ///
    /// Call this at natural suspension points in your handler to allow
    /// graceful cancellation. Returns `Err` if cancellation is pending.
    ///
    /// # Errors
    ///
    /// Returns an error if the request has been cancelled and cancellation
    /// is not currently masked.
    ///
    /// # Example
    ///
    /// ```ignore
    /// async fn process_items(ctx: &RequestContext, items: Vec<Item>) -> Result<(), HttpError> {
    ///     for item in items {
    ///         ctx.checkpoint()?;  // Allow cancellation between items
    ///         process_item(item).await?;
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub fn checkpoint(&self) -> Result<(), CancelledError> {
        self.cx.checkpoint().map_err(|_| CancelledError)
    }

    /// Executes a closure with cancellation masked.
    ///
    /// While masked, `checkpoint()` will not return an error even if
    /// cancellation is pending. Use this for critical sections that
    /// must complete atomically.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Commit transaction - must not be interrupted
    /// ctx.masked(|| {
    ///     db.commit().await?;
    ///     Ok(())
    /// })
    /// ```
    pub fn masked<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        self.cx.masked(f)
    }

    /// Records a trace event for this request.
    ///
    /// Events are associated with the request's trace context and can be
    /// used for debugging and observability.
    pub fn trace(&self, message: &str) {
        self.cx.trace(message);
    }

    /// Returns a reference to the underlying asupersync Cx.
    ///
    /// Use this when you need direct access to asupersync primitives,
    /// such as spawning tasks or using combinators.
    #[must_use]
    pub fn cx(&self) -> &Cx {
        &self.cx
    }
}

/// Error returned when a request has been cancelled.
///
/// This is returned by `checkpoint()` when the request should stop
/// processing. The server will convert this to an appropriate HTTP
/// response (typically 499 Client Closed Request or 504 Gateway Timeout).
#[derive(Debug, Clone, Copy)]
pub struct CancelledError;

impl std::fmt::Display for CancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "request cancelled")
    }
}

impl std::error::Error for CancelledError {}

/// Lets handlers write `ctx.checkpoint()?` inside a `Result<_, HttpError>`:
/// a cancelled request maps to `499 Client Closed Request`, matching how the
/// server reports an `Outcome::Cancelled` with a generic reason.
impl From<CancelledError> for crate::error::HttpError {
    fn from(_: CancelledError) -> Self {
        crate::error::HttpError::new(crate::response::StatusCode::CLIENT_CLOSED_REQUEST)
            .with_detail("request cancelled")
    }
}

impl crate::response::IntoResponse for CancelledError {
    fn into_response(self) -> crate::response::Response {
        crate::error::HttpError::from(self).into_response()
    }
}

/// Extension trait for converting HTTP results to asupersync Outcome.
///
/// This bridges the HTTP error model with asupersync's 4-valued outcome
/// (Ok, Err, Cancelled, Panicked).
pub trait IntoOutcome<T, E> {
    /// Converts this result into an asupersync Outcome.
    fn into_outcome(self) -> Outcome<T, E>;
}

impl<T, E> IntoOutcome<T, E> for Result<T, E> {
    fn into_outcome(self) -> Outcome<T, E> {
        match self {
            Ok(v) => Outcome::Ok(v),
            Err(e) => Outcome::Err(e),
        }
    }
}

impl<T, E> IntoOutcome<T, E> for Result<T, CancelledError>
where
    E: Default,
{
    fn into_outcome(self) -> Outcome<T, E> {
        match self {
            Ok(v) => Outcome::Ok(v),
            Err(CancelledError) => Outcome::Cancelled(CancelReason::user("request cancelled")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_error_display() {
        let err = CancelledError;
        assert_eq!(format!("{err}"), "request cancelled");
    }

    #[test]
    fn checkpoint_returns_error_when_cancel_requested() {
        let cx = Cx::for_testing();
        let ctx = RequestContext::new(cx, 1);
        ctx.cx().set_cancel_requested(true);
        assert!(ctx.checkpoint().is_err());
    }

    #[test]
    fn deadline_defaults_to_none_and_is_never_exceeded() {
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        assert_eq!(ctx.deadline(), None);
        assert!(!ctx.deadline_exceeded());
    }

    #[test]
    fn with_deadline_exposes_the_server_deadline() {
        let deadline = Time::from_secs(5);
        let ctx = RequestContext::new(Cx::for_testing(), 1).with_deadline(deadline);
        assert_eq!(ctx.deadline(), Some(deadline));
    }

    #[test]
    fn deadline_exceeded_reflects_the_runtime_clock() {
        // Time::ZERO is always in the past on the runtime/wall clock.
        let past = RequestContext::new(Cx::for_testing(), 1).with_deadline(Time::ZERO);
        assert!(past.deadline_exceeded());

        // A deadline far beyond any realistic clock value is never exceeded.
        let future =
            RequestContext::new(Cx::for_testing(), 1).with_deadline(Time::from_nanos(u64::MAX));
        assert!(!future.deadline_exceeded());
    }

    #[test]
    fn masked_defers_cancellation_at_checkpoint() {
        let cx = Cx::for_testing();
        let ctx = RequestContext::new(cx, 1);
        ctx.cx().set_cancel_requested(true);

        let result = ctx.masked(|| ctx.checkpoint());
        assert!(result.is_ok());
        assert!(ctx.checkpoint().is_err());
    }

    // ========================================================================
    // Body Limit Tests
    // ========================================================================

    #[test]
    fn body_limit_config_default() {
        let config = BodyLimitConfig::default();
        assert_eq!(config.max_size(), DEFAULT_MAX_BODY_SIZE);
        assert_eq!(config.max_size(), 1024 * 1024); // 1MB
    }

    #[test]
    fn body_limit_config_custom() {
        let config = BodyLimitConfig::new(512 * 1024);
        assert_eq!(config.max_size(), 512 * 1024); // 512KB
    }

    #[test]
    fn request_context_default_body_limit() {
        let cx = Cx::for_testing();
        let ctx = RequestContext::new(cx, 1);
        assert_eq!(ctx.max_body_size(), DEFAULT_MAX_BODY_SIZE);
        assert_eq!(ctx.body_limit().max_size(), DEFAULT_MAX_BODY_SIZE);
    }

    #[test]
    fn request_context_custom_body_limit() {
        let cx = Cx::for_testing();
        let ctx = RequestContext::with_body_limit(cx, 1, 2 * 1024 * 1024);
        assert_eq!(ctx.max_body_size(), 2 * 1024 * 1024); // 2MB
    }

    #[test]
    fn request_context_with_overrides_has_default_limit() {
        let cx = Cx::for_testing();
        let overrides = Arc::new(DependencyOverrides::new());
        let ctx = RequestContext::with_overrides(cx, 1, overrides);
        assert_eq!(ctx.max_body_size(), DEFAULT_MAX_BODY_SIZE);
    }

    #[test]
    fn request_context_with_overrides_and_custom_limit() {
        let cx = Cx::for_testing();
        let overrides = Arc::new(DependencyOverrides::new());
        let ctx = RequestContext::with_overrides_and_body_limit(cx, 1, overrides, 4 * 1024 * 1024);
        assert_eq!(ctx.max_body_size(), 4 * 1024 * 1024); // 4MB
    }

    // ========================================================================
    // bd-3st7: Request Isolation Tests
    // ========================================================================

    #[test]
    #[allow(clippy::similar_names)]
    fn request_id_isolation_unique_per_context() {
        // Test that each RequestContext gets the request_id it was created with (bd-3st7)
        let cx1 = Cx::for_testing();
        let cx2 = Cx::for_testing();
        let cx3 = Cx::for_testing();

        let ctx1 = RequestContext::new(cx1, 100);
        let ctx2 = RequestContext::new(cx2, 200);
        let ctx3 = RequestContext::new(cx3, 300);

        // Each context has its own request_id
        assert_eq!(ctx1.request_id(), 100);
        assert_eq!(ctx2.request_id(), 200);
        assert_eq!(ctx3.request_id(), 300);

        // Request IDs don't affect each other
        assert_ne!(ctx1.request_id(), ctx2.request_id());
        assert_ne!(ctx2.request_id(), ctx3.request_id());
    }

    #[test]
    #[allow(clippy::similar_names)]
    fn dependency_cache_isolation_per_request() {
        // Test that each RequestContext has its own dependency cache (bd-3st7)
        let cx1 = Cx::for_testing();
        let cx2 = Cx::for_testing();

        let ctx1 = RequestContext::new(cx1, 1);
        let ctx2 = RequestContext::new(cx2, 2);

        // Cache a value in ctx1's dependency cache
        ctx1.dependency_cache().insert::<i32>(42);

        // ctx2's cache should NOT have this value
        let value1 = ctx1.dependency_cache().get::<i32>();
        let value2 = ctx2.dependency_cache().get::<i32>();

        assert!(value1.is_some(), "ctx1 should have cached value");
        assert_eq!(value1.unwrap(), 42);
        assert!(value2.is_none(), "ctx2 should NOT have ctx1's cached value");
    }

    #[test]
    #[allow(clippy::similar_names)]
    fn cleanup_stack_isolation_per_request() {
        // Test that each RequestContext has its own cleanup stack (bd-3st7)
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cleanup_counter1 = Arc::new(AtomicUsize::new(0));
        let cleanup_counter2 = Arc::new(AtomicUsize::new(0));

        let cx1 = Cx::for_testing();
        let cx2 = Cx::for_testing();

        let ctx1 = RequestContext::new(cx1, 1);
        let ctx2 = RequestContext::new(cx2, 2);

        // Register cleanup for ctx1
        {
            let counter = cleanup_counter1.clone();
            ctx1.cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                })
            }));
        }

        // Register cleanup for ctx2
        {
            let counter = cleanup_counter2.clone();
            ctx2.cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                })
            }));
        }

        // Run ctx1's cleanups
        futures_executor::block_on(ctx1.cleanup_stack().run_cleanups());

        // Only ctx1's cleanup should have run
        assert_eq!(
            cleanup_counter1.load(Ordering::SeqCst),
            1,
            "ctx1 cleanup should have run"
        );
        assert_eq!(
            cleanup_counter2.load(Ordering::SeqCst),
            0,
            "ctx2 cleanup should NOT have run"
        );

        // Now run ctx2's cleanups
        futures_executor::block_on(ctx2.cleanup_stack().run_cleanups());
        assert_eq!(
            cleanup_counter2.load(Ordering::SeqCst),
            1,
            "ctx2 cleanup should have run"
        );
    }

    #[test]
    #[allow(clippy::similar_names)]
    fn cx_cancellation_isolation_per_request() {
        // Test that cancelling one request's Cx doesn't affect others (bd-3st7)
        let cx1 = Cx::for_testing();
        let cx2 = Cx::for_testing();
        let cx3 = Cx::for_testing();

        let ctx1 = RequestContext::new(cx1, 1);
        let ctx2 = RequestContext::new(cx2, 2);
        let ctx3 = RequestContext::new(cx3, 3);

        // Initially none are cancelled
        assert!(ctx1.checkpoint().is_ok(), "ctx1 should not be cancelled");
        assert!(ctx2.checkpoint().is_ok(), "ctx2 should not be cancelled");
        assert!(ctx3.checkpoint().is_ok(), "ctx3 should not be cancelled");

        // Cancel ctx2 only
        ctx2.cx().set_cancel_requested(true);

        // Only ctx2 should be cancelled
        assert!(
            ctx1.checkpoint().is_ok(),
            "ctx1 should still not be cancelled"
        );
        assert!(ctx2.checkpoint().is_err(), "ctx2 should be cancelled");
        assert!(
            ctx3.checkpoint().is_ok(),
            "ctx3 should still not be cancelled"
        );
    }

    #[test]
    #[allow(clippy::similar_names)]
    fn body_limit_isolation_per_request() {
        // Test that body limits are per-request (bd-3st7)
        let cx1 = Cx::for_testing();
        let cx2 = Cx::for_testing();

        // Create contexts with different body limits
        let ctx1 = RequestContext::with_body_limit(cx1, 1, 1024); // 1KB limit
        let ctx2 = RequestContext::with_body_limit(cx2, 2, 1024 * 1024); // 1MB limit

        // Each has its own limit
        assert_eq!(ctx1.max_body_size(), 1024);
        assert_eq!(ctx2.max_body_size(), 1024 * 1024);

        // They don't affect each other
        assert_ne!(ctx1.max_body_size(), ctx2.max_body_size());
    }

    #[test]
    fn concurrent_requests_fully_isolated() {
        // Simulate concurrent requests with different values and verify isolation (bd-3st7)
        use std::thread;

        const NUM_REQUESTS: usize = 100;
        let results = Arc::new(parking_lot::Mutex::new(Vec::with_capacity(NUM_REQUESTS)));

        let handles: Vec<_> = (0..NUM_REQUESTS)
            .map(|i| {
                let results = results.clone();
                thread::spawn(move || {
                    let cx = Cx::for_testing();
                    let request_id = (i + 1) as u64 * 1000; // Unique ID per "request"
                    let ctx = RequestContext::new(cx, request_id);

                    // Cache a value unique to this request
                    ctx.dependency_cache().insert::<u64>(request_id);

                    // Verify we can retrieve our own value
                    let cached = ctx.dependency_cache().get::<u64>();
                    let retrieved = cached.unwrap_or(0);

                    results.lock().push((request_id, retrieved));
                })
            })
            .collect();

        // Wait for all threads to complete
        for handle in handles {
            handle.join().expect("Thread panicked");
        }

        // Verify each request got exactly its own values
        let results = results.lock();
        assert_eq!(results.len(), NUM_REQUESTS);

        for (request_id, retrieved) in results.iter() {
            assert_eq!(
                request_id, retrieved,
                "Request {request_id} should retrieve its own cached value, not another request's"
            );
        }
    }

    #[test]
    #[allow(clippy::similar_names)]
    fn resolution_stack_isolation_per_request() {
        // Test that resolution stacks are per-request for cycle detection (bd-3st7)
        use crate::dependency::DependencyScope;

        let cx1 = Cx::for_testing();
        let cx2 = Cx::for_testing();

        let ctx1 = RequestContext::new(cx1, 1);
        let ctx2 = RequestContext::new(cx2, 2);

        // Push i32 onto ctx1's resolution stack
        ctx1.resolution_stack()
            .push::<i32>("i32", DependencyScope::Request);

        // ctx1 should detect the cycle when pushing i32 again
        let cycle1 = ctx1.resolution_stack().check_cycle::<i32>("i32");
        assert!(cycle1.is_some(), "ctx1 should detect cycle for i32");

        // ctx2's resolution stack should be independent - no cycle
        let cycle2 = ctx2.resolution_stack().check_cycle::<i32>("i32");
        assert!(
            cycle2.is_none(),
            "ctx2 should NOT see ctx1's resolution stack"
        );

        // ctx2 can push i32 independently
        ctx2.resolution_stack()
            .push::<i32>("i32", DependencyScope::Request);
        assert_eq!(ctx2.resolution_stack().depth(), 1);

        // Both stacks are independent
        assert_eq!(ctx1.resolution_stack().depth(), 1);
        assert_eq!(ctx2.resolution_stack().depth(), 1);

        // Clean up
        ctx1.resolution_stack().pop();
        ctx2.resolution_stack().pop();
        assert!(ctx1.resolution_stack().is_empty());
        assert!(ctx2.resolution_stack().is_empty());
    }
}
