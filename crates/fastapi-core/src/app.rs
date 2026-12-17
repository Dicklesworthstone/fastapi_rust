//! Application builder and runtime for fastapi_rust.
//!
//! This module provides a fluent API for building web applications with
//! type-safe route registration, middleware ordering, and shared state.
//!
//! # Design Principles
//!
//! - **Fluent Builder API**: Chain methods to configure the application
//! - **Type-Safe State**: Shared state is type-checked at compile time
//! - **Explicit Middleware Order**: Middleware runs in registration order
//! - **Compile-Time Validation**: Invalid configurations fail at compile time
//!
//! # Example
//!
//! ```ignore
//! use fastapi_core::app::{App, AppBuilder};
//! use fastapi_core::{Request, Response, RequestContext};
//!
//! async fn hello(ctx: &RequestContext, req: &mut Request) -> Response {
//!     Response::ok().body_text("Hello, World!")
//! }
//!
//! async fn health(ctx: &RequestContext, req: &mut Request) -> Response {
//!     Response::ok().body_json(&serde_json::json!({"status": "healthy"}))
//! }
//!
//! let app = App::builder()
//!     .route("/", Method::Get, hello)
//!     .route("/health", Method::Get, health)
//!     .middleware(RequestIdMiddleware::new())
//!     .middleware(LoggingMiddleware::new())
//!     .build();
//! ```

use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};

use crate::context::RequestContext;
use crate::dependency::{CleanupFn, CleanupStack};
use crate::middleware::{BoxFuture, Handler, Middleware, MiddlewareStack};
use crate::request::{Method, Request};
use crate::response::{Response, StatusCode};
use crate::shutdown::ShutdownController;
use fastapi_router::{Route, RouteLookup, Router};

// ============================================================================
// Lifecycle Hook Types
// ============================================================================

/// A startup hook that runs before the server starts accepting connections.
pub enum StartupHook {
    /// Synchronous startup function.
    Sync(Box<dyn FnOnce() -> Result<(), StartupHookError> + Send>),
    /// Factory for async startup future.
    AsyncFactory(
        Box<
            dyn FnOnce() -> Pin<Box<dyn Future<Output = Result<(), StartupHookError>> + Send>>
                + Send,
        >,
    ),
}

impl StartupHook {
    /// Create a synchronous startup hook.
    pub fn sync<F>(f: F) -> Self
    where
        F: FnOnce() -> Result<(), StartupHookError> + Send + 'static,
    {
        Self::Sync(Box::new(f))
    }

    /// Create an async startup hook.
    pub fn async_fn<F, Fut>(f: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), StartupHookError>> + Send + 'static,
    {
        Self::AsyncFactory(Box::new(move || Box::pin(f())))
    }

    /// Run the hook synchronously.
    ///
    /// For async hooks, this returns the future to await.
    pub fn run(
        self,
    ) -> Result<
        Option<Pin<Box<dyn Future<Output = Result<(), StartupHookError>> + Send>>>,
        StartupHookError,
    > {
        match self {
            Self::Sync(f) => f().map(|()| None),
            Self::AsyncFactory(f) => Ok(Some(f())),
        }
    }
}

/// Included routers transfer their hooks to the parent at each inclusion site.
#[derive(Default)]
pub(crate) struct LifecycleHooks {
    pub(crate) startup: Vec<StartupHook>,
    shutdown: Vec<CleanupFn>,
}

impl LifecycleHooks {
    pub(crate) fn append(&mut self, other: &mut Self) {
        self.startup.append(&mut other.startup);
        self.shutdown.append(&mut other.shutdown);
    }

    pub(crate) fn on_shutdown(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.on_shutdown_async(move || {
            hook();
            std::future::ready(())
        });
    }

    pub(crate) fn on_shutdown_async<F, Fut>(&mut self, hook: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.shutdown.push(Box::new(move || Box::pin(hook())));
    }

    pub(crate) fn lifespan<F, Fut>(&mut self, acquire: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<CleanupFn, StartupHookError>> + Send + 'static,
    {
        let slot = Arc::new(parking_lot::Mutex::new(LifespanSlot::default()));
        let finalizer = LifespanFinalizer(Arc::clone(&slot));
        // Reserve the teardown position now, so router inclusion and ordinary
        // shutdown hooks retain one reverse registration order.
        self.shutdown.push(Box::new(move || {
            let cleanup = finalizer.take();
            Box::pin(async move {
                if let Some(cleanup) = cleanup {
                    cleanup().await;
                }
            })
        }));
        self.startup.push(StartupHook::async_fn(move || async move {
            let mut future = Box::pin(acquire());
            let acquired = std::future::poll_fn(|task| match future.as_mut().poll(task) {
                Poll::Ready(Ok(cleanup)) => {
                    // Arm before dropping the completed acquisition future:
                    // a panicking destructor must not lose returned teardown.
                    let mut slot = slot.lock();
                    Poll::Ready(Ok(if slot.closed {
                        Some(cleanup)
                    } else {
                        slot.cleanup = Some(cleanup);
                        None
                    }))
                }
                Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                Poll::Pending => Poll::Pending,
            })
            .await;
            let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(future);
            }))
            .is_ok();
            if let Ok(Some(cleanup)) = acquired {
                // A concurrent final owner may have exhausted its allowance
                // while user acquisition code was still inside one poll.
                cleanup().await;
                return Err(StartupHookError::new(
                    "lifespan acquisition completed after application teardown",
                ));
            }
            if dropped {
                acquired.map(|_| ())
            } else {
                Err(StartupHookError::new(
                    "startup hook panicked during future destruction",
                ))
            }
        }));
    }
}

#[derive(Default)]
struct LifespanSlot {
    cleanup: Option<CleanupFn>,
    closed: bool,
}

/// Closing a reserved position also prevents a discarded callback from later
/// accepting a newly acquired resource. User destructors run outside its lock.
struct LifespanFinalizer(Arc<parking_lot::Mutex<LifespanSlot>>);

impl LifespanFinalizer {
    fn take(&self) -> Option<CleanupFn> {
        let mut slot = self.0.lock();
        slot.closed = true;
        slot.cleanup.take()
    }
}

impl Drop for LifespanFinalizer {
    fn drop(&mut self) {
        drop(self.take());
    }
}

impl std::fmt::Debug for LifecycleHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LifecycleHooks")
            .field("startup", &self.startup.len())
            .field("shutdown", &self.shutdown.len())
            .finish()
    }
}

/// Own user startup code through polling and destruction. An aborted or
/// cancelled startup also drops unstarted callbacks separately: one panicking
/// destructor must not unwind through application shutdown.
struct StartupHookDrain {
    hooks: std::vec::IntoIter<StartupHook>,
    pending: Option<Pin<Box<dyn Future<Output = Result<(), StartupHookError>> + Send>>>,
}

impl StartupHookDrain {
    async fn run(mut self, stopped: Arc<AtomicBool>) -> StartupOutcome {
        let mut warnings = 0;
        while !stopped.load(Ordering::Acquire) {
            let Some(hook) = self.hooks.next() else {
                return if warnings == 0 {
                    StartupOutcome::Success
                } else {
                    StartupOutcome::PartialSuccess { warnings }
                };
            };
            match self.run_hook(hook).await {
                Ok(()) => {}
                Err(error) if error.abort => return StartupOutcome::Aborted(error),
                Err(_) => warnings += 1,
            }
        }
        interrupted_startup()
    }

    async fn run_hook(&mut self, hook: StartupHook) -> Result<(), StartupHookError> {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        self.pending = catch_unwind(AssertUnwindSafe(|| hook.run()))
            .map_err(|_| StartupHookError::new("startup hook panicked during construction"))??;
        let Some(future) = self.pending.as_mut() else {
            return Ok(());
        };
        let result = std::future::poll_fn(|task| {
            catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(task))).unwrap_or_else(|_| {
                std::task::Poll::Ready(Err(StartupHookError::new(
                    "startup hook panicked during execution",
                )))
            })
        })
        .await;
        if self.drop_pending() {
            result
        } else {
            Err(StartupHookError::new(
                "startup hook panicked during future destruction",
            ))
        }
    }

    fn drop_pending(&mut self) -> bool {
        let future = self.pending.take();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(future))).is_ok()
    }
}

impl Drop for StartupHookDrain {
    fn drop(&mut self) {
        self.drop_pending();
        for hook in self.hooks.by_ref() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(hook)));
        }
    }
}

type StartupFuture = Pin<Box<dyn Future<Output = StartupOutcome> + Send>>;

fn interrupted_startup() -> StartupOutcome {
    StartupOutcome::Aborted(StartupHookError::new(
        "application startup was interrupted before completion",
    ))
}

/// The application retains the pending startup future between polls. Shutdown
/// can cancel it even when its original caller is no longer being polled.
struct StartupHooks {
    state: parking_lot::Mutex<StartupState>,
    stopped: Arc<AtomicBool>,
}

struct StartupState {
    future: Option<StartupFuture>,
    started: bool,
    queued: usize,
    outcome: Option<StartupOutcome>,
    waiters: Vec<(u64, Waker)>,
    next_waiter: u64,
}

impl StartupState {
    fn register(&mut self, id: &mut Option<u64>, waker: Waker) -> Option<Waker> {
        let id = *id.get_or_insert_with(|| {
            let id = self.next_waiter;
            self.next_waiter = self
                .next_waiter
                .checked_add(1)
                .expect("startup waiter limit");
            id
        });
        if let Some((_, previous)) = self.waiters.iter_mut().find(|(key, _)| *key == id) {
            Some(std::mem::replace(previous, waker))
        } else {
            self.waiters.push((id, waker));
            None
        }
    }
}

impl StartupHooks {
    fn new(hooks: Vec<StartupHook>) -> Self {
        let queued = hooks.len();
        let stopped = Arc::new(AtomicBool::new(false));
        let drain = StartupHookDrain {
            hooks: hooks.into_iter(),
            pending: None,
        };
        Self {
            state: parking_lot::Mutex::new(StartupState {
                future: Some(Box::pin(drain.run(Arc::clone(&stopped)))),
                started: false,
                queued,
                outcome: None,
                waiters: Vec::new(),
                next_waiter: 0,
            }),
            stopped,
        }
    }

    fn run(&self) -> StartupRun<'_> {
        StartupRun {
            hooks: self,
            owner: false,
            waiter: None,
        }
    }

    fn pending_count(&self) -> usize {
        let state = self.state.lock();
        if state.started { 0 } else { state.queued }
    }

    fn is_complete(&self) -> bool {
        self.state.lock().outcome.is_some()
    }

    fn needs_stop(&self) -> bool {
        let state = self.state.lock();
        state.queued != 0 && state.outcome.is_none()
    }

    fn complete(&self, future: StartupFuture, mut outcome: StartupOutcome) {
        // Drop pending and unstarted user code before publishing readiness or
        // waking a shutdown owner that may now release acquired resources.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(future))).is_err() {
            outcome = StartupOutcome::Aborted(StartupHookError::new(
                "startup hook panicked during future destruction",
            ));
        }
        let waiters = {
            let mut state = self.state.lock();
            if self.stopped.load(Ordering::Acquire) && outcome.can_proceed() {
                outcome = interrupted_startup();
            }
            state.outcome = Some(outcome);
            std::mem::take(&mut state.waiters)
        };
        for (_, waiter) in waiters {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| waiter.wake_by_ref()));
            drop_startup_waker(Some(waiter));
        }
    }

    fn interrupt(&self) {
        let future = {
            let mut state = self.state.lock();
            self.stopped.store(true, Ordering::Release);
            state.started = true;
            state.future.take()
        };
        if let Some(future) = future {
            self.complete(future, interrupted_startup());
        }
    }

    async fn stop(&self) {
        self.interrupt();
        let _ = self.run().await;
    }
}

fn drop_startup_waker(waker: Option<Waker>) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(waker)));
}

/// A controller may discard a transferred callback without invoking it. Its
/// ownership still ends startup before releasing any reserved lifespan slot.
struct TransferredStartup(Arc<StartupHooks>);

impl TransferredStartup {
    fn stop(&self) -> Arc<StartupHooks> {
        self.0.interrupt();
        Arc::clone(&self.0)
    }
}

impl Drop for TransferredStartup {
    fn drop(&mut self) {
        self.0.interrupt();
    }
}

/// Only the first caller polls startup work; repeat callers wait for the same
/// retained outcome. Dropping a waiter does not cancel the acquisition owner.
struct StartupRun<'a> {
    hooks: &'a StartupHooks,
    owner: bool,
    waiter: Option<u64>,
}

impl Future for StartupRun<'_> {
    type Output = StartupOutcome;

    fn poll(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let waker = task.waker().clone();
        let (future, previous_waker) = {
            let mut state = this.hooks.state.lock();
            if let Some(outcome) = &state.outcome {
                return Poll::Ready(outcome.clone());
            }
            let previous_waker = state.register(&mut this.waiter, waker);
            if !state.started {
                state.started = true;
                this.owner = true;
            }
            let future = if this.owner {
                state.future.take()
            } else {
                None
            };
            (future, previous_waker)
        };
        drop_startup_waker(previous_waker);
        let Some(future) = future else {
            // Shutdown may currently be dropping the pending future before
            // publishing its interrupted outcome.
            return Poll::Pending;
        };
        StartupPoll {
            hooks: this.hooks,
            future: Some(future),
        }
        .poll(task)
    }
}

impl Drop for StartupRun<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.waiter {
            let waker = {
                let mut state = self.hooks.state.lock();
                state
                    .waiters
                    .iter()
                    .position(|(key, _)| *key == id)
                    .map(|index| state.waiters.swap_remove(index).1)
            };
            drop_startup_waker(waker);
        }
        if self.owner && !self.hooks.is_complete() {
            self.hooks.interrupt();
        }
    }
}

/// Never hold the startup mutex while invoking or dropping application code.
struct StartupPoll<'a> {
    hooks: &'a StartupHooks,
    future: Option<StartupFuture>,
}

impl StartupPoll<'_> {
    fn poll(mut self, task: &mut Context<'_>) -> Poll<StartupOutcome> {
        let result = self
            .future
            .as_mut()
            .expect("startup poll owns future")
            .as_mut()
            .poll(task);
        if result.is_pending() {
            let mut state = self.hooks.state.lock();
            if !self.hooks.stopped.load(Ordering::Acquire) {
                state.future = self.future.take();
                return Poll::Pending;
            }
        }
        let outcome = match result {
            Poll::Ready(outcome) => outcome,
            Poll::Pending => interrupted_startup(),
        };
        self.hooks.complete(
            self.future.take().expect("startup poll owns future"),
            outcome,
        );
        Poll::Ready(
            self.hooks
                .state
                .lock()
                .outcome
                .as_ref()
                .expect("startup completed")
                .clone(),
        )
    }
}

impl Drop for StartupPoll<'_> {
    fn drop(&mut self) {
        if let Some(future) = self.future.take() {
            self.hooks.complete(future, interrupted_startup());
        }
    }
}

/// Error returned when a startup hook fails.
#[derive(Debug, Clone)]
pub struct StartupHookError {
    /// Name of the hook that failed (if provided).
    pub hook_name: Option<String>,
    /// The underlying error message.
    pub message: String,
    /// Whether the application should abort startup.
    pub abort: bool,
}

impl StartupHookError {
    /// Create a new startup hook error.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            hook_name: None,
            message: message.into(),
            abort: true,
        }
    }

    /// Set the hook name.
    #[must_use]
    pub fn with_hook_name(mut self, name: impl Into<String>) -> Self {
        self.hook_name = Some(name.into());
        self
    }

    /// Set whether to abort startup.
    #[must_use]
    pub fn with_abort(mut self, abort: bool) -> Self {
        self.abort = abort;
        self
    }

    /// Create an error that doesn't abort startup (just logs warning).
    pub fn non_fatal(message: impl Into<String>) -> Self {
        Self {
            hook_name: None,
            message: message.into(),
            abort: false,
        }
    }
}

impl std::fmt::Display for StartupHookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(name) = &self.hook_name {
            write!(f, "Startup hook '{}' failed: {}", name, self.message)
        } else {
            write!(f, "Startup hook failed: {}", self.message)
        }
    }
}

impl std::error::Error for StartupHookError {}

/// Outcome of running all startup hooks.
#[derive(Debug, Clone)]
pub enum StartupOutcome {
    /// All hooks succeeded.
    Success,
    /// Some hooks had non-fatal errors (logged but continued).
    PartialSuccess {
        /// Number of hooks that failed with non-fatal errors.
        warnings: usize,
    },
    /// A fatal hook error aborted startup.
    Aborted(StartupHookError),
}

impl StartupOutcome {
    /// Returns true if startup can proceed (Success or PartialSuccess).
    #[must_use]
    pub fn can_proceed(&self) -> bool {
        !matches!(self, Self::Aborted(_))
    }

    /// Returns the abort error, if any.
    pub fn into_error(self) -> Option<StartupHookError> {
        match self {
            Self::Aborted(e) => Some(e),
            _ => None,
        }
    }
}

/// A boxed handler function.
///
/// The returned future may borrow the context and request for the duration of
/// the call (`BoxFuture<'a, _>`), which is what extractor-based handlers and
/// `#[get]`-style proc-macro routes need: they `await` `FromRequest` on `req`
/// and hand `ctx.cx()` to the handler.
pub type BoxHandler = Box<
    dyn for<'a> Fn(&'a RequestContext, &'a mut Request) -> BoxFuture<'a, Response> + Send + Sync,
>;

/// A boxed websocket handler function.
pub type BoxWebSocketHandler = Box<
    dyn Fn(
            &RequestContext,
            &mut Request,
            crate::websocket::WebSocket,
        ) -> std::pin::Pin<
            Box<dyn Future<Output = Result<(), crate::websocket::WebSocketError>> + Send>,
        > + Send
        + Sync,
>;

/// A registered route with its handler.
#[derive(Clone)]
pub struct RouteEntry {
    /// The HTTP method for this route.
    pub method: Method,
    /// The path pattern for this route.
    pub path: String,
    /// Optional router/OpenAPI metadata for this route.
    ///
    /// When routes are created by proc-macros, we preserve a full `fastapi_router::Route`
    /// so OpenAPI generation can use stable operation IDs, tags, parameters, etc.
    meta: Option<fastapi_router::Route>,
    /// Typed metadata generated at registration, never on the request hot path.
    openapi: RouteOpenApi,
    /// Whether this route is documented; runtime registration is independent.
    include_in_schema: bool,
    /// The handler function.
    handler: Arc<BoxHandler>,
}

/// Registration helper used by generated form routes. Prefer the model schema when
/// available, and keep Deserialize-only form handlers usable with generic metadata.
#[doc(hidden)]
pub trait FormRequestSchema {
    fn register_form(self, entry: RouteEntry, required: bool) -> RouteEntry;
}

impl<T: fastapi_openapi::JsonSchema> FormRequestSchema for &&std::marker::PhantomData<T> {
    fn register_form(self, mut entry: RouteEntry, required: bool) -> RouteEntry {
        let schema = entry.openapi.schema::<T>();
        entry.with_body_schema(schema, "application/x-www-form-urlencoded", required)
    }
}

impl<T> FormRequestSchema for &std::marker::PhantomData<T> {
    fn register_form(self, entry: RouteEntry, required: bool) -> RouteEntry {
        let schema = fastapi_openapi::Schema::object(HashMap::new(), Vec::new());
        entry.with_body_schema(schema, "application/x-www-form-urlencoded", required)
    }
}

/// Registration helper for a concrete handler's JSON success type.
///
/// Autoref selection keeps custom and non-JSON responders on their existing
/// `IntoResponse` metadata path while resolving aliases of JSON/validated values
/// and nested `Result` types without inspecting type names.
/// The schema bound belongs to the method so a JSON responder whose model lacks
/// `JsonSchema` fails to compile rather than silently selecting the fallback.
///
/// ```compile_fail
/// use fastapi_core::app::JsonResponseSchema as _;
/// use std::marker::PhantomData;
/// struct Undocumented;
/// type Reply = Result<fastapi_core::Json<Undocumented>, fastapi_core::HttpError>;
/// fn register(entry: fastapi_core::RouteEntry) {
///     (&&PhantomData::<Reply>).register_json_response(entry, 200);
/// }
/// ```
#[doc(hidden)]
pub trait JsonResponseSchema {
    type Model;

    fn register_json_response(self, entry: RouteEntry, status: u16) -> RouteEntry
    where
        Self::Model: fastapi_openapi::JsonSchema;
}

impl<T: crate::response::JsonResponsePayload> JsonResponseSchema for &&std::marker::PhantomData<T> {
    type Model = T::Model;

    fn register_json_response(self, entry: RouteEntry, status: u16) -> RouteEntry
    where
        Self::Model: fastapi_openapi::JsonSchema,
    {
        entry.response_schema::<T::Model>(status, "Successful response")
    }
}

impl<T> JsonResponseSchema for &std::marker::PhantomData<T> {
    type Model = ();

    fn register_json_response(self, entry: RouteEntry, _status: u16) -> RouteEntry {
        entry
    }
}

/// Schema-capable inputs shared by providers and aliased route extractors.
#[doc(hidden)]
pub trait ProviderParameter {
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry;
}

impl<T: fastapi_openapi::JsonSchema> ProviderParameter for crate::extract::Json<T> {
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.provider_body_schema::<T>("application/json", required, !required)
    }
}

impl<T: fastapi_openapi::JsonSchema> ProviderParameter for crate::extract::Form<T> {
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.provider_body_schema::<T>("application/x-www-form-urlencoded", required, false)
    }
}

impl ProviderParameter for crate::OAuth2PasswordRequestForm {
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.provider_body_schema::<Self>("application/x-www-form-urlencoded", required, false)
    }
}

impl ProviderParameter for crate::OAuth2PasswordRequestFormStrict {
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.provider_body_schema::<Self>("application/x-www-form-urlencoded", required, false)
    }
}

impl ProviderParameter for crate::multipart::MultipartForm {
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.provider_multipart_schema(required)
    }
}

impl ProviderParameter for crate::multipart::MultipartStream {
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.provider_multipart_schema(required)
    }
}

impl<T: fastapi_openapi::JsonSchema> ProviderParameter for crate::extract::Path<T> {
    fn register_parameter(entry: RouteEntry, _: bool) -> RouteEntry {
        entry.provider_path_schema::<T>()
    }
}

impl<T: fastapi_openapi::JsonSchema, N: crate::extract::PathName> ProviderParameter
    for crate::extract::PathParam<T, N>
{
    fn register_parameter(entry: RouteEntry, _: bool) -> RouteEntry {
        entry.provider_path_param_schema::<T, N>()
    }
}

impl<T: fastapi_openapi::JsonSchema> ProviderParameter for crate::extract::Query<T> {
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.query_schema::<T>(required)
    }
}

impl<T: fastapi_openapi::JsonSchema, N: crate::extract::QueryName> ProviderParameter
    for crate::extract::QueryParam<T, N>
{
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.query_param_schema::<T, N>(required)
    }
}

impl<T: fastapi_openapi::JsonSchema, N: crate::extract::HeaderName> ProviderParameter
    for crate::extract::NamedHeader<T, N>
{
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.header_schema::<T, N>(required)
    }
}

impl<T: fastapi_openapi::JsonSchema, N: crate::extract::HeaderName> ProviderParameter
    for crate::extract::HeaderValues<T, N>
{
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.header_schema::<Vec<T>, N>(required)
    }
}

impl<T: fastapi_openapi::JsonSchema, N: crate::extract::CookieName> ProviderParameter
    for crate::extract::Cookie<T, N>
{
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        entry.cookie_schema::<T, N>(required)
    }
}

impl<T: ProviderParameter> ProviderParameter for Option<T> {
    fn register_parameter(entry: RouteEntry, _: bool) -> RouteEntry {
        T::register_parameter(entry, false)
    }
}

impl<T: ProviderParameter> ProviderParameter for crate::extract::Valid<T> {
    fn register_parameter(entry: RouteEntry, required: bool) -> RouteEntry {
        T::register_parameter(entry, required)
    }
}

/// Prefer a known parameter contract at the provider's concrete expansion site.
/// A custom extractor or a model without JsonSchema can still resolve normally.
#[doc(hidden)]
pub trait ProviderParameterSchema {
    fn register_provider_parameter(self, entry: RouteEntry) -> RouteEntry;
}

impl<T: ProviderParameter + crate::FromRequest> ProviderParameterSchema
    for &&std::marker::PhantomData<T>
where
    T::Error: 'static,
{
    fn register_provider_parameter(self, entry: RouteEntry) -> RouteEntry {
        // Preserve the outer extractor's exact error type, including Valid and
        // Option wrappers, so exception handlers override the correct response.
        T::register_parameter(entry.validation_error_schema::<T>(), true)
    }
}

impl<T: crate::FromRequest> ProviderParameterSchema for &std::marker::PhantomData<T>
where
    T::Error: 'static,
{
    fn register_provider_parameter(self, entry: RouteEntry) -> RouteEntry {
        entry.validation_error_schema::<T>()
    }
}

/// Named provider values can deserialize without implementing JsonSchema.
/// Retain their wire presence contract while selecting a concrete model schema
/// only when the expansion site has the corresponding bound.
#[doc(hidden)]
pub trait ProviderBodyFieldSchema {
    fn register_provider_json_field(
        self,
        entry: RouteEntry,
        name: &str,
        required: bool,
    ) -> RouteEntry;
    fn register_provider_form_field(
        self,
        entry: RouteEntry,
        name: &str,
        required: bool,
    ) -> RouteEntry;

    fn register_provider_multipart_field(
        self,
        entry: RouteEntry,
        name: &str,
        required: bool,
    ) -> RouteEntry;

    fn register_provider_multipart_model(
        self,
        entry: RouteEntry,
        files: &[(&str, bool, bool)],
    ) -> RouteEntry;
}

impl<T: fastapi_openapi::JsonSchema> ProviderBodyFieldSchema for &&std::marker::PhantomData<T> {
    fn register_provider_json_field(
        self,
        entry: RouteEntry,
        name: &str,
        required: bool,
    ) -> RouteEntry {
        entry.provider_json_body_field_schema::<T>(name, required)
    }

    fn register_provider_form_field(
        self,
        entry: RouteEntry,
        name: &str,
        required: bool,
    ) -> RouteEntry {
        entry.provider_form_field_schema::<T>(name, required)
    }

    fn register_provider_multipart_field(
        self,
        mut entry: RouteEntry,
        name: &str,
        required: bool,
    ) -> RouteEntry {
        let schema = entry.openapi.schema::<T>();
        entry.with_provider_multipart_field(schema, name, required)
    }

    fn register_provider_multipart_model(
        self,
        mut entry: RouteEntry,
        files: &[(&str, bool, bool)],
    ) -> RouteEntry {
        let model = entry.multipart_text_model::<T>();
        entry.with_provider_files(model, files, true)
    }
}

impl<T> ProviderBodyFieldSchema for &std::marker::PhantomData<T> {
    fn register_provider_json_field(
        self,
        entry: RouteEntry,
        name: &str,
        required: bool,
    ) -> RouteEntry {
        entry.with_provider_json_field_schema(
            fastapi_openapi::Schema::Boolean(true),
            name,
            required,
        )
    }

    fn register_provider_form_field(
        self,
        entry: RouteEntry,
        name: &str,
        required: bool,
    ) -> RouteEntry {
        entry.with_provider_form_field_schema(
            fastapi_openapi::Schema::Boolean(true),
            name,
            required,
        )
    }

    fn register_provider_multipart_field(
        self,
        entry: RouteEntry,
        name: &str,
        required: bool,
    ) -> RouteEntry {
        entry.with_provider_multipart_field(fastapi_openapi::Schema::Boolean(true), name, required)
    }

    fn register_provider_multipart_model(
        self,
        entry: RouteEntry,
        files: &[(&str, bool, bool)],
    ) -> RouteEntry {
        // A deserializable model may not expose its text properties.
        entry.provider_files_schema(files, true)
    }
}

#[derive(Clone, Default)]
struct RouteOpenApi {
    success_response: Option<(StatusCode, fastapi_openapi::Response)>,
    schemas: HashMap<String, fastapi_openapi::Schema>,
    request_body: Option<fastapi_openapi::RequestBody>,
    /// Whole-body provider inputs constrain the same bytes as the handler.
    /// Store them separately so later handler metadata cannot overwrite them.
    provider_bodies: Vec<fastapi_openapi::RequestBody>,
    responses: HashMap<String, fastapi_openapi::Response>,
    validation_error_types: Vec<TypeId>,
    parameters: Vec<fastapi_openapi::Parameter>,
    pagination: bool,
    visited_providers: HashSet<(TypeId, bool)>,
    /// Error type currently propagated through the provider graph, and whether
    /// every conversion from that point to the route preserves its identity.
    provider_error: Option<(TypeId, bool)>,
    path_schemas: HashMap<String, fastapi_openapi::Schema>,
    /// Resolve grouped inputs after router prefixes and dependencies are final.
    path_models: Vec<fastapi_openapi::Schema>,
    required_path_parameters: HashSet<String>,
    bound_path_parameters: HashSet<String>,
    binds_all_path_parameters: bool,
    security: Vec<fn(&StateContainer) -> Option<fastapi_openapi::SecurityMetadata>>,
    security_schemes: HashMap<String, fastapi_openapi::SecurityScheme>,
}

/// Reject incompatible component aliases instead of publishing another model's contract.
fn insert_openapi_schema(
    schemas: &mut HashMap<String, fastapi_openapi::Schema>,
    name: String,
    schema: fastapi_openapi::Schema,
) {
    if let Some(existing) = schemas.get(&name) {
        assert_eq!(
            serde_json::to_value(existing).expect("OpenAPI schema must serialize"),
            serde_json::to_value(&schema).expect("OpenAPI schema must serialize"),
            "conflicting OpenAPI schema component {name}"
        );
    } else {
        schemas.insert(name, schema);
    }
}

impl RouteOpenApi {
    fn request_body_with_providers(
        &self,
        declared: Option<&fastapi_openapi::RequestBody>,
    ) -> Option<fastapi_openapi::RequestBody> {
        fastapi_openapi::combine_request_body_constraints(
            self.request_body
                .as_ref()
                .or(declared)
                .into_iter()
                .chain(&self.provider_bodies),
        )
    }

    /// URL parameters are text; absence-only schema null unions do not apply.
    fn parameter_schema(mut schema: fastapi_openapi::Schema) -> fastapi_openapi::Schema {
        while let fastapi_openapi::Schema::AnyOf(union) = &schema {
            if union.any_of.len() != 2
                || !matches!(&union.any_of[1], fastapi_openapi::Schema::Primitive(primitive)
                    if matches!(primitive.schema_type, fastapi_openapi::SchemaType::Null))
            {
                break;
            }
            schema = union.any_of[0].clone();
        }
        if let fastapi_openapi::Schema::Primitive(primitive) = &mut schema {
            primitive.nullable = false;
        }
        schema
    }

    fn parameter_default(schema: &fastapi_openapi::Schema) -> Option<&serde_json::Value> {
        match schema {
            fastapi_openapi::Schema::Raw(object) => object.get("default"),
            fastapi_openapi::Schema::WithDefinitions(document) => {
                Self::parameter_default(&document.schema)
            }
            _ => None,
        }
    }

    fn clear_parameter_default(schema: &mut fastapi_openapi::Schema) {
        match schema {
            fastapi_openapi::Schema::Raw(object) => {
                object.remove("default");
            }
            fastapi_openapi::Schema::WithDefinitions(document) => {
                Self::clear_parameter_default(&mut document.schema);
            }
            _ => {}
        }
    }

    /// Keep recursive references in the document's shared component namespace.
    fn inline_schema<T: fastapi_openapi::JsonSchema>(&mut self) -> fastapi_openapi::Schema {
        self.inline_schema_for::<T>(fastapi_openapi::SchemaMode::Input)
    }

    fn inline_schema_for<T: fastapi_openapi::JsonSchema>(
        &mut self,
        mode: fastapi_openapi::SchemaMode,
    ) -> fastapi_openapi::Schema {
        let generator = fastapi_openapi::SchemaGenerator::for_openapi_mode(mode);
        let schema = generator.subschema::<T>();
        for (name, definition) in generator.into_schemas() {
            insert_openapi_schema(&mut self.schemas, name, definition);
        }
        schema
    }

    fn schema<T: fastapi_openapi::JsonSchema>(&mut self) -> fastapi_openapi::Schema {
        self.schema_for::<T>(fastapi_openapi::SchemaMode::Input)
    }

    fn schema_for<T: fastapi_openapi::JsonSchema>(
        &mut self,
        mode: fastapi_openapi::SchemaMode,
    ) -> fastapi_openapi::Schema {
        let schema = self.inline_schema_for::<T>(mode);
        if let Some(name) = T::schema_name() {
            // Symmetric models keep their existing component names. A distinct
            // serialization contract must not overwrite the request model,
            // even when the two directions occur on different routes.
            let name = if mode == fastapi_openapi::SchemaMode::Output {
                let input = fastapi_openapi::SchemaGenerator::for_openapi_mode(
                    fastapi_openapi::SchemaMode::Input,
                )
                .subschema::<T>();
                if serde_json::to_value(&input).expect("OpenAPI schema must serialize")
                    == serde_json::to_value(&schema).expect("OpenAPI schema must serialize")
                {
                    name.to_string()
                } else {
                    format!("{name}-Output")
                }
            } else {
                name.to_string()
            };
            insert_openapi_schema(&mut self.schemas, name.clone(), schema);
            fastapi_openapi::Schema::reference(&name)
        } else {
            schema
        }
    }

    fn apply(
        &self,
        operation: &mut fastapi_openapi::Operation,
        route: &fastapi_router::Route,
        handlers: &ExceptionHandlers,
        state: &StateContainer,
    ) {
        operation.request_body = self.request_body_with_providers(operation.request_body.as_ref());
        operation.responses.extend(self.responses.clone());
        if self
            .validation_error_types
            .iter()
            .any(|error| !handlers.has_custom_handler(*error))
            && !["422", "4XX", "default"]
                .iter()
                .any(|key| operation.responses.contains_key(*key))
        {
            use fastapi_openapi::JsonSchema as _;
            operation.responses.insert(
                "422".into(),
                fastapi_openapi::Response {
                    description: "Validation Error".into(),
                    content: HashMap::from([(
                        "application/json".into(),
                        fastapi_openapi::MediaType {
                            schema: Some(crate::ValidationErrors::schema()),
                            example: None,
                        },
                    )]),
                },
            );
        }
        self.apply_path_schemas(operation, route);
        // A route and several providers may read the same wire value. OpenAPI
        // identifies parameters by (name, location); header names ignore case.
        let pagination = self.pagination.then(|| {
            state
                .get_ref::<crate::PaginationConfig>()
                .copied()
                .unwrap_or_default()
                .parameters()
        });
        for parameter in pagination.iter().flatten().chain(&self.parameters) {
            let previous = operation.parameters.iter_mut().find(|existing| {
                std::mem::discriminant(&existing.location) == std::mem::discriminant(&parameter.location)
                    && if matches!(parameter.location, fastapi_openapi::ParameterLocation::Header) {
                        existing.name.eq_ignore_ascii_case(&parameter.name)
                    } else {
                        existing.name == parameter.name
                    }
            });
            if let Some(previous) = previous {
                let shared_default = previous
                    .schema
                    .as_ref()
                    .and_then(Self::parameter_default)
                    .zip(parameter.schema.as_ref().and_then(Self::parameter_default))
                    .is_some_and(|(left, right)| left == right);
                previous.required |= parameter.required;
                // One wire value can feed several independently defaulted
                // arguments. Only describe a default they all agree on; an
                // absent annotation may represent a dynamic default or None.
                if (previous.required || !shared_default)
                    && let Some(schema) = &mut previous.schema
                {
                    Self::clear_parameter_default(schema);
                }
            } else {
                operation.parameters.push(parameter.clone());
            }
        }
    }

    fn apply_path_schemas(
        &self,
        operation: &mut fastapi_openapi::Operation,
        route: &fastapi_router::Route,
    ) {
        for parameter in &mut operation.parameters {
            if !matches!(parameter.location, fastapi_openapi::ParameterLocation::Path) {
                continue;
            }
            let Some((index, capture)) = route
                .path_params
                .iter()
                .enumerate()
                .find(|(_, capture)| capture.name == parameter.name)
            else {
                continue;
            };
            // Router converters remain authoritative: requests are matched
            // against them before any handler or provider can run.
            if !matches!(
                capture.converter,
                fastapi_router::Converter::Str | fastapi_router::Converter::Path
            ) {
                continue;
            }
            for model in &self.path_models {
                let schema = match model {
                    fastapi_openapi::Schema::Object(object) => object.properties.get(&capture.name),
                    fastapi_openapi::Schema::Tuple(tuple) => tuple.prefix_items.get(index),
                    _ if index == 0 => Some(model),
                    _ => None,
                };
                if let Some(schema) = schema {
                    parameter.schema = Some(Self::parameter_schema(schema.clone()));
                }
            }
            if let Some(schema) = self.path_schemas.get(&capture.name) {
                parameter.schema = Some(schema.clone());
            }
        }
    }

    fn apply_security(
        security: &[fastapi_openapi::SecurityMetadata],
        operation: &mut fastapi_openapi::Operation,
    ) {
        if security.is_empty() {
            return;
        }
        let mut required = fastapi_openapi::SecurityRequirement::new();
        for metadata in security.iter().filter(|metadata| metadata.required) {
            let scopes = required.entry(metadata.name.clone()).or_default();
            for scope in &metadata.scopes {
                if !scopes.contains(scope) {
                    scopes.push(scope.clone());
                }
            }
        }
        if !required.is_empty() {
            if operation.security.is_empty() {
                operation.security.push(required);
            } else {
                for alternative in &mut operation.security {
                    for (name, required_scopes) in &required {
                        let scopes = alternative.entry(name.clone()).or_default();
                        for scope in required_scopes {
                            if !scopes.contains(scope) {
                                scopes.push(scope.clone());
                            }
                        }
                    }
                }
            }
        } else if operation.security.is_empty() {
            // Optional extractors cannot restrict admission. Each scheme is an
            // alternative to anonymous access, not another mandatory credential.
            operation
                .security
                .push(fastapi_openapi::SecurityRequirement::new());
            for metadata in security {
                let alternative = fastapi_openapi::SecurityRequirement::from([(
                    metadata.name.clone(),
                    metadata.scopes.clone(),
                )]);
                if !operation.security.contains(&alternative) {
                    operation.security.push(alternative);
                }
            }
        }
    }
}

impl RouteEntry {
    /// Creates a new route entry from a handler whose future is `'static`
    /// (it does not borrow the context or request beyond the call).
    ///
    /// Plain `fn(&RequestContext, &mut Request) -> Ready<Response>` handlers and
    /// `async fn` handlers that clone what they need fit here. Handlers that must
    /// borrow `ctx`/`req` across an `.await` use [`RouteEntry::new_boxed`].
    pub fn new<H, Fut, R>(method: Method, path: impl Into<String>, handler: H) -> Self
    where
        H: Fn(&RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: crate::IntoResponse + 'static,
    {
        Self::new_boxed(method, path, move |ctx, req| {
            let fut = handler(ctx, req);
            Box::pin(async move { fut.await.into_response_with_context(ctx, req) })
                as BoxFuture<'_, Response>
        })
        .return_type::<R>()
    }

    /// Creates a new route entry from a handler that returns a [`BoxFuture`]
    /// borrowing the context and request for the call's duration.
    ///
    /// This is the general form: extractor-based handlers `await` `FromRequest`
    /// on `req` and pass `ctx.cx()` through, so their futures are tied to the
    /// call. `#[get]`-style proc-macro routes are built this way via
    /// [`RouteEntry::from_route`].
    pub fn new_boxed<H>(method: Method, path: impl Into<String>, handler: H) -> Self
    where
        H: for<'a> Fn(&'a RequestContext, &'a mut Request) -> BoxFuture<'a, Response>
            + Send
            + Sync
            + 'static,
    {
        let handler: BoxHandler = Box::new(handler);
        Self {
            method,
            path: path.into(),
            meta: None,
            openapi: RouteOpenApi::default(),
            include_in_schema: true,
            handler: Arc::new(handler),
        }
    }

    /// Creates a new route entry from a `fastapi_router::Route` metadata object.
    ///
    /// This is the constructor proc-macro generated routes use, since it preserves
    /// OpenAPI metadata (operation_id, tags, request body, etc). The handler has
    /// the borrowing form of [`RouteEntry::new_boxed`].
    pub fn from_route<H>(route: fastapi_router::Route, handler: H) -> Self
    where
        H: for<'a> Fn(&'a RequestContext, &'a mut Request) -> BoxFuture<'a, Response>
            + Send
            + Sync
            + 'static,
    {
        let method = route.method;
        let path = route.path.clone();
        let mut entry = Self::new_boxed(method, path, handler);
        entry.meta = Some(route);
        entry
    }

    /// Returns the preserved route metadata, if any.
    pub fn route_meta(&self) -> Option<&fastapi_router::Route> {
        self.meta.as_ref()
    }

    /// Sets whether this route appears in OpenAPI without changing its availability.
    #[must_use]
    pub fn include_in_schema(mut self, include: bool) -> Self {
        self.include_in_schema = include;
        self
    }

    /// Returns whether this route is included in OpenAPI documentation.
    #[must_use]
    pub fn is_in_schema(&self) -> bool {
        self.include_in_schema
    }

    /// Apply router defaults while retaining the handler's typed OpenAPI metadata.
    pub(crate) fn configure_router(
        mut self,
        path: String,
        tags: Vec<String>,
        deprecated: bool,
        responses: HashMap<u16, crate::api_router::ResponseDef>,
        dependencies: Vec<crate::api_router::RouterDependency>,
    ) -> Self {
        let mut route = self
            .meta
            .take()
            .unwrap_or_else(|| Route::new(self.method, &path));
        let mut path_params = Route::new(self.method, &path).path_params;
        for parameter in &mut path_params {
            if let Some(original) = route.path_params.iter().find(|p| p.name == parameter.name) {
                *parameter = original.clone();
            }
        }
        route.path.clone_from(&path);
        route.path_params = path_params;
        route.tags = tags;
        route.deprecated = deprecated;
        self.path = path;

        for (status, definition) in responses {
            // Explicit route responses, including typed macro metadata, win over defaults.
            if route
                .responses
                .iter()
                .any(|response| response.status == status)
            {
                continue;
            }
            self.openapi
                .responses
                .entry(status.to_string())
                .or_insert_with(|| {
                    let mut content = HashMap::new();
                    if definition.content_type.is_some() || definition.example.is_some() {
                        content.insert(
                            definition
                                .content_type
                                .unwrap_or_else(|| "application/json".to_string()),
                            fastapi_openapi::MediaType {
                                schema: None,
                                example: definition.example,
                            },
                        );
                    }
                    fastapi_openapi::Response {
                        description: definition.description,
                        content,
                    }
                });
        }
        self.meta = Some(route);

        self.prepend_dependencies(dependencies)
    }

    /// Share runtime guards and their typed metadata across router/app defaults.
    pub(crate) fn prepend_dependencies(
        mut self,
        dependencies: Vec<crate::api_router::RouterDependency>,
    ) -> Self {
        if !dependencies.is_empty() {
            for dependency in &dependencies {
                self = dependency.configure_route(self);
            }
            let handler = self.handler;
            let dependencies = Arc::new(dependencies);
            self.handler = Arc::new(Box::new(move |ctx, req| {
                let handler = Arc::clone(&handler);
                let dependencies = Arc::clone(&dependencies);
                Box::pin(async move {
                    for dependency in dependencies.iter() {
                        if let Err(response) = dependency.execute(ctx, req).await {
                            return response;
                        }
                    }
                    handler(ctx, req).await
                })
            }));
        }
        self
    }

    /// Describe a typed JSON request body and register its named model, if any.
    /// Requiredness controls body presence without changing the model's accepted values.
    #[must_use]
    pub fn request_schema<T: fastapi_openapi::JsonSchema>(mut self, required: bool) -> Self {
        let schema = self.openapi.schema::<T>();
        self.with_body_schema(schema, "application/json", required)
    }

    /// Describe an optional JSON extractor, which accepts absence and JSON null.
    #[doc(hidden)]
    #[must_use]
    pub fn optional_json_request_schema<T: fastapi_openapi::JsonSchema>(mut self) -> Self {
        let schema = self.openapi.schema::<T>().nullable();
        self.with_body_schema(schema, "application/json", false)
    }

    fn provider_body_schema<T: fastapi_openapi::JsonSchema>(
        mut self,
        media_type: &str,
        required: bool,
        nullable: bool,
    ) -> Self {
        let schema = self.openapi.schema::<T>();
        let schema = if nullable { schema.nullable() } else { schema };
        self.with_provider_body_schema(schema, media_type, required)
    }

    fn with_provider_body_schema(
        mut self,
        schema: fastapi_openapi::Schema,
        media_type: &str,
        required: bool,
    ) -> Self {
        self.openapi
            .provider_bodies
            .push(fastapi_openapi::RequestBody {
                required,
                content: HashMap::from([(
                    media_type.to_owned(),
                    fastapi_openapi::MediaType {
                        schema: Some(schema),
                        example: None,
                    },
                )]),
                description: None,
            });
        self
    }

    fn provider_multipart_schema(self, required: bool) -> Self {
        self.with_provider_body_schema(
            fastapi_openapi::Schema::object(HashMap::new(), Vec::new()),
            "multipart/form-data",
            required,
        )
    }

    /// Describe files consumed by a provider without replacing handler fields.
    #[doc(hidden)]
    #[must_use]
    pub fn provider_files_schema(self, files: &[(&str, bool, bool)], required: bool) -> Self {
        self.with_provider_files(fastapi_openapi::ObjectSchema::default(), files, required)
    }

    fn with_provider_files(
        mut self,
        model: fastapi_openapi::ObjectSchema,
        files: &[(&str, bool, bool)],
        required: bool,
    ) -> Self {
        let schema = self.multipart_object(model, files);
        // A provider can convert rejections. Advertise a validation response
        // only when its error survives the entire dependency graph.
        self.record_validation_error(TypeId::of::<crate::MultipartInputError>());
        self.with_provider_body_schema(schema, "multipart/form-data", required)
    }

    fn with_provider_multipart_field(
        mut self,
        schema: fastapi_openapi::Schema,
        name: &str,
        required: bool,
    ) -> Self {
        self.record_validation_error(TypeId::of::<crate::FormExtractError>());
        self.with_provider_body_field_schema(schema, name, "multipart/form-data", required)
    }

    /// Describe a named JSON field consumed by a generated function provider.
    /// Its object constraint composes with every other consumer of the body.
    #[doc(hidden)]
    #[must_use]
    pub fn provider_json_body_field_schema<T: fastapi_openapi::JsonSchema>(
        mut self,
        name: &str,
        required: bool,
    ) -> Self {
        let schema = self.openapi.schema::<T>();
        self.with_provider_json_field_schema(schema, name, required)
    }

    fn with_provider_json_field_schema(
        mut self,
        schema: fastapi_openapi::Schema,
        name: &str,
        required: bool,
    ) -> Self {
        self.record_validation_error(TypeId::of::<crate::extract::JsonExtractError>());
        self.record_validation_error(TypeId::of::<crate::ValidationErrors>());
        let schema = if required { schema } else { schema.nullable() };
        self.with_provider_body_field_schema(schema, name, "application/json", required)
    }

    /// Describe a named URL-encoded field consumed by a function provider.
    #[doc(hidden)]
    #[must_use]
    pub fn provider_form_field_schema<T: fastapi_openapi::JsonSchema>(
        mut self,
        name: &str,
        required: bool,
    ) -> Self {
        let schema = self.openapi.schema::<T>();
        self.with_provider_form_field_schema(schema, name, required)
    }

    fn with_provider_form_field_schema(
        mut self,
        schema: fastapi_openapi::Schema,
        name: &str,
        required: bool,
    ) -> Self {
        self.record_validation_error(TypeId::of::<crate::extract::FormExtractError>());
        self.with_provider_body_field_schema(
            schema,
            name,
            "application/x-www-form-urlencoded",
            required,
        )
    }

    fn with_provider_body_field_schema(
        self,
        schema: fastapi_openapi::Schema,
        name: &str,
        media_type: &str,
        required: bool,
    ) -> Self {
        let properties = HashMap::from([(name.to_owned(), schema)]);
        let required_fields = if required {
            vec![name.to_owned()]
        } else {
            Vec::new()
        };
        self.with_provider_body_schema(
            fastapi_openapi::Schema::object(properties, required_fields),
            media_type,
            required,
        )
    }

    /// Add a named parameter to a combined JSON request body.
    ///
    /// Each model retains its input schema and shared component definitions.
    /// Optional parameters may be absent or null. The body itself is required
    /// when any parameter is required. Do not combine with a whole-body schema.
    #[must_use]
    pub fn json_body_field_schema<T: fastapi_openapi::JsonSchema>(
        mut self,
        name: &str,
        required: bool,
    ) -> Self {
        self.add_body_field::<T>(name, "application/json", required, !required);

        // Supplied optional fields can still fail. Register the exact errors
        // emitted by the shared parser and field conversions, so app exception
        // handlers can replace their default 422 response metadata.
        for error in [
            TypeId::of::<crate::extract::JsonExtractError>(),
            TypeId::of::<crate::ValidationErrors>(),
        ] {
            if !self.openapi.validation_error_types.contains(&error) {
                self.openapi.validation_error_types.push(error);
            }
        }
        self
    }

    /// Describe one named form parameter alongside other text fields or uploads.
    #[doc(hidden)]
    #[must_use]
    pub fn form_field_schema<T: fastapi_openapi::JsonSchema>(
        mut self,
        name: &str,
        media_type: &str,
        required: bool,
    ) -> Self {
        self.add_body_field::<T>(name, media_type, required, false);
        let error = TypeId::of::<crate::extract::FormExtractError>();
        if !self.openapi.validation_error_types.contains(&error) {
            self.openapi.validation_error_types.push(error);
        }
        self
    }

    fn add_body_field<T: fastapi_openapi::JsonSchema>(
        &mut self,
        name: &str,
        media_type: &str,
        required: bool,
        nullable: bool,
    ) {
        use fastapi_openapi::{MediaType, RequestBody, Schema};

        let schema = self.openapi.schema::<T>();
        let schema = if nullable { schema.nullable() } else { schema };
        let body = self
            .openapi
            .request_body
            .get_or_insert_with(|| RequestBody {
                required: false,
                content: HashMap::from([(
                    media_type.to_owned(),
                    MediaType {
                        schema: Some(Schema::Object(fastapi_openapi::ObjectSchema::default())),
                        example: None,
                    },
                )]),
                description: None,
            });
        let Some(MediaType {
            schema: Some(Schema::Object(fields)),
            ..
        }) = body.content.get_mut(media_type)
        else {
            panic!("named body fields require an object request schema");
        };
        assert!(
            !fields.properties.contains_key(name),
            "duplicate body parameter '{name}'"
        );
        fields.properties.insert(
            name.to_owned(),
            schema,
        );
        if required {
            fields.required.push(name.to_owned());
            body.required = true;
        }
    }

    /// Describe multipart file fields by name, cardinality and requiredness.
    /// An empty field list describes a raw multipart form.
    #[must_use]
    pub fn multipart_schema(self, fields: &[(&str, bool, bool)], body_required: bool) -> Self {
        self.multipart_object_schema(
            fastapi_openapi::ObjectSchema::default(),
            fields,
            body_required,
        )
    }

    /// Describe the named file fields and the flattened input properties of one text form model.
    #[must_use]
    pub fn multipart_form_schema<T: fastapi_openapi::JsonSchema>(
        mut self,
        files: &[(&str, bool, bool)],
    ) -> Self {
        let model = self.multipart_text_model::<T>();
        self.multipart_object_schema(model, files, true)
    }

    fn multipart_text_model<T: fastapi_openapi::JsonSchema>(
        &mut self,
    ) -> fastapi_openapi::ObjectSchema {
        let fastapi_openapi::Schema::Object(model) = self.openapi.inline_schema::<T>() else {
            panic!("a multipart Form model must have an object input schema");
        };
        model
    }

    fn multipart_object_schema(
        mut self,
        model: fastapi_openapi::ObjectSchema,
        fields: &[(&str, bool, bool)],
        body_required: bool,
    ) -> Self {
        let schema = self.multipart_object(model, fields);
        self.with_body_schema(schema, "multipart/form-data", body_required)
    }

    fn multipart_object(
        &mut self,
        mut model: fastapi_openapi::ObjectSchema,
        fields: &[(&str, bool, bool)],
    ) -> fastapi_openapi::Schema {
        use fastapi_openapi::Schema;
        for &(name, multiple, mandatory) in fields {
            assert!(
                !model.properties.contains_key(name),
                "multipart field '{name}' is declared as both a file and a text property"
            );
            let file = Schema::string().with_format("binary");
            model.properties.insert(
                name.to_owned(),
                if multiple { Schema::array(file) } else { file },
            );
            if mandatory {
                model.required.push(name.to_owned());
            }
        }
        if !fields.is_empty() {
            self.record_validation_error(TypeId::of::<crate::multipart::FileFieldError>());
        }
        Schema::Object(model)
    }

    fn with_body_schema(
        mut self,
        schema: fastapi_openapi::Schema,
        media_type: &str,
        required: bool,
    ) -> Self {
        self.openapi.request_body = Some(fastapi_openapi::RequestBody {
            required,
            content: HashMap::from([(
                media_type.to_owned(),
                fastapi_openapi::MediaType {
                    schema: Some(schema),
                    example: None,
                },
            )]),
            description: None,
        });
        self
    }

    /// Infer a fixed status and media type from the handler's successful return value.
    #[must_use]
    pub fn return_type<R: crate::IntoResponse>(mut self) -> Self {
        self.openapi.success_response = R::openapi_success_response();
        self
    }

    /// Record a route macro's default status after its return-type metadata.
    /// Runtime conversion uses `IntoResponse::into_response_with_status`.
    #[doc(hidden)]
    #[must_use]
    pub fn default_response_status_schema(mut self, status: StatusCode) -> Self {
        let (_, mut response) = self.openapi.success_response.take().unwrap_or_else(|| {
            (
                status,
                fastapi_openapi::Response {
                    description: "Successful response".into(),
                    content: HashMap::new(),
                },
            )
        });
        if !status.allows_body() {
            response.content.clear();
        }
        response.description = status.canonical_reason().to_string();
        self.openapi.success_response = Some((status, response));
        self
    }

    /// Describe a typed JSON response using its serialization schema,
    /// preserving its status and description. A model whose output differs
    /// from its input uses a separate output component.
    #[must_use]
    pub fn response_schema<T: fastapi_openapi::JsonSchema>(
        mut self,
        status: u16,
        description: impl Into<String>,
    ) -> Self {
        let content = if StatusCode::from_u16(status).allows_body() {
            let schema = self
                .openapi
                .schema_for::<T>(fastapi_openapi::SchemaMode::Output);
            HashMap::from([(
                "application/json".to_string(),
                fastapi_openapi::MediaType {
                    schema: Some(schema),
                    example: None,
                },
            )])
        } else {
            HashMap::new()
        };
        self.openapi.responses.insert(
            status.to_string(),
            fastapi_openapi::Response {
                description: description.into(),
                content,
            },
        );
        self
    }

    /// Describe unconverted path parameters using their handler types.
    ///
    /// Scalars describe the first supplied name, matching `Path<T>` extraction.
    /// Object schemas describe matching fields by their serialized names. Explicit
    /// integer, float and UUID converters retain their authoritative schemas.
    #[must_use]
    pub fn path_schema<T: fastapi_openapi::JsonSchema>(mut self, names: &[&str]) -> Self {
        let schema = RouteOpenApi::parameter_schema(self.openapi.inline_schema::<T>());
        for (index, name) in names.iter().enumerate() {
            let field_schema = match &schema {
                fastapi_openapi::Schema::Object(object) => {
                    let Some(field) = object.properties.get(*name) else {
                        continue;
                    };
                    field.clone()
                }
                _ if index == 0 => schema.clone(),
                _ => continue,
            };
            self.openapi.path_schemas.insert(
                (*name).to_owned(),
                RouteOpenApi::parameter_schema(field_schema),
            );
        }
        self
    }

    /// Describe a grouped path input using the finalized router capture order.
    /// This also supports aliases and inputs reached through dependency graphs.
    #[doc(hidden)]
    #[must_use]
    pub fn provider_path_schema<T: fastapi_openapi::JsonSchema>(mut self) -> Self {
        let schema = RouteOpenApi::parameter_schema(self.openapi.inline_schema::<T>());
        self.openapi.path_models.push(schema);
        self.bind_all_path_parameters()
    }

    /// Describe one named path input, including a capture in a router prefix.
    #[doc(hidden)]
    #[must_use]
    pub fn provider_path_param_schema<
        T: fastapi_openapi::JsonSchema,
        N: crate::extract::PathName,
    >(
        mut self,
    ) -> Self {
        let schema = RouteOpenApi::parameter_schema(self.openapi.inline_schema::<T>());
        self.openapi.path_schemas.insert(N::NAME.to_owned(), schema);
        self.bind_path_parameters(&[N::NAME])
    }

    /// Require generated captures to be consumed by a handler or dependency.
    /// Validation runs after router and application dependencies are attached.
    #[doc(hidden)]
    #[must_use]
    pub fn require_path_parameters(mut self, names: &[&str]) -> Self {
        self.openapi
            .required_path_parameters
            .extend(names.iter().map(|name| (*name).to_owned()));
        self
    }

    /// Register named path inputs independently of their schema availability.
    #[doc(hidden)]
    #[must_use]
    pub fn bind_path_parameters(mut self, names: &[&str]) -> Self {
        self.openapi
            .bound_path_parameters
            .extend(names.iter().map(|name| (*name).to_owned()));
        self
    }

    /// Register a grouped path extractor, including a Deserialize-only model.
    #[doc(hidden)]
    #[must_use]
    pub fn bind_all_path_parameters(mut self) -> Self {
        self.openapi.binds_all_path_parameters = true;
        self
    }

    /// Include authentication and transitive dependency parameter metadata for an extractor.
    #[must_use]
    pub fn extractor_schema<T: crate::FromRequest>(self) -> Self
    where
        T::Error: 'static,
    {
        self.security_schema::<T>().dependency_input_schema::<T>()
    }

    /// Follow one input's dependency metadata without mistaking an inner error
    /// for the outer extractor's response after an error-type conversion.
    #[doc(hidden)]
    #[must_use]
    pub fn dependency_input_schema<T: crate::FromRequest>(mut self) -> Self
    where
        T::Error: 'static,
    {
        let previous = self.openapi.provider_error;
        let error = TypeId::of::<T::Error>();
        let visible = previous.is_none_or(|(outer, visible)| visible && outer == error);
        self.openapi.provider_error = Some((error, visible));
        let mut entry = T::register_dependency_inputs(self);
        entry.openapi.provider_error = previous;
        entry
    }

    pub(crate) fn visit_provider<T: 'static, E: 'static>(
        mut self,
        register: fn(Self) -> Self,
    ) -> Self {
        let previous = self.openapi.provider_error;
        let error = TypeId::of::<E>();
        let visible = previous.is_none_or(|(outer, visible)| visible && outer == error);
        // A provider reached through a converted error still contributes its
        // input shapes. A later identity path must also visit its error contract.
        if self
            .openapi
            .visited_providers
            .insert((TypeId::of::<T>(), visible))
        {
            self.openapi.provider_error = Some((error, visible));
            let mut entry = register(self);
            entry.openapi.provider_error = previous;
            entry
        } else {
            self
        }
    }

    /// Describe authentication from an extractor, including qualified types and aliases.
    /// Optional extractors permit anonymous access unless another extractor or
    /// an explicitly declared route requirement makes authentication mandatory.
    #[must_use]
    pub fn security_schema<T: crate::extract::FromRequest>(mut self) -> Self {
        self.openapi.security.push(T::security_metadata_with_state);
        self
    }

    /// Describe the default 422 response if this extractor performs validation.
    /// An app-level handler for its exact error type can change the wire response.
    #[must_use]
    pub fn validation_error_schema<T: crate::extract::FromRequest>(mut self) -> Self
    where
        T::Error: 'static,
    {
        if T::HAS_VALIDATION_RESPONSE {
            self.record_validation_error(TypeId::of::<T::Error>());
        }
        self
    }

    fn record_validation_error(&mut self, error: TypeId) {
        if self
            .openapi
            .provider_error
            .is_none_or(|(outer, visible)| visible && outer == error)
            && !self.openapi.validation_error_types.contains(&error)
        {
            self.openapi.validation_error_types.push(error);
        }
    }

    /// Register an explicit scheme definition for this route's security metadata.
    ///
    /// This overrides an inferred definition with the same name for this entry.
    /// Every route using that name must agree on the definition. Requirements
    /// and runtime authentication behavior are unchanged by this declaration.
    #[must_use]
    pub fn security_scheme(
        mut self,
        name: impl Into<String>,
        scheme: fastapi_openapi::SecurityScheme,
    ) -> Self {
        self.openapi.security_schemes.insert(name.into(), scheme);
        self
    }

    /// Resolve defaults after router inclusion, when application state is final.
    pub(crate) fn pagination_schema(mut self) -> Self {
        self.openapi.pagination = true;
        self
    }

    /// Describe the fields of a typed query model. Optional extractors have no
    /// required parameters; required extractors retain the model's required fields.
    #[must_use]
    pub fn query_schema<T: fastapi_openapi::JsonSchema>(mut self, required: bool) -> Self {
        if let fastapi_openapi::Schema::Object(object) = self.openapi.inline_schema::<T>() {
            let mut properties: Vec<_> = object.properties.into_iter().collect();
            properties.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, schema) in properties {
                // An optional query field permits absence, not a JSON null value.
                let schema = RouteOpenApi::parameter_schema(schema);
                self.openapi.parameters.push(fastapi_openapi::Parameter {
                    required: required && object.required.contains(&name),
                    name,
                    location: fastapi_openapi::ParameterLocation::Query,
                    schema: Some(schema),
                    title: None,
                    description: None,
                    deprecated: false,
                    example: None,
                    examples: HashMap::new(),
                });
            }
        }
        self
    }

    /// Describe a scalar or repeated query parameter selected by name.
    #[must_use]
    pub fn query_param_schema<T: fastapi_openapi::JsonSchema, N: crate::extract::QueryName>(
        mut self,
        required: bool,
    ) -> Self {
        let schema = RouteOpenApi::parameter_schema(self.openapi.schema::<T>());
        self.openapi.parameters.push(fastapi_openapi::Parameter {
            name: N::NAME.to_string(),
            location: fastapi_openapi::ParameterLocation::Query,
            required,
            schema: Some(schema),
            title: None,
            description: None,
            deprecated: false,
            example: None,
            examples: HashMap::new(),
        });
        self
    }

    /// Annotate the most recently described query input with its static default.
    ///
    /// Call this after `query_param_schema` for the same name. Defaults are
    /// emitted only for optional inputs and are omitted when another consumer
    /// of the same wire parameter requires it or has a different default.
    /// Dynamic expressions should not be evaluated to produce this metadata.
    ///
    /// # Panics
    ///
    /// Panics if no query input with this name has been described yet.
    #[must_use]
    pub fn query_param_default<N: crate::extract::QueryName>(
        mut self,
        default: serde_json::Value,
    ) -> Self {
        let parameter = self
            .openapi
            .parameters
            .iter_mut()
            .rev()
            .find(|parameter| {
                matches!(
                    parameter.location,
                    fastapi_openapi::ParameterLocation::Query
                ) && parameter.name == N::NAME
            })
            .expect("query_param_default requires a preceding query_param_schema");
        if !parameter.required
            && let Some(schema) = parameter.schema.take()
        {
            parameter.schema = Some(schema.with_default(default));
        }
        self
    }

    /// Describe a named header using its actual HeaderName marker constant.
    #[must_use]
    pub fn header_schema<T: fastapi_openapi::JsonSchema, N: crate::extract::HeaderName>(
        mut self,
        required: bool,
    ) -> Self {
        let schema = self.openapi.schema::<T>();
        self.openapi.parameters.push(fastapi_openapi::Parameter {
            name: N::NAME.to_string(),
            location: fastapi_openapi::ParameterLocation::Header,
            required,
            schema: Some(schema),
            title: None,
            description: None,
            deprecated: false,
            example: None,
            examples: HashMap::new(),
        });
        self
    }

    /// Describe a cookie using its actual CookieName marker constant.
    #[must_use]
    pub fn cookie_schema<T: fastapi_openapi::JsonSchema, N: crate::extract::CookieName>(
        mut self,
        required: bool,
    ) -> Self {
        let schema = self.openapi.schema::<T>();
        self.openapi.parameters.push(fastapi_openapi::Parameter {
            name: N::NAME.to_string(),
            location: fastapi_openapi::ParameterLocation::Cookie,
            required,
            schema: Some(schema),
            title: None,
            description: None,
            deprecated: false,
            example: None,
            examples: HashMap::new(),
        });
        self
    }

    /// Calls the handler with the given context and request.
    pub async fn call(&self, ctx: &RequestContext, req: &mut Request) -> Response {
        (self.handler)(ctx, req).await
    }
}

impl std::fmt::Debug for RouteEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteEntry")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("meta", &self.meta.as_ref().map(|r| r.operation_id.as_str()))
            .finish_non_exhaustive()
    }
}

/// A registered websocket route with its handler.
#[derive(Clone)]
pub struct WebSocketRouteEntry {
    /// The path pattern for this websocket route.
    pub path: String,
    /// Handler function.
    handler: Arc<BoxWebSocketHandler>,
    name: Option<String>,
    subprotocols: Arc<[String]>,
    dependencies: Arc<[crate::api_router::RouterDependency]>,
}

/// The exact route that reached the terminal handshake handler through middleware.
/// Keep it on the original request so middleware path edits cannot reroute an
/// already-authorized upgrade, and a short-circuit cannot admit a session.
struct AdmittedWebSocketRoute {
    entry: WebSocketRouteEntry,
    subprotocol: Option<String>,
    context: RequestContext,
    request_state: ApplicationRequestState,
}

/// Framework-owned request data that changes at an independent application boundary.
/// User extensions, body ownership, background tasks, and the encoded target are shared.
struct ApplicationRequestState {
    path: String,
    root_path: Option<String>,
    state: Option<crate::extract::AppState>,
    exception_handlers: Option<Arc<ExceptionHandlers>>,
    url_registry: Option<Arc<crate::routing::UrlRegistry>>,
    path_params: Option<crate::extract::PathParams>,
}

impl ApplicationRequestState {
    fn capture(req: &Request) -> Self {
        Self {
            path: req.path().to_owned(),
            root_path: req.root_path_override().map(str::to_owned),
            state: req.get_extension::<crate::extract::AppState>().cloned(),
            exception_handlers: req.get_extension::<Arc<ExceptionHandlers>>().cloned(),
            url_registry: req
                .get_extension::<Arc<crate::routing::UrlRegistry>>()
                .cloned(),
            path_params: req.get_extension::<crate::extract::PathParams>().cloned(),
        }
    }

    fn for_mount(path: String, root_path: String) -> Self {
        Self {
            path,
            root_path: Some(root_path),
            state: None,
            exception_handlers: None,
            url_registry: None,
            path_params: None,
        }
    }

    fn swap(self, req: &mut Request) -> Self {
        fn exchange<T: Any + Send + Sync>(req: &mut Request, value: Option<T>) -> Option<T> {
            let previous = req.take_extension::<T>();
            if let Some(value) = value {
                req.insert_extension(value);
            }
            previous
        }
        let (path, root_path) = req.replace_route_scope(self.path, self.root_path);
        Self {
            path,
            root_path,
            state: exchange(req, self.state),
            exception_handlers: exchange(req, self.exception_handlers),
            url_registry: exchange(req, self.url_registry),
            path_params: exchange(req, self.path_params),
        }
    }
}

/// Restore the parent even if a child dispatch/session panics or is cancelled.
struct ApplicationRequestScope<'a> {
    request: &'a mut Request,
    previous: Option<ApplicationRequestState>,
}

impl<'a> ApplicationRequestScope<'a> {
    fn enter(request: &'a mut Request, state: ApplicationRequestState) -> Self {
        let previous = Some(state.swap(request));
        Self { request, previous }
    }

    fn request(&mut self) -> &mut Request {
        self.request
    }
}

impl Drop for ApplicationRequestScope<'_> {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            // All parent fields are installed before child state is dropped.
            drop(previous.swap(self.request));
        }
    }
}

/// Propagate final abandonment through child callback/context reference cycles.
/// Function teardown deliberately does not own this guard: request resources
/// must survive until the outer owner finishes the response and background work.
struct MountedRequestFinalizer(RequestContext);

impl MountedRequestFinalizer {
    async fn finish(self) {
        self.0.run_request_cleanups().await;
    }
}

impl Drop for MountedRequestFinalizer {
    fn drop(&mut self) {
        self.0.discard_cleanups();
    }
}

#[derive(Debug)]
struct MountedApp {
    /// Optional namespace for looking up child operations from the parent.
    name: Option<String>,
    /// Decoded literal path used for matching.
    prefix: String,
    /// Encoded public path used for links and redirects.
    public_prefix: String,
    app: Arc<App>,
}

impl MountedApp {
    fn new(prefix: String, app: Arc<App>, name: Option<String>) -> Self {
        assert!(
            prefix.starts_with('/') && !prefix.starts_with("//"),
            "mount prefix must start with a single '/'"
        );
        assert!(
            !prefix
                .chars()
                .any(|c| c.is_control() || matches!(c, '?' | '#' | '\\' | '{' | '}'))
                && !prefix
                    .split('/')
                    .any(|segment| matches!(segment, "." | "..")),
            "mount prefix must be a literal path without query, fragment, parameters or dot segments"
        );
        let prefix = prefix.trim_end_matches('/').to_owned();
        let public_prefix = crate::routing::url_encode_path_segment(&prefix);
        Self {
            name,
            prefix,
            public_prefix,
            app,
        }
    }

    fn local_path<'a>(&self, path: &'a str) -> Option<&'a str> {
        let local = path.strip_prefix(&self.prefix)?;
        if local.is_empty() {
            Some("/")
        } else if local.starts_with('/') {
            Some(local)
        } else {
            None
        }
    }

    async fn call(
        &self,
        ctx: &RequestContext,
        req: &mut Request,
        path: String,
        root_path: String,
        parent_body_limit: usize,
        websocket_accept: Option<&str>,
    ) -> Response {
        let child = ctx.for_application(
            Arc::clone(&self.app.dependency_overrides),
            self.app.config.max_body_size.min(parent_body_limit),
            self.app.config.request_timeout_ms,
        );
        let deadline = child
            .deadline()
            .filter(|deadline| Some(*deadline) != ctx.deadline());
        let function = child.clone();
        ctx.function_cleanup_stack().push(Box::new(move || {
            Box::pin(async move {
                function.run_function_cleanups().await;
            })
        }));
        let finalizer = MountedRequestFinalizer(child.clone());
        ctx.cleanup_stack()
            .push(Box::new(move || Box::pin(finalizer.finish())));

        req.restrict_body_limit(child.max_body_size());
        let mut scope = ApplicationRequestScope::enter(
            req,
            ApplicationRequestState::for_mount(path, root_path),
        );
        let dispatch = if let Some(accept) = websocket_accept {
            self.app
                .dispatch_websocket_upgrade(&child, scope.request(), accept)
        } else {
            self.app.dispatch_http(&child, scope.request())
        };
        if let Some(deadline) = deadline {
            match asupersync::time::timeout_at(deadline, dispatch).await {
                Ok(response) => response,
                Err(_) => {
                    // A timed-out child abandoned its response. Match the outer
                    // transport's policy: suppress success-only background work
                    // and never retain a partially admitted WebSocket upgrade.
                    if let Some(tasks) = App::take_background_tasks(scope.request()) {
                        tasks.discard_all();
                    }
                    let _ = scope.request().take_extension::<AdmittedWebSocketRoute>();
                    Response::with_status(StatusCode::GATEWAY_TIMEOUT)
                        .body_text("Gateway Timeout: mounted application exceeded its time limit")
                }
            }
        } else {
            dispatch.await
        }
    }
}

impl WebSocketRouteEntry {
    /// Create a new websocket route entry.
    pub fn new<H, Fut>(path: impl Into<String>, handler: H) -> Self
    where
        H: Fn(&RequestContext, &mut Request, crate::websocket::WebSocket) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = Result<(), crate::websocket::WebSocketError>> + Send + 'static,
    {
        let handler: BoxWebSocketHandler = Box::new(move |ctx, req, ws| {
            let fut = handler(ctx, req, ws);
            Box::pin(fut)
        });
        Self {
            path: path.into(),
            handler: Arc::new(handler),
            name: None,
            subprotocols: Arc::default(),
            dependencies: Arc::default(),
        }
    }

    pub(crate) fn prepend_dependencies(
        &mut self,
        dependencies: &[crate::api_router::RouterDependency],
    ) {
        if !dependencies.is_empty() {
            self.dependencies = dependencies
                .iter()
                .chain(self.dependencies.iter())
                .cloned()
                .collect();
        }
    }

    /// Register a name for reverse URL generation with `App::url_for` or
    /// `Request::url_for`. Router prefixes, mount namespaces, path converters,
    /// and query encoding work the same way as for named HTTP operations.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Require one of these case-sensitive subprotocols. The first configured
    /// protocol offered by the client wins. An unmatched handshake receives 400.
    /// Read the agreement from [`crate::WebSocket::subprotocol`] inside the handler.
    ///
    /// ```
    /// use fastapi_core::{App, WebSocketRouteEntry};
    ///
    /// let events = WebSocketRouteEntry::new("/events", |_, _, ws| async move {
    ///     assert!(ws.subprotocol().is_some());
    ///     Ok(())
    /// }).require_subprotocols(["events.v2", "events.v1"]);
    /// let app = App::builder().websocket_route_entry(events).build();
    /// ```
    ///
    /// # Panics
    ///
    /// Panics at registration if the list is empty or contains invalid tokens.
    #[must_use]
    pub fn require_subprotocols(
        mut self,
        protocols: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let protocols: Vec<String> = protocols.into_iter().map(Into::into).collect();
        assert!(!protocols.is_empty(), "at least one WebSocket subprotocol is required");
        assert!(protocols.iter().all(|p| crate::websocket::valid_subprotocol(p)),
            "invalid WebSocket subprotocol token");
        self.subprotocols = protocols.into();
        self
    }

    /// Calls the websocket handler.
    pub async fn call(
        &self,
        ctx: &RequestContext,
        req: &mut Request,
        ws: crate::websocket::WebSocket,
    ) -> Result<(), crate::websocket::WebSocketError> {
        (self.handler)(ctx, req, ws).await
    }
}

impl std::fmt::Debug for WebSocketRouteEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSocketRouteEntry")
            .field("name", &self.name)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Type-safe application state container.
///
/// State is stored by type and can be accessed by handlers through
/// the `State<T>` extractor.
#[derive(Default, Clone)]
pub struct StateContainer {
    state: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl StateContainer {
    /// Creates a new empty state container.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: HashMap::new(),
        }
    }

    /// Inserts a value into the state container.
    ///
    /// If a value of the same type already exists, it is replaced.
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) {
        self.state.insert(TypeId::of::<T>(), Arc::new(value));
    }

    /// Gets a reference to a value in the state container.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.state
            .get(&TypeId::of::<T>())
            .and_then(|v| Arc::clone(v).downcast::<T>().ok())
    }

    /// Borrow a typed value without cloning its shared allocation.
    pub(crate) fn get_ref<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.state
            .get(&TypeId::of::<T>())
            .and_then(|value| value.downcast_ref::<T>())
    }

    /// Returns true if the state container contains a value of type T.
    pub fn contains<T: 'static>(&self) -> bool {
        self.state.contains_key(&TypeId::of::<T>())
    }

    /// Returns the number of values in the state container.
    pub fn len(&self) -> usize {
        self.state.len()
    }

    /// Returns true if the state container is empty.
    pub fn is_empty(&self) -> bool {
        self.state.is_empty()
    }
}

impl std::fmt::Debug for StateContainer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateContainer")
            .field("count", &self.state.len())
            .finish()
    }
}

// ============================================================================
// Exception Handler Registry
// ============================================================================

/// A boxed exception handler function.
///
/// The handler receives the RequestContext and a boxed error, and returns a Response.
pub type BoxExceptionHandler = Box<
    dyn Fn(&RequestContext, Box<dyn std::error::Error + Send + Sync>) -> Response + Send + Sync,
>;

type BoxAnyExceptionHandler = Box<dyn Fn(&RequestContext, Box<dyn Any>) -> Response + Send + Sync>;

/// Registry for custom exception handlers.
///
/// This allows applications to register handlers for specific error types,
/// converting errors into HTTP responses in a customizable way.
///
/// # Default Handlers
///
/// The registry comes with default handlers for common error types:
/// - [`HttpError`](crate::HttpError) → JSON response with status/detail
/// - [`ValidationErrors`](crate::ValidationErrors) → 422 with error list
///
/// # Example
///
/// ```ignore
/// use fastapi_core::app::ExceptionHandlers;
/// use fastapi_core::{RequestContext, Response, HttpError};
///
/// #[derive(Debug)]
/// struct MyCustomError(String);
///
/// impl std::fmt::Display for MyCustomError {
///     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
///         write!(f, "Custom error: {}", self.0)
///     }
/// }
///
/// impl std::error::Error for MyCustomError {}
///
/// let handlers = ExceptionHandlers::new()
///     .handler(|_ctx, err: MyCustomError| {
///         Response::with_status(StatusCode::BAD_REQUEST)
///             .body_json(&serde_json::json!({"error": err.0}))
///     });
/// ```
#[derive(Default)]
pub struct ExceptionHandlers {
    handlers: HashMap<TypeId, BoxAnyExceptionHandler>,
    // Built-in pass-through handlers preserve the ordinary validation path.
    // Custom registrations remain terminal even if they also return status 422.
    default_handlers: HashSet<TypeId>,
}

impl ExceptionHandlers {
    /// Creates a new empty exception handler registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            handlers: HashMap::new(),
            default_handlers: HashSet::new(),
        }
    }

    /// Creates a registry with default handlers for common error types.
    #[must_use]
    pub fn with_defaults() -> Self {
        let mut handlers = Self::new();

        // Default handler for HttpError
        handlers.register::<crate::HttpError>(|_ctx, err| {
            use crate::IntoResponse;
            err.into_response()
        });

        // Default handler for ValidationErrors
        handlers.register::<crate::ValidationErrors>(|_ctx, err| {
            use crate::IntoResponse;
            err.into_response()
        });

        handlers
            .default_handlers
            .extend(handlers.handlers.keys().copied());

        handlers
    }

    /// Registers a handler for a specific error type.
    ///
    /// The handler receives the error value directly (not boxed) for type safety.
    /// If a handler for the same type already exists, it is replaced.
    pub fn register<E>(
        &mut self,
        handler: impl Fn(&RequestContext, E) -> Response + Send + Sync + 'static,
    ) where
        E: std::error::Error + Send + Sync + 'static,
    {
        let boxed_handler: BoxAnyExceptionHandler = Box::new(move |ctx, err| {
            // Try to downcast the error to the expected type
            match err.downcast::<E>() {
                Ok(typed_err) => handler(ctx, *typed_err),
                Err(_) => {
                    // This shouldn't happen if the registry is used correctly
                    Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
                }
            }
        });
        self.default_handlers.remove(&TypeId::of::<E>());
        self.handlers.insert(TypeId::of::<E>(), boxed_handler);
    }

    /// Registers a handler for a specific error type (builder pattern).
    #[must_use]
    pub fn handler<E>(
        mut self,
        handler: impl Fn(&RequestContext, E) -> Response + Send + Sync + 'static,
    ) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        self.register::<E>(handler);
        self
    }

    /// Handles an error by finding and invoking the appropriate handler.
    ///
    /// Returns `Some(Response)` if a handler was found for the error type,
    /// or `None` if no handler is registered.
    pub fn handle<E>(&self, ctx: &RequestContext, err: E) -> Option<Response>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        let type_id = TypeId::of::<E>();
        self.handlers
            .get(&type_id)
            .map(|handler| handler(ctx, Box::new(err)))
    }

    /// Attempts to dispatch an owned `'static` value to an exact-type registered
    /// exception handler without requiring `std::error::Error` or `Sync` at the
    /// call site.
    ///
    /// Returns `Ok(Response)` if a handler is registered for `E`, or `Err(err)`
    /// untouched without heap allocation if none is registered.
    pub fn try_handle_any<E: 'static>(&self, ctx: &RequestContext, err: E) -> Result<Response, E> {
        let Some(handler) = self.handlers.get(&TypeId::of::<E>()) else {
            return Err(err);
        };
        Ok(handler(ctx, Box::new(err)))
    }

    /// Handles an error, falling back to a default 500 response if no handler is found.
    pub fn handle_or_default<E>(&self, ctx: &RequestContext, err: E) -> Response
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        self.handle(ctx, err)
            .unwrap_or_else(|| Response::with_status(StatusCode::INTERNAL_SERVER_ERROR))
    }

    /// Returns true if a handler is registered for the given error type.
    pub fn has_handler<E: 'static>(&self) -> bool {
        self.handlers.contains_key(&TypeId::of::<E>())
    }

    fn has_custom_handler(&self, type_id: TypeId) -> bool {
        self.handlers.contains_key(&type_id) && !self.default_handlers.contains(&type_id)
    }

    /// Returns the number of registered handlers.
    pub fn len(&self) -> usize {
        self.handlers.len()
    }

    /// Returns true if no handlers are registered.
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    /// Merges another handler registry into this one.
    ///
    /// Handlers from `other` will override handlers in `self` for the same error types.
    pub fn merge(&mut self, other: ExceptionHandlers) {
        for type_id in other.handlers.keys() {
            self.default_handlers.remove(type_id);
        }
        self.default_handlers.extend(other.default_handlers);
        self.handlers.extend(other.handlers);
    }
}

impl std::fmt::Debug for ExceptionHandlers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExceptionHandlers")
            .field("count", &self.handlers.len())
            .finish()
    }
}

/// Converts an owned `'static` error value into a [`Response`], consulting the
/// active [`App`]'s registered [`ExceptionHandlers`] extension for an exact-type
/// match before falling back to [`crate::IntoResponse::into_response`].
///
/// Lookup uses the exact concrete type `E` (for extractors, the outer
/// `FromRequest::Error` rejection type). Already-converted [`Response`] values
/// are never reinterpreted.
#[must_use]
pub fn resolve_exception_or_into_response<E>(
    ctx: &RequestContext,
    req: &Request,
    err: E,
) -> Response
where
    E: crate::IntoResponse + 'static,
{
    if let Some(handlers) = req.get_extension::<Arc<ExceptionHandlers>>() {
        match handlers.try_handle_any(ctx, err) {
            Ok(response) => response,
            Err(unhandled) => unhandled.into_response(),
        }
    } else {
        err.into_response()
    }
}

/// Classify an extractor rejection after consulting its exact custom handler.
///
/// Generated routes merge the returned validation errors and continue checking
/// independent parameters. Registered custom handlers and all other failures
/// terminate extraction. Built-in pass-through defaults do not prevent merging.
/// Normalized inner errors are never redispatched to a different handler type.
#[doc(hidden)]
pub fn resolve_extraction_error<E>(
    ctx: &RequestContext,
    req: &Request,
    err: E,
) -> Result<crate::ValidationErrors, Response>
where
    E: crate::IntoResponse + 'static,
{
    let err = if let Some(handlers) = req.get_extension::<Arc<ExceptionHandlers>>()
        && handlers.has_custom_handler(TypeId::of::<E>())
    {
        match handlers.try_handle_any(ctx, err) {
            Ok(response) => return Err(response),
            Err(err) => err,
        }
    } else {
        err
    };
    err.into_validation_errors()
        .map_err(crate::IntoResponse::into_response)
}

/// Application configuration.
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// Application name (used in logging and OpenAPI).
    pub name: String,
    /// Application version.
    pub version: String,
    /// Enable debug mode.
    pub debug: bool,
    /// Root path for proxied deployments (FastAPI's `root_path`).
    ///
    /// This external prefix is used for URL generation, docs, and OpenAPI servers.
    /// The proxy must strip it before forwarding; registered route paths stay local.
    pub root_path: String,
    /// Whether to include the `root_path` in OpenAPI `servers` entries.
    pub root_path_in_servers: bool,
    /// Trailing slash normalization mode for routing.
    pub trailing_slash_mode: crate::routing::TrailingSlashMode,
    /// Debug surface configuration (e.g. debug endpoints / debug auth).
    pub debug_config: crate::error::DebugConfig,
    /// Maximum request body size in bytes.
    ///
    /// HTTP servers enforce this while reading the body. In-process dispatch
    /// also rejects oversized buffered bodies and known stream lengths before
    /// calling a route. Unknown-length streams are bounded when extracted.
    pub max_body_size: usize,
    /// Maximum time for the handler, middleware, and function teardown, in milliseconds.
    ///
    /// The HTTP server enforces the shorter of this value and its own request
    /// timeout. Response streaming, background tasks, and request-scoped cleanup
    /// run outside this deadline.
    pub request_timeout_ms: u64,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            name: String::from("fastapi_rust"),
            version: String::from("0.1.0"),
            debug: false,
            root_path: String::new(),
            root_path_in_servers: true,
            trailing_slash_mode: crate::routing::TrailingSlashMode::Strict,
            debug_config: crate::error::DebugConfig::default(),
            max_body_size: 1024 * 1024, // 1MB
            request_timeout_ms: 30_000, // 30 seconds
        }
    }
}

impl AppConfig {
    /// Creates a new configuration with defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the application name.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Sets the application version.
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Enables or disables debug mode.
    #[must_use]
    pub fn debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self
    }

    /// Set the root path for proxied deployments.
    ///
    /// The value is normalized: trailing slashes are stripped, and the value
    /// must start with `/` (or be empty). This prevents misconfigured
    /// root paths from producing broken redirects or URL generation.
    #[must_use]
    pub fn root_path(mut self, root_path: impl Into<String>) -> Self {
        self.root_path = crate::routing::normalize_root_path(&root_path.into());
        self
    }

    /// Control whether `root_path` is included in OpenAPI servers.
    #[must_use]
    pub fn root_path_in_servers(mut self, enabled: bool) -> Self {
        self.root_path_in_servers = enabled;
        self
    }

    /// Configure trailing slash normalization for routing.
    #[must_use]
    pub fn trailing_slash_mode(mut self, mode: crate::routing::TrailingSlashMode) -> Self {
        self.trailing_slash_mode = mode;
        self
    }

    /// Configure debug behavior.
    #[must_use]
    pub fn debug_config(mut self, config: crate::error::DebugConfig) -> Self {
        self.debug_config = config;
        self
    }

    /// Sets the maximum request body size.
    #[must_use]
    pub fn max_body_size(mut self, size: usize) -> Self {
        self.max_body_size = size;
        self
    }

    /// Sets the maximum handler, middleware, and function teardown time in milliseconds.
    ///
    /// The HTTP server enforces the shorter of this value and its own request
    /// timeout. Response streaming, background tasks, and request-scoped cleanup
    /// run outside this deadline.
    #[must_use]
    pub fn request_timeout_ms(mut self, timeout: u64) -> Self {
        self.request_timeout_ms = timeout;
        self
    }
}

// ============================================================================
// OpenAPI Configuration
// ============================================================================

/// A route configuration that cannot be published as a runnable application.
///
/// Returned by [`AppBuilder::try_build`] before any listener or startup hook runs.
#[derive(Debug, Clone)]
pub enum AppBuildError {
    /// The application requires routes but has no user HTTP or WebSocket routes.
    EmptyRoutes,
    /// A generated route capture has no handler or dependency input.
    UnboundPathParameter {
        /// Handler method.
        method: Method,
        /// Final route path, including router prefixes.
        path: String,
        /// Capture that needs an input.
        name: String,
    },
    /// A named input requires a capture absent from the finalized route.
    MissingPathParameter {
        /// Handler method.
        method: Method,
        /// Final route path, including router prefixes.
        path: String,
        /// Capture required by the handler or dependency.
        name: String,
    },
    /// A grouped path input was registered on a route without captures.
    MissingPathParameters {
        /// Handler method.
        method: Method,
        /// Final route path, including router prefixes.
        path: String,
    },
    /// A grouped tuple cannot consume the finalized number of captures.
    PathTupleArity {
        /// Handler method.
        method: Method,
        /// Final route path, including router prefixes.
        path: String,
        /// Number of tuple elements.
        expected: usize,
        /// Number of finalized route captures.
        actual: usize,
    },
    /// A handler's public identity disagrees with its typed route metadata.
    RouteMetadataMismatch {
        /// Handler method.
        method: Method,
        /// Handler path.
        path: String,
        /// Metadata method.
        metadata_method: Method,
        /// Metadata path.
        metadata_path: String,
    },
    /// An HTTP route is invalid or conflicts with another route.
    Route {
        /// Error from the shared router validator.
        source: fastapi_router::RouteAddError,
    },
    /// A WebSocket route is invalid or conflicts with another WebSocket route.
    WebSocketRoute {
        /// Error from the shared router validator.
        source: fastapi_router::RouteAddError,
    },
}

impl std::fmt::Display for AppBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyRoutes => f.write_str(
                "application requires at least one user route; register handlers with routes(...), route_entry(...), or include_router(...)",
            ),
            Self::UnboundPathParameter { method, path, name } => write!(
                f,
                "route {} {path} has an unbound path parameter '{name}'; add a path input to the handler or one of its dependencies",
                method.as_str(),
            ),
            Self::MissingPathParameter { method, path, name } => write!(
                f,
                "route {} {path} has no path parameter '{name}' required by a handler or dependency",
                method.as_str(),
            ),
            Self::MissingPathParameters { method, path } => write!(
                f,
                "route {} {path} has a grouped Path input but no path parameters",
                method.as_str(),
            ),
            Self::PathTupleArity { method, path, expected, actual } => write!(
                f,
                "route {} {path} has {actual} path parameters but its Path tuple expects {expected}",
                method.as_str(),
            ),
            Self::RouteMetadataMismatch {
                method,
                path,
                metadata_method,
                metadata_path,
            } => write!(
                f,
                "handler {} {} disagrees with route metadata {} {}; construct a new RouteEntry or use APIRouter to apply a prefix",
                method.as_str(),
                path,
                metadata_method.as_str(),
                metadata_path,
            ),
            Self::Route { source } => write!(f, "invalid HTTP route registration: {source}"),
            Self::WebSocketRoute { source } => {
                write!(f, "invalid WebSocket route registration: {source}")
            }
        }
    }
}

impl std::error::Error for AppBuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Route { source } | Self::WebSocketRoute { source } => Some(source),
            Self::EmptyRoutes
            | Self::UnboundPathParameter { .. }
            | Self::MissingPathParameter { .. }
            | Self::MissingPathParameters { .. }
            | Self::PathTupleArity { .. }
            | Self::RouteMetadataMismatch { .. } => None,
        }
    }
}

/// Configuration for OpenAPI documentation generation.
///
/// When enabled, the application will automatically generate an OpenAPI 3.1
/// specification and serve it at the configured endpoint (default `/openapi.json`).
///
/// # Example
///
/// ```ignore
/// use fastapi_core::app::{App, OpenApiConfig};
///
/// let app = App::builder()
///     .openapi(OpenApiConfig::new()
///         .title("My API")
///         .version("1.0.0")
///         .description("A sample API"))
///     .build();
/// ```
#[derive(Debug, Clone)]
pub struct OpenApiConfig {
    /// Whether OpenAPI documentation is enabled.
    pub enabled: bool,
    /// API title for the OpenAPI spec.
    pub title: String,
    /// API version for the OpenAPI spec.
    pub version: String,
    /// API description.
    pub description: Option<String>,
    /// Path to serve the OpenAPI JSON (default: "/openapi.json").
    pub openapi_path: String,
    /// Servers to include in the spec.
    pub servers: Vec<(String, Option<String>)>,
    /// Tags for organizing operations.
    pub tags: Vec<(String, Option<String>)>,
}

impl Default for OpenApiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            title: "FastAPI Rust".to_string(),
            version: "0.1.0".to_string(),
            description: None,
            openapi_path: "/openapi.json".to_string(),
            servers: Vec::new(),
            tags: Vec::new(),
        }
    }
}

impl OpenApiConfig {
    /// Create a new OpenAPI configuration with defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the API title.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// Set the API version.
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Set the API description.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the path for the OpenAPI JSON endpoint.
    #[must_use]
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.openapi_path = path.into();
        self
    }

    /// Add a server to the spec.
    #[must_use]
    pub fn server(mut self, url: impl Into<String>, description: Option<String>) -> Self {
        self.servers.push((url.into(), description));
        self
    }

    /// Add a tag to the spec.
    #[must_use]
    pub fn tag(mut self, name: impl Into<String>, description: Option<String>) -> Self {
        self.tags.push((name.into(), description));
        self
    }

    /// Disable OpenAPI documentation.
    #[must_use]
    pub fn disable(mut self) -> Self {
        self.enabled = false;
        self
    }
}

/// Builder for constructing an [`App`].
///
/// Use this to configure routes, middleware, and shared state before
/// building the final application.
///
/// # Example
///
/// ```ignore
/// let app = App::builder()
///     .config(AppConfig::new().name("My API"))
///     .state(DatabasePool::new())
///     .middleware(LoggingMiddleware::new())
///     .on_startup(|| {
///         println!("Server starting...");
///         Ok(())
///     })
///     .on_shutdown(|| {
///         println!("Server stopping...");
///     })
///     .route("/", Method::Get, index_handler)
///     .route("/items", Method::Get, list_items)
///     .route("/items", Method::Post, create_item)
///     .route("/items/{id}", Method::Get, get_item)
///     .build();
/// ```
pub struct AppBuilder {
    config: AppConfig,
    routes: Vec<RouteEntry>,
    require_routes: bool,
    webhooks: Vec<(String, RouteEntry)>,
    ws_routes: Vec<WebSocketRouteEntry>,
    mounts: Vec<MountedApp>,
    dependencies: Vec<crate::api_router::RouterDependency>,
    middleware: Vec<Arc<dyn Middleware>>,
    state: StateContainer,
    exception_handlers: ExceptionHandlers,
    lifecycle: LifecycleHooks,
    openapi_config: Option<OpenApiConfig>,
    docs_config: Option<crate::docs::DocsConfig>,
    /// API metadata set via [`AppBuilder::title`] / [`AppBuilder::version`] /
    /// [`AppBuilder::description`]; applied to the OpenAPI info at build time.
    api_title: Option<String>,
    api_version: Option<String>,
    api_description: Option<String>,
}

impl Default for AppBuilder {
    fn default() -> Self {
        Self {
            config: AppConfig::default(),
            routes: Vec::new(),
            require_routes: false,
            webhooks: Vec::new(),
            ws_routes: Vec::new(),
            mounts: Vec::new(),
            dependencies: Vec::new(),
            middleware: Vec::new(),
            state: StateContainer::default(),
            exception_handlers: ExceptionHandlers::default(),
            lifecycle: LifecycleHooks::default(),
            openapi_config: None,
            docs_config: None,
            api_title: None,
            api_version: None,
            api_description: None,
        }
    }
}

impl AppBuilder {
    /// Register the typed contract for a request this application sends to a
    /// webhook consumer. The event name is the OpenAPI 3.1 webhook key. The
    /// route describes the consumer's method, parameters, body and responses.
    /// Its handler is never mounted on the application's HTTP router.
    #[must_use]
    pub fn webhook(mut self, name: impl Into<String>, entry: RouteEntry) -> Self {
        self.webhooks.push((name.into(), entry));
        self
    }

    /// Creates a new application builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the API title (FastAPI's `FastAPI(title=...)`).
    ///
    /// Updates [`AppConfig::name`] and, when OpenAPI is enabled via
    /// [`AppBuilder::openapi`] or [`AppBuilder::enable_docs`], the `info.title` of the
    /// generated specification. Values set here are authoritative regardless of
    /// call order: they take precedence over [`AppConfig::name`] from a later
    /// [`AppBuilder::config`] and over the same fields on the [`OpenApiConfig`]
    /// passed to [`AppBuilder::openapi`].
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        let title = title.into();
        self.config.name.clone_from(&title);
        self.api_title = Some(title);
        self
    }

    /// Sets the API version (FastAPI's `FastAPI(version=...)`).
    ///
    /// Updates [`AppConfig::version`] and the OpenAPI `info.version` when OpenAPI
    /// is enabled; see [`AppBuilder::title`] for precedence.
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        let version = version.into();
        self.config.version.clone_from(&version);
        self.api_version = Some(version);
        self
    }

    /// Sets the API description (FastAPI's `FastAPI(description=...)`), used as
    /// the OpenAPI `info.description` when OpenAPI is enabled; see
    /// [`AppBuilder::title`] for precedence.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.api_description = Some(description.into());
        self
    }

    /// Sets the application configuration.
    #[must_use]
    pub fn config(mut self, config: AppConfig) -> Self {
        self.config = config;
        self
    }

    /// Enables and configures OpenAPI documentation.
    ///
    /// When enabled, the application will automatically generate an OpenAPI 3.1
    /// specification and serve it at the configured endpoint.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let app = App::builder()
    ///     .openapi(OpenApiConfig::new()
    ///         .title("My API")
    ///         .version("1.0.0")
    ///         .description("A sample API"))
    ///     .build();
    /// ```
    #[must_use]
    pub fn openapi(mut self, config: OpenApiConfig) -> Self {
        self.openapi_config = Some(config);
        self
    }

    /// Enables and configures interactive API documentation endpoints.
    ///
    /// This wires [`crate::docs::DocsConfig`] into the application build and ensures an
    /// OpenAPI JSON endpoint is served at `config.openapi_path` unless overridden later.
    ///
    /// Notes:
    /// - Docs endpoints are appended during `build()` so they don't appear in the OpenAPI spec.
    /// - If OpenAPI is already configured, its `openapi_path` is updated to match `DocsConfig`.
    #[must_use]
    pub fn enable_docs(mut self, mut config: crate::docs::DocsConfig) -> Self {
        // If the user didn't customize the docs title, default it to the app name.
        if config.title == crate::docs::DocsConfig::default().title {
            config.title.clone_from(&self.config.name);
        }

        // Keep OpenAPI + docs in sync on the OpenAPI JSON path.
        match self.openapi_config.take() {
            Some(mut openapi) => {
                openapi.openapi_path.clone_from(&config.openapi_path);
                self.openapi_config = Some(openapi);
            }
            None => {
                self.openapi_config = Some(
                    OpenApiConfig::new()
                        .title(self.config.name.clone())
                        .version(self.config.version.clone())
                        .path(config.openapi_path.clone()),
                );
            }
        }

        self.docs_config = Some(config);
        self
    }

    /// Adds a dependency that runs before every explicit application route.
    ///
    /// Dependencies run in registration order, before included-router and
    /// route dependencies, inside the middleware stack. They share the handler's
    /// request context, state, cache, overrides, and cleanup lifetimes. A rejected
    /// dependency skips the remaining dependencies and the handler. WebSocket
    /// dependencies run during admission, before the 101 response, and are not
    /// repeated when the accepted session starts.
    ///
    /// This applies to routes registered before or after the dependency,
    /// including hidden routes and static files. Generated OpenAPI/Swagger/ReDoc
    /// endpoints and routing responses (404, 405, slash redirects, automatic
    /// OPTIONS) do not execute these dependencies. Use middleware when those
    /// endpoints also need protection.
    #[must_use]
    pub fn dependency(mut self, dependency: crate::api_router::RouterDependency) -> Self {
        self.dependencies.push(dependency);
        self
    }

    /// Replaces the application-wide dependencies with the supplied ordered list.
    ///
    /// See [`Self::dependency`] for routing, documentation, and lifetime semantics.
    #[must_use]
    pub fn dependencies(mut self, dependencies: Vec<crate::api_router::RouterDependency>) -> Self {
        self.dependencies = dependencies;
        self
    }

    /// Adds a route to the application.
    ///
    /// Routes are matched in the order they are added.
    #[must_use]
    pub fn route<H, Fut, R>(mut self, path: impl Into<String>, method: Method, handler: H) -> Self
    where
        H: Fn(&RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: crate::IntoResponse + 'static,
    {
        self.routes.push(RouteEntry::new(method, path, handler));
        self
    }

    /// Adds a pre-built [`RouteEntry`] to the application.
    ///
    /// This is primarily used by proc-macro generated route builders that already
    /// know the method/path and can build an extraction wrapper.
    #[must_use]
    pub fn route_entry(mut self, entry: RouteEntry) -> Self {
        self.routes.push(entry);
        self
    }

    /// Register an explicit collection of typed handlers in declaration order.
    ///
    /// The same entries provide dispatch, extraction, reverse routing and OpenAPI.
    /// Accepts arrays, vectors and iterators, including `fastapi_rust::routes![...]`.
    /// No global discovery, runtime or listener is created.
    #[must_use]
    pub fn routes(mut self, entries: impl IntoIterator<Item = RouteEntry>) -> Self {
        self.routes.extend(entries);
        self
    }

    /// Require at least one user HTTP or WebSocket route, including mounted apps.
    ///
    /// Generated OpenAPI and documentation endpoints do not satisfy this check.
    /// Empty applications remain allowed unless this requirement is enabled.
    #[must_use]
    pub fn require_routes(mut self) -> Self {
        self.require_routes = true;
        self
    }

    /// Mount static files at the prefix configured on the handler.
    ///
    /// The mount participates in ordinary middleware, HEAD fallback, automatic
    /// OPTIONS, and request cleanup. Its routes are omitted from OpenAPI. Exact
    /// static routes retain precedence over the mount's catch-all. Existing
    /// conflict rules still apply, including duplicate mount roots and a named
    /// parameter registered at the catch-all's position.
    ///
    /// ```
    /// use fastapi_core::{App, StaticFiles};
    ///
    /// let app = App::builder()
    ///     .static_files(StaticFiles::new("./public").prefix("/assets"))
    ///     .build();
    /// ```
    #[must_use]
    pub fn static_files(mut self, files: crate::static_files::StaticFiles) -> Self {
        let prefix = files.mount_prefix().to_owned();
        let root = if prefix.is_empty() {
            "/".to_owned()
        } else {
            prefix.clone()
        };
        let wildcard = format!("{prefix}/{{*static_path}}");
        let files = Arc::new(files);
        for path in [root, wildcard] {
            let files = Arc::clone(&files);
            self.routes.push(
                RouteEntry::new(Method::Get, path, move |ctx, request| {
                    std::future::ready(files.serve_request(ctx, request))
                })
                .include_in_schema(false),
            );
        }
        self
    }

    /// Includes a group of routes, applying its prefix, dependencies and documentation.
    #[must_use]
    pub fn include_router(mut self, mut router: crate::api_router::APIRouter) -> Self {
        self.lifecycle.append(router.lifecycle.get_mut());
        let (http_routes, websocket_routes) = router.into_routes();
        self.routes.extend(http_routes);
        self.ws_routes.extend(websocket_routes);
        self
    }

    /// Includes a router with additional prefix, dependency and OpenAPI defaults.
    #[must_use]
    pub fn include_router_with_config(
        self,
        router: crate::api_router::APIRouter,
        config: crate::api_router::IncludeConfig,
    ) -> Self {
        self.include_router(
            crate::api_router::APIRouter::new().include_router_with_config(router, config),
        )
    }

    /// Mount an independent application at a literal path prefix.
    ///
    /// The child receives the remaining path and keeps its own state, dependency
    /// overrides, middleware, exception handlers, and OpenAPI document. Parent
    /// middleware wraps child middleware. Explicit parent routes take precedence;
    /// otherwise the longest matching prefix wins at a path-segment boundary.
    /// The exact prefix and prefix followed by '/' both reach the child's root.
    /// Mounts may be nested, and the same `Arc<App>` may be mounted more than once.
    ///
    /// HTTP and WebSocket requests retain the original encoded target and query.
    /// Public URLs, docs and slash redirects include all mount prefixes and the
    /// outer application's root path. The child's standalone root path is replaced
    /// by that composed prefix while mounted. The outer transport still owns the
    /// request deadline; a shorter child request timeout bounds dispatch and
    /// discards abandoned background work. A child cannot relax the inherited
    /// deadline or body limit.
    ///
    /// Mounting does not run child startup/shutdown hooks automatically. Retain an
    /// `Arc<App>` and integrate those hooks explicitly when required. Use
    /// [`Self::include_router`] when routes should share one application/OpenAPI.
    ///
    /// # Panics
    ///
    /// Panics for duplicate prefixes, relative prefixes, parameter patterns,
    /// query/fragment delimiters, control characters, or dot segments.
    #[must_use]
    pub fn mount(self, prefix: impl Into<String>, app: impl Into<Arc<App>>) -> Self {
        self.add_mount(MountedApp::new(prefix.into(), app.into(), None))
    }

    /// Mount an independent application and expose its reverse routes under
    /// `name:operation_id`. Nested named mounts compose, e.g. `v1:admin:user`.
    /// An exact operation ID in the calling application takes precedence.
    /// Dispatch and the child's local operation IDs are the same as for [`Self::mount`].
    ///
    /// # Panics
    ///
    /// Panics for invalid or duplicate prefixes or names. Names must be
    /// nonempty, unique in this application and contain no colons.
    #[must_use]
    pub fn mount_named(
        self,
        prefix: impl Into<String>,
        name: impl Into<String>,
        app: impl Into<Arc<App>>,
    ) -> Self {
        let name = name.into();
        assert!(
            !name.is_empty() && !name.contains(':'),
            "application mount names must be nonempty and cannot contain ':'"
        );
        assert!(
            self.mounts
                .iter()
                .all(|mount| mount.name.as_ref() != Some(&name)),
            "duplicate application mount name {name}"
        );
        self.add_mount(MountedApp::new(prefix.into(), app.into(), Some(name)))
    }

    fn add_mount(mut self, mount: MountedApp) -> Self {
        assert!(
            !self
                .mounts
                .iter()
                .any(|existing| existing.prefix == mount.prefix),
            "duplicate application mount prefix {}",
            mount.prefix
        );
        self.mounts.push(mount);
        self
    }

    /// Adds a websocket route to the application.
    ///
    /// WebSocket routes are matched only when the server receives a valid
    /// websocket upgrade request. They do not appear in OpenAPI output.
    #[must_use]
    pub fn websocket<H, Fut>(self, path: impl Into<String>, handler: H) -> Self
    where
        H: Fn(&RequestContext, &mut Request, crate::websocket::WebSocket) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = Result<(), crate::websocket::WebSocketError>> + Send + 'static,
    {
        self.websocket_route_entry(WebSocketRouteEntry::new(path, handler))
    }

    /// Register a WebSocket entry with route-specific handshake settings.
    #[must_use]
    pub fn websocket_route_entry(mut self, entry: WebSocketRouteEntry) -> Self {
        self.ws_routes.push(entry);
        self
    }

    /// Adds a GET route.
    #[must_use]
    pub fn get<H, Fut, R>(self, path: impl Into<String>, handler: H) -> Self
    where
        H: Fn(&RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: crate::IntoResponse + 'static,
    {
        self.route(path, Method::Get, handler)
    }

    /// Adds a POST route.
    #[must_use]
    pub fn post<H, Fut, R>(self, path: impl Into<String>, handler: H) -> Self
    where
        H: Fn(&RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: crate::IntoResponse + 'static,
    {
        self.route(path, Method::Post, handler)
    }

    /// Adds a PUT route.
    #[must_use]
    pub fn put<H, Fut, R>(self, path: impl Into<String>, handler: H) -> Self
    where
        H: Fn(&RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: crate::IntoResponse + 'static,
    {
        self.route(path, Method::Put, handler)
    }

    /// Adds a DELETE route.
    #[must_use]
    pub fn delete<H, Fut, R>(self, path: impl Into<String>, handler: H) -> Self
    where
        H: Fn(&RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: crate::IntoResponse + 'static,
    {
        self.route(path, Method::Delete, handler)
    }

    /// Adds a PATCH route.
    #[must_use]
    pub fn patch<H, Fut, R>(self, path: impl Into<String>, handler: H) -> Self
    where
        H: Fn(&RequestContext, &mut Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: crate::IntoResponse + 'static,
    {
        self.route(path, Method::Patch, handler)
    }

    /// Adds middleware to the application.
    ///
    /// Middleware is executed in the order it is added:
    /// - `before` hooks run first-to-last
    /// - `after` hooks run last-to-first
    #[must_use]
    pub fn middleware<M: Middleware + 'static>(mut self, middleware: M) -> Self {
        self.middleware.push(Arc::new(middleware));
        self
    }

    /// Adds shared state to the application.
    ///
    /// State can be accessed by handlers through the `State<T>` extractor.
    #[must_use]
    pub fn state<T: Send + Sync + 'static>(mut self, state: T) -> Self {
        self.state.insert(state);
        self
    }

    /// Registers a custom exception handler for a specific error type.
    ///
    /// When an error of type `E` occurs during request handling, the registered
    /// handler will be called to convert it into a response.
    ///
    /// # Example
    ///
    /// ```ignore
    /// #[derive(Debug)]
    /// struct AuthError(String);
    ///
    /// impl std::fmt::Display for AuthError {
    ///     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    ///         write!(f, "Auth error: {}", self.0)
    ///     }
    /// }
    ///
    /// impl std::error::Error for AuthError {}
    ///
    /// let app = App::builder()
    ///     .exception_handler(|_ctx, err: AuthError| {
    ///         Response::with_status(StatusCode::UNAUTHORIZED)
    ///             .header("www-authenticate", b"Bearer".to_vec())
    ///             .body_json(&json!({"error": err.0}))
    ///     })
    ///     .build();
    /// ```
    #[must_use]
    pub fn exception_handler<E, H>(mut self, handler: H) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
        H: Fn(&RequestContext, E) -> Response + Send + Sync + 'static,
    {
        self.exception_handlers.register::<E>(handler);
        self
    }

    /// Sets the exception handlers registry.
    ///
    /// This replaces any previously registered handlers.
    #[must_use]
    pub fn exception_handlers(mut self, handlers: ExceptionHandlers) -> Self {
        self.exception_handlers = handlers;
        self
    }

    /// Uses default exception handlers for common error types.
    ///
    /// This registers handlers for:
    /// - [`HttpError`](crate::HttpError) → JSON response with status/detail
    /// - [`ValidationErrors`](crate::ValidationErrors) → 422 with error list
    #[must_use]
    pub fn with_default_exception_handlers(mut self) -> Self {
        self.exception_handlers = ExceptionHandlers::with_defaults();
        self
    }

    // =========================================================================
    // Lifecycle Hooks
    // =========================================================================

    /// Registers a synchronous startup hook.
    ///
    /// Startup hooks run before the server starts accepting connections,
    /// in the order they are registered (FIFO).
    ///
    /// # Example
    ///
    /// ```ignore
    /// let app = App::builder()
    ///     .on_startup(|| {
    ///         println!("Connecting to database...");
    ///         Ok(())
    ///     })
    ///     .on_startup(|| {
    ///         println!("Loading configuration...");
    ///         Ok(())
    ///     })
    ///     .build();
    /// ```
    #[must_use]
    pub fn on_startup<F>(mut self, hook: F) -> Self
    where
        F: FnOnce() -> Result<(), StartupHookError> + Send + 'static,
    {
        self.lifecycle.startup.push(StartupHook::sync(hook));
        self
    }

    /// Registers an async startup hook.
    ///
    /// Async startup hooks are awaited in registration order.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let app = App::builder()
    ///     .on_startup_async(|| async {
    ///         let pool = connect_to_database().await?;
    ///         Ok(())
    ///     })
    ///     .build();
    /// ```
    #[must_use]
    pub fn on_startup_async<F, Fut>(mut self, hook: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), StartupHookError>> + Send + 'static,
    {
        self.lifecycle.startup.push(StartupHook::async_fn(hook));
        self
    }

    /// Acquire an application resource and return its asynchronous teardown.
    ///
    /// Acquisition runs once in startup registration order. Teardown is armed
    /// only after acquisition succeeds, and runs in reverse registration order
    /// with ordinary shutdown hooks and included router lifespans. The returned
    /// callback can own the acquired resource directly; no shared cleanup slot
    /// is required in application code.
    ///
    /// A later startup failure still releases earlier successful acquisitions.
    /// Failed, skipped, or interrupted acquisitions do not arm teardown. Until
    /// it returns its callback, acquisition owns cancellation safety for any
    /// partially initialized resources. Native serving APIs run teardown after
    /// request draining, including failed or interrupted startup.
    ///
    /// ```ignore
    /// let app = App::builder()
    ///     .lifespan(|| async {
    ///         let resource = open_resource().await?;
    ///         let cleanup: CleanupFn = Box::new(move || Box::pin(async move {
    ///             resource.close().await;
    ///         }));
    ///         Ok(cleanup)
    ///     })
    ///     .build();
    /// ```
    #[must_use]
    pub fn lifespan<F, Fut>(mut self, acquire: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<CleanupFn, StartupHookError>> + Send + 'static,
    {
        self.lifecycle.lifespan(acquire);
        self
    }

    /// Registers a synchronous shutdown hook.
    ///
    /// Shutdown hooks run after the server stops accepting connections
    /// and all in-flight requests complete (or are cancelled).
    ///
    /// Shutdown hooks run in reverse registration order (LIFO), matching
    /// typical resource cleanup patterns (last acquired, first released).
    ///
    /// # Example
    ///
    /// ```ignore
    /// let app = App::builder()
    ///     .on_shutdown(|| {
    ///         println!("Closing database connections...");
    ///     })
    ///     .build();
    /// ```
    #[must_use]
    pub fn on_shutdown<F>(mut self, hook: F) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        self.lifecycle.on_shutdown(hook);
        self
    }

    /// Registers an async shutdown hook.
    ///
    /// Async and synchronous shutdown hooks share one reverse registration order
    /// (LIFO). Each async hook completes before the preceding hook starts.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let app = App::builder()
    ///     .on_shutdown_async(|| async {
    ///         flush_metrics().await;
    ///     })
    ///     .build();
    /// ```
    #[must_use]
    pub fn on_shutdown_async<F, Fut>(mut self, hook: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.lifecycle.on_shutdown_async(hook);
        self
    }

    /// Returns the number of registered startup hooks.
    #[must_use]
    pub fn startup_hook_count(&self) -> usize {
        self.lifecycle.startup.len()
    }

    /// Returns the number of registered shutdown hooks.
    #[must_use]
    pub fn shutdown_hook_count(&self) -> usize {
        self.lifecycle.shutdown.len()
    }

    /// Builds the application.
    ///
    /// This consumes the builder and returns the configured [`App`].
    ///
    /// # Panics
    ///
    /// Panics if route registration is invalid. Use [`Self::try_build`] to handle
    /// these startup errors explicitly. Invalid root paths or OpenAPI contracts
    /// also panic.
    #[must_use]
    pub fn build(self) -> App {
        self.try_build()
            .unwrap_or_else(|error| panic!("cannot build application: {error}"))
    }

    /// Build from a validated, explicit route collection.
    ///
    /// Route identities, patterns and conflicts are checked before generating
    /// schemas. Generated documentation endpoints are checked against user routes
    /// as well. HTTP and WebSocket routes have separate method/path namespaces.
    /// No runtime, listener or startup hook is started by this operation.
    ///
    /// # Errors
    ///
    /// Returns an actionable error for invalid or conflicting routes, mismatched
    /// handler metadata, or an empty application with [`Self::require_routes`].
    ///
    /// # Panics
    ///
    /// Invalid root paths or OpenAPI contracts retain their construction-time
    /// assertions, as do their individual configuration APIs.
    #[allow(clippy::too_many_lines)]
    pub fn try_build(mut self) -> Result<App, AppBuildError> {
        // AppConfig fields are public, so validate direct construction as well as setters.
        self.config.root_path = crate::routing::normalize_root_path(&self.config.root_path);
        self.mounts
            .sort_by_key(|mount| std::cmp::Reverse(mount.prefix.len()));
        // Builder-level API metadata (`title`/`version`/`description`) is
        // authoritative regardless of call order: it wins over both a later
        // `.config(AppConfig)` and the OpenApiConfig's own fields.
        if let Some(title) = self.api_title.take() {
            self.config.name.clone_from(&title);
            if let Some(openapi) = self.openapi_config.as_mut() {
                openapi.title = title;
            }
        }
        if let Some(version) = self.api_version.take() {
            self.config.version.clone_from(&version);
            if let Some(openapi) = self.openapi_config.as_mut() {
                openapi.version = version;
            }
        }
        let mut openapi_config = self.openapi_config.take().unwrap_or_else(|| {
            OpenApiConfig::new()
                .title(self.config.name.clone())
                .version(self.config.version.clone())
                .disable()
        });
        if let Some(description) = self.api_description.take() {
            openapi_config.description = Some(description);
        }

        if self.require_routes
            && self.routes.is_empty()
            && self.ws_routes.is_empty()
            && !self.mounts.iter().any(|mount| mount.app.has_user_routes())
        {
            return Err(AppBuildError::EmptyRoutes);
        }

        // Apply globals after all registrations, preserving builder-call order
        // independence and prepending them to already-wrapped router handlers.
        // Generated documentation routes are appended later and remain public.
        if !self.dependencies.is_empty() {
            self.routes = self
                .routes
                .into_iter()
                .map(|entry| entry.prepend_dependencies(self.dependencies.clone()))
                .collect();
        }

        // Resolve the finalized identity once, before dispatch or schema publication.
        // Entries remain in exactly the same order as the router's route indices.
        let mut router = Router::new();
        for entry in &self.routes {
            Self::register_route(&mut router, entry)?;
        }
        let mut ws_router = Router::new();
        for entry in &self.ws_routes {
            ws_router
                .add(Route::new(Method::Get, &entry.path))
                .map_err(|source| AppBuildError::WebSocketRoute { source })?;
        }

        // Preserve the user routes separately from generated documentation endpoints.
        let openapi_route_count = self.routes.len();
        let (openapi_spec, openapi_path) = if openapi_config.enabled {
            let spec = Self::generate_openapi_builder(
                &self.config,
                &self.routes,
                &self.webhooks,
                &self.state,
                &self.exception_handlers,
                &openapi_config,
            )
            .build();
            let spec_json = serde_json::to_value(&spec)
                .and_then(|value| serde_json::to_string_pretty(&value))
                .unwrap_or_else(|_| "{}".to_string());
            (
                Some(Arc::new(spec_json)),
                Some(openapi_config.openapi_path.clone()),
            )
        } else {
            (None, None)
        };

        // Add OpenAPI endpoint if spec was generated
        if let (Some(spec), Some(path)) = (&openapi_spec, &openapi_path) {
            let spec_clone = Arc::clone(spec);
            let configured_root = Arc::new(self.config.root_path.clone());
            let configured_servers = Arc::new(openapi_config.servers.clone());
            let include_root = self.config.root_path_in_servers;
            self.routes.push(RouteEntry::new(
                Method::Get,
                path.clone(),
                move |_ctx: &RequestContext, req: &mut Request| {
                    let spec = Arc::clone(&spec_clone);
                    let configured_root = Arc::clone(&configured_root);
                    let configured_servers = Arc::clone(&configured_servers);
                    let root_path = req.root_path().to_owned();
                    async move {
                        Self::openapi_response(
                            &spec,
                            &root_path,
                            &configured_root,
                            include_root,
                            &configured_servers,
                        )
                    }
                },
            ));
        }

        // Add interactive docs endpoints (Swagger UI / ReDoc) if configured and OpenAPI is enabled.
        //
        // These are appended after OpenAPI generation so they do not appear in the OpenAPI spec.
        if let (Some(openapi_url), Some(docs_config)) = (openapi_path.clone(), self.docs_config) {
            let docs_path = docs_config.docs_path.clone();
            let redoc_path = docs_config.redoc_path.clone();
            // Render public URLs using the current mount, while keeping routes local.
            let docs_config = Arc::new(docs_config);
            let openapi_url = Arc::new(openapi_url);

            if let Some(docs_path) = docs_path {
                let cfg = Arc::clone(&docs_config);
                let url = Arc::clone(&openapi_url);
                self.routes.push(RouteEntry::new(
                    Method::Get,
                    docs_path.clone(),
                    move |_ctx: &RequestContext, req: &mut Request| {
                        let mut cfg = (*cfg).clone();
                        cfg.docs_path = cfg
                            .docs_path
                            .as_ref()
                            .map(|path| format!("{}{path}", req.root_path()));
                        let url = format!("{}{url}", req.root_path());
                        async move { crate::docs::swagger_ui_response(&cfg, &url) }
                    },
                ));

                // FastAPI uses `/docs/oauth2-redirect` by default, relative to docs_path.
                let docs_prefix = docs_path.trim_end_matches('/');
                let oauth2_redirect_path = if docs_prefix.is_empty() {
                    "/oauth2-redirect".to_string()
                } else {
                    format!("{docs_prefix}/oauth2-redirect")
                };
                self.routes.push(RouteEntry::new(
                    Method::Get,
                    oauth2_redirect_path,
                    |_ctx: &RequestContext, _req: &mut Request| async move {
                        crate::docs::oauth2_redirect_response()
                    },
                ));
            }

            if let Some(redoc_path) = redoc_path {
                let cfg = Arc::clone(&docs_config);
                let url = Arc::clone(&openapi_url);
                self.routes.push(RouteEntry::new(
                    Method::Get,
                    redoc_path,
                    move |_ctx: &RequestContext, req: &mut Request| {
                        let cfg = Arc::clone(&cfg);
                        let url = format!("{}{url}", req.root_path());
                        async move { crate::docs::redoc_response(&cfg, &url) }
                    },
                ));
            }
        }

        let mut middleware_stack = MiddlewareStack::with_capacity(self.middleware.len());
        for mw in self.middleware {
            middleware_stack.push_arc(mw);
        }

        // Check generated routes against the already validated user collection.
        for entry in &self.routes[openapi_route_count..] {
            Self::register_route(&mut router, entry)?;
        }
        let mut url_registry = crate::routing::UrlRegistry::with_root_path(&self.config.root_path);
        for route in router.routes() {
            url_registry.register(&route.operation_id, &route.path);
        }

        for mount in &self.mounts {
            if let Some(name) = &mount.name {
                url_registry.register_mount(
                    name.clone(),
                    mount.public_prefix.clone(),
                    Arc::clone(&mount.app.url_registry),
                );
            }
        }

        for entry in &self.ws_routes {
            if let Some(name) = &entry.name {
                url_registry.register(name, &entry.path);
            }
        }

        let shutdown_hooks = CleanupStack::new();
        for hook in self.lifecycle.shutdown {
            shutdown_hooks.push(hook);
        }

        Ok(App {
            config: self.config,
            routes: self.routes,
            webhooks: self.webhooks,
            ws_routes: self.ws_routes,
            mounts: self.mounts,
            dependencies: self.dependencies,
            router,
            ws_router,
            url_registry: Arc::new(url_registry),
            middleware: middleware_stack,
            state: Arc::new(self.state),
            exception_handlers: Arc::new(self.exception_handlers),
            dependency_overrides: Arc::new(crate::dependency::DependencyOverrides::new()),
            startup_hooks: Arc::new(StartupHooks::new(self.lifecycle.startup)),
            shutdown_hooks,
            openapi_config,
            openapi_route_count,
            openapi_spec,
        })
    }

    fn register_route(router: &mut Router, entry: &RouteEntry) -> Result<(), AppBuildError> {
        let route = if let Some(meta) = entry.route_meta() {
            if entry.method != meta.method || entry.path != meta.path {
                return Err(AppBuildError::RouteMetadataMismatch {
                    method: entry.method,
                    path: entry.path.clone(),
                    metadata_method: meta.method,
                    metadata_path: meta.path.clone(),
                });
            }
            meta.clone()
        } else {
            Route::new(entry.method, &entry.path)
        };
        router
            .add(route)
            .map_err(|source| AppBuildError::Route { source })?;
        let registered = router
            .routes()
            .last()
            .expect("router.add appends the validated route");
        Self::validate_path_inputs(entry, registered)
    }

    fn validate_path_inputs(entry: &RouteEntry, route: &Route) -> Result<(), AppBuildError> {
        let inputs = &entry.openapi;
        if inputs.binds_all_path_parameters && route.path_params.is_empty() {
            return Err(AppBuildError::MissingPathParameters {
                method: entry.method,
                path: entry.path.clone(),
            });
        }
        let mut required: Vec<_> = inputs.bound_path_parameters.iter().collect();
        required.sort_unstable();
        for name in required {
            if !route
                .path_params
                .iter()
                .any(|capture| &capture.name == name)
            {
                return Err(AppBuildError::MissingPathParameter {
                    method: entry.method,
                    path: entry.path.clone(),
                    name: name.clone(),
                });
            }
        }
        for capture in &route.path_params {
            if inputs.required_path_parameters.contains(&capture.name)
                && !inputs.binds_all_path_parameters
                && !inputs.bound_path_parameters.contains(&capture.name)
            {
                return Err(AppBuildError::UnboundPathParameter {
                    method: entry.method,
                    path: entry.path.clone(),
                    name: capture.name.clone(),
                });
            }
        }
        for model in &inputs.path_models {
            // Serde object aliases need not appear in a model's documentation
            // schema. Named PathParam inputs have an exact contract above;
            // grouped objects retain their deserializer's accepted names.
            if let fastapi_openapi::Schema::Tuple(tuple) = model {
                let actual = route.path_params.len();
                if actual < tuple.min_items || actual > tuple.max_items {
                    return Err(AppBuildError::PathTupleArity {
                        method: entry.method,
                        path: entry.path.clone(),
                        expected: if actual < tuple.min_items {
                            tuple.min_items
                        } else {
                            tuple.max_items
                        },
                        actual,
                    });
                }
            }
        }
        Ok(())
    }

    /// Rebase only the implicit server URL for the current mount. Explicitly
    /// configured servers and the child's standalone document remain untouched.
    fn openapi_response(
        spec: &str,
        root_path: &str,
        configured_root: &str,
        include_root: bool,
        configured_servers: &[(String, Option<String>)],
    ) -> Response {
        if root_path == configured_root {
            return Response::ok()
                .header("content-type", b"application/json".to_vec())
                .body(crate::response::ResponseBody::Bytes(
                    spec.as_bytes().to_vec(),
                ));
        }
        let Ok(serde_json::Value::Object(mut document)) = serde_json::from_str(spec) else {
            return Response::internal_error();
        };
        let mut servers = Vec::new();
        if include_root
            && !root_path.is_empty()
            && !configured_servers.iter().any(|(url, _)| url == root_path)
        {
            servers.push(serde_json::json!({"url": root_path}));
        }
        for (url, description) in configured_servers {
            let mut server = serde_json::json!({"url": url});
            if let Some(description) = description {
                server["description"] = serde_json::Value::String(description.clone());
            }
            servers.push(server);
        }
        if servers.is_empty() {
            document.remove("servers");
        } else {
            document.insert("servers".to_owned(), serde_json::Value::Array(servers));
        }
        let bytes = serde_json::to_string_pretty(&document)
            .unwrap_or_else(|_| "{}".to_string())
            .into_bytes();
        Response::ok()
            .header("content-type", b"application/json".to_vec())
            .body(crate::response::ResponseBody::Bytes(bytes))
    }

    /// Populate the shared OpenAPI builder without final security validation.
    fn generate_openapi_builder(
        app_config: &AppConfig,
        routes: &[RouteEntry],
        webhooks: &[(String, RouteEntry)],
        state: &StateContainer,
        exception_handlers: &ExceptionHandlers,
        config: &OpenApiConfig,
    ) -> fastapi_openapi::OpenApiBuilder {
        use fastapi_openapi::OpenApiBuilder;

        let mut builder = OpenApiBuilder::new(&config.title, &config.version);

        // Add description if provided
        if let Some(ref desc) = config.description {
            builder = builder.description(desc);
        }

        // Add servers
        if app_config.root_path_in_servers
            && !app_config.root_path.is_empty()
            && !config
                .servers
                .iter()
                .any(|(url, _)| url == &app_config.root_path)
        {
            builder = builder.server(&app_config.root_path, None);
        }
        for (url, desc) in &config.servers {
            builder = builder.server(url, desc.clone());
        }

        // Add tags
        for (name, desc) in &config.tags {
            builder = builder.tag(name, desc.clone());
        }

        // Merge definitions before publishing any ambiguous component aliases.
        let mut schemas = HashMap::new();

        // Both contracts use the same schemas, response metadata and security registry.
        let entries = routes.iter().map(|entry| (None, entry)).chain(
            webhooks
                .iter()
                .map(|(name, entry)| (Some(name.as_str()), entry)),
        );
        for (webhook, entry) in entries {
            if !entry.include_in_schema {
                continue;
            }
            for (name, schema) in &entry.openapi.schemas {
                insert_openapi_schema(&mut schemas, name.clone(), schema.clone());
            }
            let security: Vec<_> = entry
                .openapi
                .security
                .iter()
                .filter_map(|metadata| metadata(state))
                .collect();
            for metadata in &security {
                let scheme = entry
                    .openapi
                    .security_schemes
                    .get(&metadata.name)
                    .unwrap_or(&metadata.scheme);
                builder = builder.security_scheme(&metadata.name, scheme.clone());
            }
            for (name, scheme) in &entry.openapi.security_schemes {
                builder = builder.security_scheme(name, scheme.clone());
            }
            let fallback = entry
                .route_meta()
                .is_none()
                .then(|| Route::new(entry.method, &entry.path));
            if let Some(route) = entry.route_meta().or(fallback.as_ref()) {
                let operation = match webhook {
                    Some(name) => builder.add_webhook(name, route),
                    None => {
                        let Some(operation) = builder.add_route(route) else {
                            continue;
                        };
                        operation
                    }
                };
                if let Some((status, response)) = &entry.openapi.success_response {
                    // add_route supplies a placeholder 200 when there are no declarations.
                    if route.responses.is_empty() {
                        operation.responses.remove("200");
                    }
                    operation
                        .responses
                        .entry(status.as_u16().to_string())
                        .or_insert_with(|| response.clone());
                }
                entry
                    .openapi
                    .apply(operation, route, exception_handlers, state);
                RouteOpenApi::apply_security(&security, operation);
            }
        }

        for (name, schema) in schemas {
            builder.registry().register(name, schema);
        }
        builder
    }
}

impl std::fmt::Debug for AppBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppBuilder")
            .field("config", &self.config)
            .field("routes", &self.routes.len())
            .field("dependencies", &self.dependencies.len())
            .field("middleware", &self.middleware.len())
            .field("state", &self.state)
            .field("exception_handlers", &self.exception_handlers)
            .field("startup_hooks", &self.lifecycle.startup.len())
            .field("shutdown_hooks", &self.shutdown_hook_count())
            .finish()
    }
}

/// A configured web application.
///
/// The `App` holds all routes, middleware, state, and lifecycle hooks,
/// and provides methods to handle incoming requests.
pub struct App {
    config: AppConfig,
    routes: Vec<RouteEntry>,
    webhooks: Vec<(String, RouteEntry)>,
    ws_routes: Vec<WebSocketRouteEntry>,
    mounts: Vec<MountedApp>,
    /// Global guards retained for admission of WebSocket sessions.
    dependencies: Vec<crate::api_router::RouterDependency>,
    router: Router,
    ws_router: Router,
    url_registry: Arc<crate::routing::UrlRegistry>,
    middleware: MiddlewareStack,
    state: Arc<StateContainer>,
    exception_handlers: Arc<ExceptionHandlers>,
    dependency_overrides: Arc<crate::dependency::DependencyOverrides>,
    startup_hooks: Arc<StartupHooks>,
    shutdown_hooks: CleanupStack,
    /// Effective metadata retained for explicit generation when serving is disabled.
    openapi_config: OpenApiConfig,
    /// Number of user routes before generated documentation endpoints were appended.
    openapi_route_count: usize,
    /// The generated OpenAPI specification (if enabled).
    openapi_spec: Option<Arc<String>>,
}

impl App {
    fn has_user_routes(&self) -> bool {
        self.openapi_route_count > 0
            || !self.ws_routes.is_empty()
            || self.mounts.iter().any(|mount| mount.app.has_user_routes())
    }

    /// Creates a new application builder.
    #[must_use]
    pub fn builder() -> AppBuilder {
        AppBuilder::new()
    }

    /// Generate an external URL path using a route's OpenAPI operation ID.
    ///
    /// Applies this application's `root_path` and percent-encodes parameters.
    /// Macro routes may set `operation_id`; fluent routes use the ID generated
    /// by [`fastapi_router::Route::new`]. No host or proxy header is trusted here.
    pub fn url_for(
        &self,
        operation_id: &str,
        params: &[(&str, &str)],
        query: &[(&str, &str)],
    ) -> Result<String, crate::routing::UrlError> {
        self.url_registry.url_for(operation_id, params, query)
    }

    /// Install application services before either HTTP or WebSocket middleware.
    pub(crate) fn prepare_request(&self, req: &mut Request) {
        req.insert_extension(crate::extract::AppState::from_container(Arc::clone(
            &self.state,
        )));
        req.insert_extension(Arc::clone(&self.exception_handlers));
        req.insert_extension(Arc::clone(&self.url_registry));
    }

    /// Create an in-process test client for this app.
    ///
    /// This takes `Arc<Self>` so tests can keep using shared `Arc<App>` values
    /// without extra boilerplate.
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn test_client(self: Arc<Self>) -> crate::testing::TestClient<Arc<Self>> {
        crate::testing::TestClient::new(self)
    }

    /// Create an in-process test client with a deterministic seed.
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn test_client_with_seed(
        self: Arc<Self>,
        seed: u64,
    ) -> crate::testing::TestClient<Arc<Self>> {
        crate::testing::TestClient::with_seed(self, seed)
    }

    /// Returns the application configuration.
    #[must_use]
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Returns the number of registered routes.
    #[must_use]
    pub fn route_count(&self) -> usize {
        self.routes.len()
    }

    /// Returns the number of registered websocket routes, including mounted apps.
    #[must_use]
    pub fn websocket_route_count(&self) -> usize {
        self.mounts
            .iter()
            .fold(self.ws_routes.len(), |count, mount| {
                count.saturating_add(mount.app.websocket_route_count())
            })
    }

    /// Returns true if a WebSocket path can match or redirect under the
    /// configured trailing-slash mode. Admission applies the same resolution.
    #[must_use]
    pub fn has_websocket_route(&self, path: &str) -> bool {
        if matches!(
            self.ws_router.lookup(path, Method::Get),
            RouteLookup::NotFound
        ) && let Some((mount, local)) = self
            .mounts
            .iter()
            .find_map(|mount| mount.local_path(path).map(|local| (mount, local)))
        {
            return mount.app.has_websocket_route(local);
        }
        matches!(
            resolve_app_route(
                &self.ws_router,
                path,
                Method::Get,
                self.config.trailing_slash_mode,
                |index| self.ws_routes.get(index),
            )
            .target,
            AppRouteTarget::Matched(Some(_)) | AppRouteTarget::Redirect(_)
        )
    }

    /// Returns an iterator over route metadata (method, path).
    ///
    /// This is useful for generating OpenAPI specifications or debugging.
    pub fn routes(&self) -> impl Iterator<Item = (Method, &str)> {
        self.routes.iter().map(|r| (r.method, r.path.as_str()))
    }

    /// Returns the generated OpenAPI specification JSON, if OpenAPI is enabled.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let app = App::builder()
    ///     .openapi(OpenApiConfig::new().title("My API"))
    ///     .build();
    ///
    /// if let Some(spec) = app.openapi_spec() {
    ///     println!("OpenAPI spec: {}", spec);
    /// }
    /// ```
    #[must_use]
    pub fn openapi_spec(&self) -> Option<&str> {
        self.openapi_spec.as_ref().map(|s| s.as_str())
    }

    /// Creates a builder containing the application's complete OpenAPI contract.
    ///
    /// Includes registered operations, schemas, security schemes, exception responses,
    /// servers, and tags. Generated documentation endpoints are excluded. Generation
    /// is available on demand even when serving OpenAPI documentation is disabled.
    ///
    /// # Panics
    ///
    /// Panics if routes define conflicting security schemes with the same name.
    #[must_use]
    pub fn openapi_builder(&self) -> fastapi_openapi::OpenApiBuilder {
        AppBuilder::generate_openapi_builder(
            &self.config,
            &self.routes[..self.openapi_route_count],
            &self.webhooks,
            &self.state,
            &self.exception_handlers,
            &self.openapi_config,
        )
    }

    /// Returns the shared state container.
    #[must_use]
    pub fn state(&self) -> &Arc<StateContainer> {
        &self.state
    }

    /// Gets a reference to shared state of type T.
    pub fn get_state<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.state.get::<T>()
    }

    /// Returns the exception handlers registry.
    #[must_use]
    pub fn exception_handlers(&self) -> &Arc<ExceptionHandlers> {
        &self.exception_handlers
    }

    /// Register a fixed override value for a dependency type.
    ///
    /// This is a test-focused convenience API; production code typically wires
    /// dependencies via [`crate::dependency::FromDependency`] implementations.
    pub fn override_dependency_value<T>(&self, value: T)
    where
        T: crate::dependency::FromDependency,
    {
        self.dependency_overrides.insert_value(value);
    }

    /// Clear all registered dependency overrides.
    pub fn clear_dependency_overrides(&self) {
        self.dependency_overrides.clear();
    }

    /// Returns the shared dependency overrides registry.
    #[must_use]
    pub fn dependency_overrides(&self) -> Arc<crate::dependency::DependencyOverrides> {
        Arc::clone(&self.dependency_overrides)
    }

    /// Take request-scoped background tasks (if any) from a request.
    ///
    /// The HTTP server calls this after writing the response so any deferred work
    /// runs outside the main request handler path.
    pub fn take_background_tasks(req: &mut Request) -> Option<crate::request::BackgroundTasks> {
        req.take_extension::<crate::request::BackgroundTasks>()
    }

    /// Handles an error using registered exception handlers.
    ///
    /// If a handler is registered for the error type, it will be invoked.
    /// Otherwise, returns `None`.
    pub fn handle_error<E>(&self, ctx: &RequestContext, err: E) -> Option<Response>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        self.exception_handlers.handle(ctx, err)
    }

    /// Handles an error, returning a 500 response if no handler is registered.
    pub fn handle_error_or_default<E>(&self, ctx: &RequestContext, err: E) -> Response
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        self.exception_handlers.handle_or_default(ctx, err)
    }

    /// Handles an incoming request.
    ///
    /// This matches the request against registered routes, runs middleware,
    /// and returns the response. Middleware wraps routing responses too,
    /// including 404, 405, and automatic OPTIONS. Matched path parameters
    /// are available to middleware before hooks.
    ///
    /// Function-scoped dependency resources are finalized before returning the
    /// response. The caller owns response consumption and request finalization:
    /// execute background tasks after the response, then await
    /// `ctx.run_request_cleanups()`. The HTTP server and TestClient do this
    /// automatically. Request-scoped resources remain available to streamed
    /// bodies and background tasks.
    pub async fn handle(&self, ctx: &RequestContext, req: &mut Request) -> Response {
        let response = self.dispatch_http(ctx, req).await;
        ctx.run_function_cleanups().await;
        response
    }

    fn mounted_handler<'a>(
        &'a self,
        req: &Request,
        websocket_accept: Option<&'a str>,
    ) -> Option<RouteHandler<'a>> {
        self.mounts.iter().find_map(|mount| {
            let path = mount.local_path(req.path())?.to_owned();
            Some(RouteHandler::Mounted {
                mount,
                path,
                root_path: format!("{}{}", req.root_path(), mount.public_prefix),
                parent_body_limit: self.config.max_body_size,
                websocket_accept,
            })
        })
    }

    /// Child dispatch does not finalize function dependencies before parent middleware.
    /// Boxing also bounds the future type for arbitrarily nested mounts.
    fn dispatch_http<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            self.prepare_request(req);
            let mounted = if !self.mounts.is_empty()
                && matches!(
                    self.router.lookup(req.path(), req.method()),
                    RouteLookup::NotFound
                ) {
                self.mounted_handler(req, None)
            } else {
                None
            };
            let handler = if let Some(handler) = mounted {
                let _ = req.take_extension::<crate::extract::PathParams>();
                handler
            } else {
                let selected = resolve_app_route(
                    &self.router,
                    req.path(),
                    req.method(),
                    self.config.trailing_slash_mode,
                    |index| self.routes.get(index),
                );
                match selected.store_params(req) {
                    AppRouteTarget::Matched(Some(entry)) => RouteHandler::Matched(entry),
                    // This should never happen if router and routes are in sync.
                    AppRouteTarget::Matched(None) => RouteHandler::RoutingResponse {
                        status: StatusCode::INTERNAL_SERVER_ERROR,
                        allow: None,
                    },
                    AppRouteTarget::MethodNotAllowed(allowed) => {
                        // Auto-handle `OPTIONS` by returning 204 with an `Allow` header.
                        // For other methods, return 405 with the `Allow` header.
                        if req.method() == Method::Options {
                            let mut methods = allowed.methods().to_vec();
                            if !methods.contains(&Method::Options) {
                                methods.push(Method::Options);
                            }
                            let allow = fastapi_router::AllowedMethods::new(methods);
                            RouteHandler::RoutingResponse {
                                status: StatusCode::NO_CONTENT,
                                allow: Some(allow.header_value()),
                            }
                        } else {
                            RouteHandler::RoutingResponse {
                                status: StatusCode::METHOD_NOT_ALLOWED,
                                allow: Some(allowed.header_value()),
                            }
                        }
                    }
                    AppRouteTarget::Redirect(path) => RouteHandler::slash_redirect(req, &path),
                    AppRouteTarget::NotFound => RouteHandler::RoutingResponse {
                        status: StatusCode::NOT_FOUND,
                        allow: None,
                    },
                }
            };

            // The transport normally enforces this before constructing the request.
            // Apply it here too for TestClient and embedders, including routes that
            // never extract a body. Preserve routing metadata and middleware hooks.
            let body_size = match req.body() {
                crate::request::Body::Empty => Some(0),
                crate::request::Body::Bytes(bytes) => Some(bytes.len()),
                crate::request::Body::Stream { content_length, .. } => *content_length,
            };
            let body_limit = self.config.max_body_size.min(ctx.max_body_size());
            let handler = match body_size {
                Some(size) if size > body_limit => RouteHandler::PayloadTooLarge {
                    size,
                    limit: body_limit,
                },
                _ => handler,
            };
            self.middleware.execute(&handler, ctx, req).await
        })
    }

    /// Runs application middleware before accepting a WebSocket handshake.
    ///
    /// The transport validates the upgrade headers and supplies the computed
    /// `Sec-WebSocket-Accept` value. Application state and matched path parameters
    /// are available to middleware, just as for HTTP routes. The terminal handler
    /// returns 101, and all applicable `after` hooks run before it is written. A
    /// middleware rejection must be sent as an ordinary HTTP response.
    ///
    /// Only a final 101 from an admitted route permits [`Self::handle_websocket`].
    /// Keep the same request and context for both phases so dependencies acquired
    /// during admission remain alive until the session has completed.
    pub async fn handle_websocket_upgrade(
        &self,
        ctx: &RequestContext,
        req: &mut Request,
        accept: &str,
    ) -> Response {
        let _ = req.take_extension::<AdmittedWebSocketRoute>();
        let Some(offers) = crate::websocket::OfferedSubprotocols::parse(
            req.headers().get_all("sec-websocket-protocol"),
        ) else {
            return Response::with_status(StatusCode::BAD_REQUEST);
        };
        req.insert_extension(offers);
        let response = self.dispatch_websocket_upgrade(ctx, req, accept).await;
        let offers = req.take_extension::<crate::websocket::OfferedSubprotocols>();
        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            let Some((offers, admitted)) = offers.zip(req.get_extension_mut::<AdmittedWebSocketRoute>()) else {
                let _ = req.take_extension::<AdmittedWebSocketRoute>();
                return Response::with_status(StatusCode::INTERNAL_SERVER_ERROR);
            };
            let fields = response.headers().iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-protocol"))
                .map(|(_, value)| value.as_slice());
            match offers.selection(fields, admitted.subprotocol.as_deref()) {
                Ok(protocol) => admitted.subprotocol = protocol,
                Err(()) => {
                    let _ = req.take_extension::<AdmittedWebSocketRoute>();
                    return Response::with_status(StatusCode::INTERNAL_SERVER_ERROR);
                }
            }
        }
        response
    }

    fn dispatch_websocket_upgrade<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
        accept: &'a str,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            self.prepare_request(req);
            let _ = req.take_extension::<AdmittedWebSocketRoute>();
            let mounted = if !self.mounts.is_empty()
                && matches!(
                    self.ws_router.lookup(req.path(), req.method()),
                    RouteLookup::NotFound
                ) {
                self.mounted_handler(req, Some(accept))
            } else {
                None
            };
            let handler = if let Some(handler) = mounted {
                let _ = req.take_extension::<crate::extract::PathParams>();
                handler
            } else {
                let selected = resolve_app_route(
                    &self.ws_router,
                    req.path(),
                    req.method(),
                    self.config.trailing_slash_mode,
                    |index| self.ws_routes.get(index),
                );
                match selected.store_params(req) {
                    AppRouteTarget::Matched(Some(entry)) => RouteHandler::WebSocketUpgrade {
                        entry,
                        accept,
                        dependencies: &self.dependencies,
                    },
                    AppRouteTarget::Matched(None) => RouteHandler::RoutingResponse {
                        status: StatusCode::INTERNAL_SERVER_ERROR,
                        allow: None,
                    },
                    AppRouteTarget::MethodNotAllowed(allowed) => RouteHandler::RoutingResponse {
                        status: StatusCode::METHOD_NOT_ALLOWED,
                        allow: Some(allowed.header_value()),
                    },
                    AppRouteTarget::Redirect(path) => RouteHandler::slash_redirect(req, &path),
                    AppRouteTarget::NotFound => RouteHandler::RoutingResponse {
                        status: StatusCode::NOT_FOUND,
                        allow: None,
                    },
                }
            };
            let response = self.middleware.execute(&handler, ctx, req).await;
            if response.status() != StatusCode::SWITCHING_PROTOCOLS {
                let _ = req.take_extension::<AdmittedWebSocketRoute>();
            } else if req.get_extension::<AdmittedWebSocketRoute>().is_none() {
                // A middleware-generated 101 must not bypass the remaining admission
                // chain or cause the transport to upgrade without a selected handler.
                return Response::with_status(StatusCode::INTERNAL_SERVER_ERROR);
            }
            response
        })
    }

    /// Runs the WebSocket route admitted by [`Self::handle_websocket_upgrade`].
    ///
    /// The HTTP server calls this only after writing the accepted 101 response.
    /// Middleware has already run around the handshake; it is not repeated for
    /// the session. The caller finalizes the original request after completion.
    pub async fn handle_websocket(
        &self,
        ctx: &RequestContext,
        req: &mut Request,
        mut ws: crate::websocket::WebSocket,
    ) -> Result<(), crate::websocket::WebSocketError> {
        let result = match req.take_extension::<AdmittedWebSocketRoute>() {
            Some(admitted) => {
                // The accepted session retains the child's providers and services,
                // but its handshake deadline must not expire an established socket.
                let context = admitted.context.without_deadline();
                if !std::ptr::eq(
                    ctx.function_cleanup_stack(),
                    context.function_cleanup_stack(),
                ) {
                    // The transport may have drained handshake function resources.
                    // Session acquisitions need their own cancellation fallback.
                    let function = context.clone();
                    ctx.function_cleanup_stack().push(Box::new(move || {
                        Box::pin(async move {
                            function.run_function_cleanups().await;
                        })
                    }));
                }
                ws.subprotocol = admitted.subprotocol;
                let mut scope = ApplicationRequestScope::enter(req, admitted.request_state);
                let result = admitted.entry.call(&context, scope.request(), ws).await;
                context.run_function_cleanups().await;
                result
            }
            None => Err(crate::websocket::WebSocketError::Protocol(
                "websocket handshake was not admitted",
            )),
        };
        ctx.run_function_cleanups().await;
        result
    }

    // =========================================================================
    // Lifecycle Hook Execution
    // =========================================================================

    /// Runs all startup hooks.
    ///
    /// Hooks run in registration order (FIFO). If a hook returns an error
    /// with `abort: true`, execution stops and returns `StartupOutcome::Aborted`.
    /// A panic while constructing, polling, or dropping a startup future is
    /// reported as a fatal startup error. Unstarted callbacks are discarded.
    ///
    /// Hooks run once. Concurrent callers wait for the same execution and
    /// repeated calls return its original success, warnings, or fatal error.
    /// Dropping the first caller cancels pending startup, discards unstarted
    /// callbacks, and retains a fatal interrupted outcome for later callers.
    /// Dropping a waiting caller does not cancel the owner.
    ///
    /// # Returns
    ///
    /// - `StartupOutcome::Success` if all hooks succeeded
    /// - `StartupOutcome::PartialSuccess` if some hooks had non-fatal errors
    /// - `StartupOutcome::Aborted` if a fatal hook error occurred
    pub async fn run_startup_hooks(&self) -> StartupOutcome {
        self.startup_hooks.run().await
    }

    /// Runs all shutdown hooks.
    ///
    /// Synchronous and asynchronous hooks run in one reverse registration order
    /// (LIFO). A panic while constructing, polling, or dropping one hook does not
    /// prevent the remaining hooks from running.
    /// Pending startup is cancelled and its future is dropped before any
    /// teardown runs. Shutdown does not need the original startup caller to be
    /// polled again. Shutdown prevents further startup hooks from beginning;
    /// an already-running acquisition poll must yield cooperatively, and a late
    /// successful acquisition immediately releases its resource.
    ///
    /// If the caller cancels this future, the pending hook future and unstarted
    /// callbacks remain on the application. Calling this method again resumes
    /// the same future without repeating completed work. Dropping the application
    /// itself does not execute asynchronous cleanup.
    pub async fn run_shutdown_hooks(&self) {
        self.startup_hooks.stop().await;
        self.shutdown_hooks.run_cleanups().await;
    }

    /// Run shutdown hooks with an independent teardown deadline.
    ///
    /// The allowance starts when polled, after the server has drained and joined
    /// its connections. Caller cancellation and an expired serving deadline do
    /// not suppress cleanup. Returns `true` when all hooks have been attempted;
    /// returns `false` when time expires, after releasing the pending hook and
    /// every unstarted callback without invoking them. Hook panics remain isolated
    /// as in [`Self::run_shutdown_hooks`].
    ///
    /// Dropping this future before completion preserves unfinished hooks on the
    /// application for a later owner to resume. A missing timer also preserves
    /// them; the final owner can call [`Self::discard_shutdown_hooks`] if it cannot
    /// resume. A zero allowance discards hooks without requiring a timer. User
    /// callbacks must yield cooperatively for the deadline to take effect.
    pub async fn run_shutdown_hooks_bounded(
        &self,
        cx: &asupersync::Cx,
        allowance: std::time::Duration,
    ) -> Result<bool, asupersync::time::SleepError> {
        if self.shutdown_hooks.is_empty() && !self.startup_hooks.needs_stop() {
            self.startup_hooks.interrupt();
            return Ok(true);
        }
        let completed = match crate::shutdown::run_with_cleanup_timeout(
            cx,
            allowance,
            self.run_shutdown_hooks(),
        )
        .await
        {
            Ok(result) => result.is_some(),
            Err(error) => {
                // A missing timer cannot authorize teardown, but startup must
                // still stop before a later owner resumes or discards cleanup.
                self.startup_hooks.interrupt();
                return Err(error);
            }
        };
        if !completed {
            self.discard_shutdown_hooks();
        }
        Ok(completed)
    }

    /// Release unfinished shutdown hooks without executing asynchronous work.
    ///
    /// Use this only after the final cleanup owner's allowance expires or its
    /// required capability is unavailable. Each callback is dropped separately
    /// so one unwinding destructor cannot prevent later resources from release.
    /// Returns the number of callbacks whose destruction was attempted.
    pub fn discard_shutdown_hooks(&self) -> usize {
        self.startup_hooks.interrupt();
        self.shutdown_hooks.discard_all()
    }

    /// Transfers shutdown hooks to a [`ShutdownController`].
    ///
    /// This moves all registered shutdown hooks to the controller, which
    /// will run them during the appropriate shutdown phase.
    ///
    /// Call this when integrating with the server's shutdown mechanism.
    pub fn transfer_shutdown_hooks(&self, controller: &ShutdownController) {
        // take_cleanups returns LIFO; the controller expects registration order.
        // This also transfers a retained future after an interrupted drain.
        let mut callbacks = self.shutdown_hooks.take_cleanups();
        if callbacks.is_empty() && self.startup_hooks.needs_stop() {
            // A pending startup also needs an owner when no explicit teardown
            // was registered. The controller must not leave that work live.
            callbacks.push(Box::new(|| Box::pin(std::future::ready(()))));
        }
        for hook in callbacks.into_iter().rev() {
            let startup = TransferredStartup(Arc::clone(&self.startup_hooks));
            controller.register_async_hook(Box::new(move || {
                let startup = startup.stop();
                if startup.is_complete() {
                    hook()
                } else {
                    Box::pin(async move {
                        startup.stop().await;
                        hook().await;
                    })
                }
            }));
        }
    }

    /// Returns the number of pending startup hooks.
    #[must_use]
    pub fn pending_startup_hooks(&self) -> usize {
        self.startup_hooks.pending_count()
    }

    /// Returns the number of pending shutdown hooks.
    #[must_use]
    pub fn pending_shutdown_hooks(&self) -> usize {
        self.shutdown_hooks.len()
    }
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("config", &self.config)
            .field("routes", &self.routes.len())
            .field("middleware", &self.middleware.len())
            .field("state", &self.state)
            .field("exception_handlers", &self.exception_handlers)
            .field("startup_hooks", &self.pending_startup_hooks())
            .field("shutdown_hooks", &self.pending_shutdown_hooks())
            .finish()
    }
}

// Allow `App` to be used anywhere a middleware `Handler` is expected (e.g. TestClient).
impl Handler for App {
    fn call<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move { self.handle(ctx, req).await })
    }

    fn dependency_overrides(&self) -> Option<Arc<crate::dependency::DependencyOverrides>> {
        Some(Arc::clone(&self.dependency_overrides))
    }

    fn max_body_size(&self) -> Option<usize> {
        Some(self.config.max_body_size)
    }

    fn request_timeout_ms(&self) -> Option<u64> {
        Some(self.config.request_timeout_ms)
    }
}

/// Keep route identity borrowed from the application's registered entries while
/// owning captures that may come from a temporary alternate path.
struct AppRouteLookup<'a, T> {
    target: AppRouteTarget<'a, T>,
    params: Vec<(String, String)>,
}

enum AppRouteTarget<'a, T> {
    Matched(Option<&'a T>),
    MethodNotAllowed(fastapi_router::AllowedMethods),
    Redirect(String),
    NotFound,
}

impl<'a, T> AppRouteLookup<'a, T> {
    fn from_lookup(lookup: RouteLookup<'_>, select: &impl Fn(usize) -> Option<&'a T>) -> Self {
        let (target, params) = match lookup {
            RouteLookup::Match(matched) => (
                AppRouteTarget::Matched(select(matched.route_index())),
                matched
                    .params
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
                    .collect(),
            ),
            RouteLookup::MethodNotAllowed { allowed } => {
                (AppRouteTarget::MethodNotAllowed(allowed), Vec::new())
            }
            RouteLookup::NotFound => (AppRouteTarget::NotFound, Vec::new()),
        };
        Self { target, params }
    }

    fn store_params(self, req: &mut Request) -> AppRouteTarget<'a, T> {
        let _ = req.take_extension::<crate::extract::PathParams>();
        if !self.params.is_empty() {
            req.insert_extension(crate::extract::PathParams::from_pairs(self.params));
        }
        self.target
    }
}

fn resolve_app_route<'a, T>(
    router: &Router,
    path: &str,
    method: Method,
    mode: crate::routing::TrailingSlashMode,
    select: impl Fn(usize) -> Option<&'a T>,
) -> AppRouteLookup<'a, T> {
    let exact = router.lookup(path, method);
    if !matches!(exact, RouteLookup::NotFound) {
        // A real path, including its 405/OPTIONS result or a catch-all match,
        // always wins over routes reachable only through slash normalization.
        return AppRouteLookup::from_lookup(exact, &select);
    }
    let Some(alternate) = mode.alternate_path(path) else {
        return AppRouteLookup::from_lookup(exact, &select);
    };
    let mut selected = AppRouteLookup::from_lookup(router.lookup(&alternate, method), &select);
    if mode != crate::routing::TrailingSlashMode::MatchBoth
        && !matches!(selected.target, AppRouteTarget::NotFound)
    {
        selected.target = AppRouteTarget::Redirect(alternate.into_owned());
    }
    selected
}

/// Terminal dispatch so middleware can wrap both routes and routing responses.
enum RouteHandler<'a> {
    Matched(&'a RouteEntry),
    Mounted {
        mount: &'a MountedApp,
        path: String,
        root_path: String,
        parent_body_limit: usize,
        websocket_accept: Option<&'a str>,
    },
    Redirect(String),
    PayloadTooLarge {
        size: usize,
        limit: usize,
    },
    WebSocketUpgrade {
        entry: &'a WebSocketRouteEntry,
        accept: &'a str,
        dependencies: &'a [crate::api_router::RouterDependency],
    },
    RoutingResponse {
        status: StatusCode,
        allow: Option<String>,
    },
}

impl RouteHandler<'_> {
    fn slash_redirect(req: &Request, path: &str) -> Self {
        match crate::routing::slash_redirect_location(path, req.root_path(), req.query()) {
            Some(location) => Self::Redirect(location),
            None => Self::RoutingResponse {
                status: StatusCode::NOT_FOUND,
                allow: None,
            },
        }
    }
}

impl<'a> Handler for RouteHandler<'a> {
    fn call<'b>(
        &'b self,
        ctx: &'b RequestContext,
        req: &'b mut Request,
    ) -> BoxFuture<'b, Response> {
        match self {
            Self::Matched(entry) => {
                let handler = entry.handler.clone();
                Box::pin(async move { handler(ctx, req).await })
            }
            Self::Mounted {
                mount,
                path,
                root_path,
                parent_body_limit,
                websocket_accept,
            } => Box::pin(mount.call(
                ctx,
                req,
                path.clone(),
                root_path.clone(),
                *parent_body_limit,
                *websocket_accept,
            )),
            Self::Redirect(location) => Box::pin(std::future::ready(
                Response::with_status(StatusCode::PERMANENT_REDIRECT)
                    .header("location", location.as_bytes().to_vec()),
            )),
            Self::PayloadTooLarge { size, limit } => {
                let error = crate::error::HttpError::payload_too_large().with_detail(format!(
                    "Request body too large: {size} bytes exceeds {limit} byte limit"
                ));
                let response = resolve_exception_or_into_response(ctx, req, error);
                Box::pin(std::future::ready(response))
            }
            Self::WebSocketUpgrade {
                entry,
                accept,
                dependencies,
            } => Box::pin(async move {
                for dependency in dependencies.iter().chain(entry.dependencies.iter()) {
                    if let Err(response) = dependency.execute(ctx, req).await {
                        return response;
                    }
                }
                let mut response = Response::with_status(StatusCode::SWITCHING_PROTOCOLS)
                    .header("upgrade", b"websocket".to_vec())
                    .header("connection", b"Upgrade".to_vec())
                    .header("sec-websocket-accept", accept.as_bytes().to_vec());
                let subprotocol = if entry.subprotocols.is_empty() {
                    None
                } else {
                    let selected = req.get_extension::<crate::websocket::OfferedSubprotocols>()
                        .and_then(|offers| offers.preferred(&entry.subprotocols));
                    let Some(protocol) = selected else {
                        return Response::with_status(StatusCode::BAD_REQUEST);
                    };
                    response = response.header("sec-websocket-protocol", protocol.as_bytes().to_vec());
                    Some(protocol)
                };
                let admitted = AdmittedWebSocketRoute {
                    entry: (*entry).clone(),
                    subprotocol,
                    context: ctx.clone(),
                    request_state: ApplicationRequestState::capture(req),
                };
                req.insert_extension(admitted);
                response
            }),
            Self::RoutingResponse { status, allow } => {
                let mut response = Response::with_status(*status);
                if let Some(allow) = allow {
                    response = response.header("allow", allow.as_bytes().to_vec());
                }
                Box::pin(std::future::ready(response))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::response::ResponseBody;

    // Test handlers that return 'static futures (no borrowing from parameters)
    fn test_handler(_ctx: &RequestContext, _req: &mut Request) -> std::future::Ready<Response> {
        std::future::ready(Response::ok().body(ResponseBody::Bytes(b"Hello, World!".to_vec())))
    }

    fn health_handler(_ctx: &RequestContext, _req: &mut Request) -> std::future::Ready<Response> {
        std::future::ready(Response::ok().body(ResponseBody::Bytes(b"OK".to_vec())))
    }

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 1)
    }

    struct ComponentAlias<const STRING: bool>;

    impl<const STRING: bool> fastapi_openapi::JsonSchema for ComponentAlias<STRING> {
        fn schema() -> fastapi_openapi::Schema {
            if STRING {
                fastapi_openapi::Schema::string()
            } else {
                fastapi_openapi::Schema::integer(None)
            }
        }

        fn schema_name() -> Option<&'static str> {
            Some("SharedAlias")
        }
    }

    #[test]
    fn query_defaults_describe_only_an_agreed_optional_wire_value() {
        struct Limit;
        impl crate::extract::QueryName for Limit {
            const NAME: &'static str = "page-size";
        }
        let cases = [
            (vec![(false, Some(4))], Some(4)),
            (vec![(false, Some(4)), (false, Some(4))], Some(4)),
            (vec![(false, Some(4)), (false, Some(5))], None),
            (vec![(false, Some(5)), (false, Some(4))], None),
            (vec![(false, Some(4)), (false, None)], None),
            (vec![(false, None), (false, Some(4))], None),
            (vec![(false, Some(4)), (true, None)], None),
            (vec![(true, None), (false, Some(4))], None),
            (vec![(true, Some(4))], None),
            (
                vec![(false, Some(4)), (false, Some(5)), (false, Some(4))],
                None,
            ),
        ];
        for (inputs, expected) in cases {
            let mut entry = RouteEntry::new(Method::Get, "/defaults", test_handler);
            let required = inputs.iter().any(|(required, _)| *required);
            for (required, default) in inputs {
                entry = entry.query_param_schema::<u32, Limit>(required);
                if let Some(default) = default {
                    entry = entry.query_param_default::<Limit>(serde_json::json!(default));
                }
            }
            let app = App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(entry)
                .build();
            let spec: serde_json::Value =
                serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
            let parameters = spec["paths"]["/defaults"]["get"]["parameters"]
                .as_array()
                .unwrap();
            assert_eq!(parameters.len(), 1);
            assert_eq!(parameters[0]["name"], "page-size");
            assert_eq!(parameters[0]["required"], required);
            assert_eq!(
                parameters[0]["schema"].get("default").cloned(),
                expected.map(|value| serde_json::json!(value))
            );
            assert_eq!(parameters[0]["schema"]["type"], "integer");
        }
    }

    #[test]
    fn query_defaults_do_not_modify_shared_schema_components() {
        struct Limit;
        impl crate::extract::QueryName for Limit {
            const NAME: &'static str = "limit";
        }
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(
                RouteEntry::new(Method::Get, "/defaulted", test_handler)
                    .query_param_schema::<ComponentAlias<false>, Limit>(false)
                    .query_param_default::<Limit>(serde_json::json!(7)),
            )
            .route_entry(
                RouteEntry::new(Method::Get, "/required", test_handler)
                    .query_param_schema::<ComponentAlias<false>, Limit>(true),
            )
            .build();
        let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let defaulted = &spec["paths"]["/defaulted"]["get"]["parameters"][0]["schema"];
        assert_eq!(defaulted["$ref"], "#/components/schemas/SharedAlias");
        assert_eq!(defaulted["default"], 7);
        let required = &spec["paths"]["/required"]["get"]["parameters"][0]["schema"];
        assert_eq!(required["$ref"], defaulted["$ref"]);
        assert!(required.get("default").is_none());
        assert!(
            spec["components"]["schemas"]["SharedAlias"]
                .get("default")
                .is_none()
        );
    }

    #[test]
    fn manual_body_requiredness_does_not_change_model_nullability() {
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(
                RouteEntry::new(Method::Post, "/manual", test_handler)
                    .request_schema::<ComponentAlias<false>>(false),
            )
            .route_entry(
                RouteEntry::new(Method::Post, "/optional-json", test_handler)
                    .optional_json_request_schema::<ComponentAlias<false>>(),
            )
            .route_entry(
                RouteEntry::new(Method::Post, "/nullable-model", test_handler)
                    .request_schema::<Option<u32>>(true),
            )
            .build();
        let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let manual = &spec["paths"]["/manual"]["post"]["requestBody"];
        assert_eq!(manual["required"], false);
        assert_eq!(
            manual["content"]["application/json"]["schema"],
            serde_json::json!({"$ref": "#/components/schemas/SharedAlias"}),
        );
        let optional = &spec["paths"]["/optional-json"]["post"]["requestBody"];
        assert_eq!(optional["required"], false);
        assert_eq!(
            optional["content"]["application/json"]["schema"],
            serde_json::json!({"anyOf": [
                {"$ref": "#/components/schemas/SharedAlias"}, {"type": "null"}
            ]}),
        );
        assert_eq!(
            spec["components"]["schemas"]["SharedAlias"]["type"],
            "integer"
        );
        let nullable = &spec["paths"]["/nullable-model"]["post"]["requestBody"];
        assert_eq!(nullable["required"], true);
        assert_eq!(
            nullable["content"]["application/json"]["schema"]["type"],
            serde_json::json!(["integer", "null"]),
        );
    }

    #[test]
    fn provider_bodies_preserve_complete_schema_constraints_and_reference_scopes() {
        use fastapi_openapi::{JsonSchema, Schema};

        struct Scoped;
        impl JsonSchema for Scoped {
            fn schema() -> Schema {
                serde_json::from_value(serde_json::json!({
                    "$id": "https://example.test/input",
                    "$defs": {"Number": {"type": "integer", "minimum": 1}},
                    "allOf": [{"properties": {"count": {"$ref": "#/$defs/Number"}}}],
                    "type": "object",
                    "minProperties": 1,
                    "unevaluatedProperties": false,
                    "x-contract": "retain all siblings"
                }))
                .unwrap()
            }
        }
        struct Anonymous;
        impl JsonSchema for Anonymous {
            fn schema() -> Schema {
                serde_json::from_value(serde_json::json!({
                    "$defs": {"Label": {"type": "string", "minLength": 2}},
                    "type": "object",
                    "properties": {"label": {"$ref": "#/$defs/Label"}},
                    "required": ["label"]
                }))
                .unwrap()
            }
        }

        let entry =
            RouteEntry::new(Method::Post, "/shared", test_handler).request_schema::<Scoped>(true);
        let entry = <crate::Json<Anonymous> as ProviderParameter>::register_parameter(entry, true);
        let entry = <crate::Json<Scoped> as ProviderParameter>::register_parameter(entry, true);
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(entry)
            .build();
        let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let body = &spec["paths"]["/shared"]["post"]["requestBody"];
        let schema = &body["content"]["application/json"]["schema"];
        assert_eq!(body["required"], true);
        assert_eq!(schema["allOf"].as_array().unwrap().len(), 2);
        assert_eq!(
            schema["allOf"][0],
            serde_json::to_value(Scoped::schema()).unwrap()
        );
        assert_eq!(schema["allOf"][1]["required"], serde_json::json!(["label"]));
        let reference = schema["allOf"][1]["properties"]["label"]["$ref"]
            .as_str()
            .unwrap();
        let definition = spec.pointer(reference.strip_prefix('#').unwrap()).unwrap();
        assert_eq!(definition["type"], "string");
        assert_eq!(definition["minLength"], 2);
        assert_eq!(
            spec,
            serde_json::to_value(app.openapi_builder().build()).unwrap()
        );
    }

    #[test]
    fn provider_body_validation_responses_respect_exact_exception_handlers() {
        for custom_json in [false, true] {
            let json = (&&std::marker::PhantomData::<Option<crate::Json<u32>>>)
                .register_provider_parameter(RouteEntry::new(Method::Post, "/json", test_handler));
            let form = (&&std::marker::PhantomData::<crate::Form<HashMap<String, String>>>)
                .register_provider_parameter(RouteEntry::new(Method::Post, "/form", test_handler));
            let mut builder = App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(json)
                .route_entry(form);
            if custom_json {
                builder = builder.exception_handler(|_, _: crate::extract::JsonExtractError| {
                    Response::with_status(crate::StatusCode::BAD_REQUEST)
                });
            }
            let app = builder.build();
            let spec: serde_json::Value =
                serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
            let json = &spec["paths"]["/json"]["post"];
            assert_eq!(json["responses"].get("422").is_some(), !custom_json);
            assert!(
                spec["paths"]["/form"]["post"]["responses"]
                    .get("422")
                    .is_some()
            );
            assert_eq!(json["requestBody"]["required"], false);
            assert_eq!(
                json["requestBody"]["content"]["application/json"]["schema"]["type"],
                serde_json::json!(["integer", "null"])
            );
        }
    }

    #[test]
    fn validated_provider_bodies_register_the_wrapped_error_type() {
        #[derive(serde::Deserialize)]
        struct ValidatedInput {}

        impl crate::validation::Validate for ValidatedInput {
            fn validate(&self) -> Result<(), Box<crate::ValidationErrors>> {
                Ok(())
            }
        }
        impl fastapi_openapi::JsonSchema for ValidatedInput {
            fn schema() -> fastapi_openapi::Schema {
                fastapi_openapi::Schema::object(HashMap::new(), Vec::new())
            }
        }
        type JsonInput = crate::extract::Valid<crate::Json<ValidatedInput>>;
        type FormInput = crate::extract::Valid<crate::Form<ValidatedInput>>;
        type JsonError = crate::extract::ValidExtractError<crate::extract::JsonExtractError>;
        type FormError = crate::extract::ValidExtractError<crate::extract::FormExtractError>;
        for wrapped_handler in [false, true] {
            let json = (&&std::marker::PhantomData::<Option<JsonInput>>)
                .register_provider_parameter(RouteEntry::new(Method::Post, "/json", test_handler));
            let form = (&&std::marker::PhantomData::<FormInput>)
                .register_provider_parameter(RouteEntry::new(Method::Post, "/form", test_handler));
            let mut builder = App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(json)
                .route_entry(form)
                .exception_handler(|_, _: crate::extract::JsonExtractError| Response::ok())
                .exception_handler(|_, _: crate::extract::FormExtractError| Response::ok());
            if wrapped_handler {
                builder = builder
                    .exception_handler(|_, _: JsonError| Response::ok())
                    .exception_handler(|_, _: FormError| Response::ok());
            }
            let app = builder.build();
            let spec: serde_json::Value =
                serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
            for path in ["/json", "/form"] {
                assert_eq!(
                    spec["paths"][path]["post"]["responses"]
                        .get("422")
                        .is_some(),
                    !wrapped_handler
                );
            }
        }
    }

    #[test]
    fn converted_provider_paths_do_not_hide_later_identity_paths_or_duplicate_inputs() {
        struct Child;
        struct Intermediate;
        struct Converted;
        struct SharedQuery;
        impl crate::extract::QueryName for SharedQuery {
            const NAME: &'static str = "shared";
        }
        fn child(entry: RouteEntry) -> RouteEntry {
            (&&std::marker::PhantomData::<crate::Json<u32>>)
                .register_provider_parameter(entry)
                .query_param_schema::<u32, SharedQuery>(true)
        }
        fn intermediate(entry: RouteEntry) -> RouteEntry {
            entry.visit_provider::<Child, crate::extract::JsonExtractError>(child)
        }
        fn converted(entry: RouteEntry) -> RouteEntry {
            entry.visit_provider::<Intermediate, crate::extract::JsonExtractError>(intermediate)
        }
        for direct in [None, Some(false), Some(true)] {
            for custom in [false, true] {
                let mut entry = RouteEntry::new(Method::Post, "/body", test_handler);
                if direct == Some(true) {
                    entry = entry.visit_provider::<Intermediate, crate::extract::JsonExtractError>(
                        intermediate,
                    );
                }
                entry = entry.visit_provider::<Converted, crate::HttpError>(converted);
                if direct == Some(false) {
                    entry = entry.visit_provider::<Intermediate, crate::extract::JsonExtractError>(
                        intermediate,
                    );
                }
                assert!(entry.openapi.provider_error.is_none());
                let mut builder = App::builder()
                    .openapi(OpenApiConfig::new())
                    .route_entry(entry);
                if custom {
                    builder = builder
                        .exception_handler(|_, _: crate::extract::JsonExtractError| Response::ok());
                }
                let app = builder.build();
                let spec: serde_json::Value =
                    serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
                let operation = &spec["paths"]["/body"]["post"];
                assert_eq!(
                    operation["responses"].get("422").is_some(),
                    direct.is_some() && !custom
                );
                assert_eq!(operation["parameters"].as_array().unwrap().len(), 1);
                assert_eq!(operation["parameters"][0]["name"], "shared");
                assert_eq!(
                    operation["requestBody"]["content"]["application/json"]["schema"]["type"],
                    "integer"
                );
            }
        }
    }

    #[test]
    fn provider_error_visibility_respects_wrappers_before_nested_dependencies() {
        use crate::{FromDependency, FromRequest};

        #[derive(Clone)]
        struct Child(u32);
        impl FromDependency for Child {
            type Error = crate::extract::JsonExtractError;
            fn register_dependency_inputs(entry: RouteEntry) -> RouteEntry {
                (&&std::marker::PhantomData::<crate::Json<u32>>).register_provider_parameter(entry)
            }
            async fn from_dependency(
                ctx: &RequestContext,
                req: &mut Request,
            ) -> Result<Self, Self::Error> {
                crate::Json::<u32>::from_request(ctx, req)
                    .await
                    .map(|value| Self(value.0))
            }
        }
        impl crate::validation::Validate for Child {
            fn validate(&self) -> Result<(), Box<crate::ValidationErrors>> {
                if self.0 > 0 {
                    Ok(())
                } else {
                    Err(Box::new(crate::ValidationErrors::single(
                        crate::ValidationError::new("greater_than", crate::error::loc::body()),
                    )))
                }
            }
        }
        type Wrapped = crate::extract::Valid<crate::Depends<Child>>;
        type WrappedError = crate::extract::ValidExtractError<crate::extract::JsonExtractError>;
        struct Converted;
        fn converted(entry: RouteEntry) -> RouteEntry {
            (&&std::marker::PhantomData::<Wrapped>)
                .register_provider_parameter(entry)
                .dependency_input_schema::<Wrapped>()
        }
        for custom in [false, true] {
            let direct = RouteEntry::new(Method::Post, "/direct", test_handler)
                .extractor_schema::<Wrapped>()
                .validation_error_schema::<Wrapped>();
            let converted =
                RouteEntry::new(Method::Post, "/converted", test_handler)
                    .visit_provider::<Converted, crate::extract::JsonExtractError>(converted);
            let mut builder = App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(direct)
                .route_entry(converted);
            if custom {
                builder = builder.exception_handler(|_, _: WrappedError| Response::ok());
            }
            let app = builder.build();
            let spec: serde_json::Value =
                serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
            assert_eq!(
                spec["paths"]["/direct"]["post"]["responses"]
                    .get("422")
                    .is_some(),
                !custom
            );
            assert!(
                spec["paths"]["/converted"]["post"]["responses"]
                    .get("422")
                    .is_none()
            );
            for path in ["/direct", "/converted"] {
                assert_eq!(
                    spec["paths"][path]["post"]["requestBody"]["content"]["application/json"]["schema"]
                        ["type"],
                    "integer"
                );
            }
        }
    }

    #[test]
    #[should_panic(
        expected = "handler and dependency body extractors require incompatible media types"
    )]
    fn provider_body_contract_rejects_incompatible_encodings() {
        let entry = RouteEntry::new(Method::Post, "/incompatible", test_handler)
            .request_schema::<u32>(true);
        let entry = <crate::Form<HashMap<String, String>> as ProviderParameter>::register_parameter(
            entry, true,
        );
        let _ = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(entry)
            .build();
    }

    #[test]
    #[should_panic(expected = "conflicting OpenAPI schema component SharedAlias")]
    fn conflicting_component_aliases_within_a_route_are_rejected() {
        let _ = RouteEntry::new(Method::Post, "/conflict", test_handler)
            .request_schema::<ComponentAlias<false>>(true)
            .response_schema::<ComponentAlias<true>>(200, "Different model");
    }

    #[test]
    #[should_panic(expected = "conflicting OpenAPI schema component SharedAlias")]
    fn conflicting_component_aliases_across_documented_routes_are_rejected() {
        let _ = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(
                RouteEntry::new(Method::Post, "/numbers", test_handler)
                    .request_schema::<ComponentAlias<false>>(true),
            )
            .route_entry(
                RouteEntry::new(Method::Post, "/strings", test_handler)
                    .request_schema::<ComponentAlias<true>>(true),
            )
            .build();
    }

    #[test]
    fn identical_components_deduplicate_and_hidden_routes_do_not_conflict() {
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(
                RouteEntry::new(Method::Post, "/first", test_handler)
                    .request_schema::<ComponentAlias<false>>(true),
            )
            .route_entry(
                RouteEntry::new(Method::Post, "/second", test_handler)
                    .response_schema::<ComponentAlias<false>>(200, "Same model"),
            )
            .route_entry(
                RouteEntry::new(Method::Post, "/hidden", test_handler)
                    .request_schema::<ComponentAlias<true>>(true)
                    .include_in_schema(false),
            )
            .build();
        let served: serde_json::Value =
            serde_json::from_str(app.openapi_spec().expect("OpenAPI enabled")).unwrap();
        let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
        assert_eq!(served, exported);
        assert_eq!(
            served["components"]["schemas"]["SharedAlias"]["type"],
            "integer"
        );
        assert_eq!(
            served["components"]["schemas"].as_object().unwrap().len(),
            1
        );
        assert!(served["paths"].get("/hidden").is_none());
        assert_eq!(
            served["paths"]["/first"]["post"]["requestBody"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/SharedAlias"
        );
        assert_eq!(
            served["paths"]["/second"]["post"]["responses"]["200"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/SharedAlias"
        );
    }

    #[test]
    fn typed_security_keeps_manual_alternatives_and_merges_required_scopes() {
        use fastapi_openapi::{Operation, SecurityMetadata, SecurityScheme};

        let mut required = SecurityMetadata::new("OAuth", SecurityScheme::password("/token"));
        required.scopes = vec!["write".to_owned(), "read".to_owned()];
        let mut optional = SecurityMetadata::new("Basic", SecurityScheme::basic());
        optional.required = false;
        let mut operation = Operation {
            security: vec![
                HashMap::from([("OAuth".to_owned(), vec!["read".to_owned()])]),
                HashMap::from([("ApiKey".to_owned(), Vec::new())]),
            ],
            ..Default::default()
        };
        RouteOpenApi::apply_security(&[required, optional.clone()], &mut operation);
        assert_eq!(operation.security.len(), 2);
        assert_eq!(
            operation.security[0],
            HashMap::from([(
                "OAuth".to_owned(),
                vec!["read".to_owned(), "write".to_owned()]
            )]),
        );
        assert_eq!(
            operation.security[1],
            HashMap::from([
                ("ApiKey".to_owned(), Vec::new()),
                (
                    "OAuth".to_owned(),
                    vec!["write".to_owned(), "read".to_owned()]
                ),
            ]),
        );

        // An optional extractor also leaves a solely manual requirement mandatory.
        let mut operation = Operation {
            security: vec![HashMap::from([("ApiKey".to_owned(), Vec::new())])],
            ..Default::default()
        };
        RouteOpenApi::apply_security(&[optional], &mut operation);
        assert_eq!(
            operation.security,
            [HashMap::from([("ApiKey".to_owned(), Vec::new())])]
        );
    }

    #[test]
    fn builder_title_and_version_set_app_config() {
        let app = App::builder().title("My API").version("2.3.4").build();
        assert_eq!(app.config().name, "My API");
        assert_eq!(app.config().version, "2.3.4");
        // No OpenAPI configured: metadata alone must not enable it.
        assert!(app.openapi_spec().is_none());
    }

    #[test]
    fn builder_metadata_wins_over_later_config_call() {
        let app = App::builder()
            .title("My API")
            .version("2.3.4")
            .config(AppConfig::new().name("other").version("0.0.0"))
            .build();
        assert_eq!(app.config().name, "My API");
        assert_eq!(app.config().version, "2.3.4");
    }

    #[test]
    fn builder_metadata_populates_openapi_info_and_wins_over_openapi_config() {
        let app = App::builder()
            .openapi(OpenApiConfig::new().title("ignored").version("0.0.0"))
            .title("My API")
            .version("2.3.4")
            .description("A sample API")
            .build();
        let spec: serde_json::Value =
            serde_json::from_str(app.openapi_spec().expect("openapi enabled")).unwrap();
        assert_eq!(spec["info"]["title"], "My API");
        assert_eq!(spec["info"]["version"], "2.3.4");
        assert_eq!(spec["info"]["description"], "A sample API");
    }

    #[test]
    fn app_builder_creates_app() {
        let app = App::builder()
            .config(AppConfig::new().name("Test App"))
            .get("/", test_handler)
            .get("/health", health_handler)
            .build();

        assert_eq!(app.route_count(), 2);
        assert_eq!(app.config().name, "Test App");
    }

    #[test]
    fn route_registration_errors_precede_schema_generation_and_startup() {
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&started);
        let first = RouteEntry::new(Method::Get, "/items/{id}", test_handler)
            .request_schema::<ComponentAlias<true>>(true);
        let second = RouteEntry::new(Method::Get, "/items/{name}", test_handler)
            .request_schema::<ComponentAlias<false>>(true);
        // The schema definitions also conflict. Registration must return its
        // typed error before schema publication or application startup.
        let error = App::builder()
            .routes([first, second])
            .openapi(OpenApiConfig::new())
            .on_startup(move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .try_build()
            .unwrap_err();
        assert!(matches!(
            error,
            AppBuildError::Route {
                source: fastapi_router::RouteAddError::Conflict(_)
            }
        ));
        assert!(error.to_string().contains("/items/{id}"));
        assert!(error.to_string().contains("/items/{name}"));
        assert!(!started.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn route_registration_rejects_handler_metadata_drift() {
        for change_method in [false, true] {
            let mut entry =
                RouteEntry::from_route(Route::new(Method::Get, "/original/{id}"), |ctx, req| {
                    Box::pin(test_handler(ctx, req))
                });
            if change_method {
                entry.method = Method::Post;
            } else {
                entry.path = "/renamed/{id}".to_owned();
            }
            let error = App::builder()
                .route_entry(entry)
                .openapi(OpenApiConfig::new())
                .try_build()
                .unwrap_err();
            assert!(matches!(error, AppBuildError::RouteMetadataMismatch { .. }));
            assert!(error.to_string().contains("/original/{id}"));
            assert!(error.to_string().contains("APIRouter"));
        }
    }

    #[test]
    fn route_registration_checks_generated_docs_and_websocket_namespaces() {
        let error = App::builder()
            .get("/openapi.json", test_handler)
            .openapi(OpenApiConfig::new())
            .try_build()
            .unwrap_err();
        assert!(matches!(error, AppBuildError::Route { .. }));
        assert!(error.to_string().contains("/openapi.json"));

        let error = App::builder()
            .websocket("/live/{id}", |_, _, _| async { Ok(()) })
            .websocket("/live/{name}", |_, _, _| async { Ok(()) })
            .try_build()
            .unwrap_err();
        assert!(matches!(error, AppBuildError::WebSocketRoute { .. }));
        assert!(error.to_string().contains("WebSocket"));

        let app = App::builder()
            .get("/live/{id}", test_handler)
            .websocket("/live/{id}", |_, _, _| async { Ok(()) })
            .try_build()
            .unwrap();
        assert_eq!(app.route_count(), 1);
        assert_eq!(app.websocket_route_count(), 1);
    }

    #[test]
    fn required_route_registration_counts_user_routes_in_mounted_apps() {
        assert!(App::builder().routes([]).try_build().is_ok());
        let docs_only = App::builder().openapi(OpenApiConfig::new()).build();
        let error = App::builder()
            .mount("/docs-only", docs_only)
            .require_routes()
            .try_build()
            .unwrap_err();
        assert!(matches!(error, AppBuildError::EmptyRoutes));

        let child = App::builder().get("/ready", health_handler).build();
        let nested = App::builder().mount("/child", child).build();
        assert!(
            App::builder()
                .mount("/nested", nested)
                .require_routes()
                .try_build()
                .is_ok()
        );
        assert!(
            App::builder()
                .websocket("/live", |_, _, _| async { Ok(()) })
                .require_routes()
                .try_build()
                .is_ok()
        );
    }

    #[test]
    fn route_indices_keep_handlers_and_head_fallback_in_registration_order() {
        let entries = (0..128).map(|index| {
            RouteEntry::new(Method::Get, format!("/route/{index}"), move |_, _| {
                std::future::ready(Response::ok().body_text(format!("handler {index}")))
            })
        });
        let app = App::builder()
            .routes(entries)
            .route("/route/127", Method::Head, |_, _| {
                std::future::ready(Response::ok().header("x-explicit-head", b"yes".to_vec()))
            })
            .build();
        let ctx = test_context();
        for index in [0, 63, 127] {
            let path = format!("/route/{index}");
            let mut req = Request::new(Method::Get, &path);
            let response = futures_executor::block_on(app.handle(&ctx, &mut req));
            assert_eq!(response.status(), StatusCode::OK);
            assert!(matches!(response.body_ref(), ResponseBody::Bytes(body)
                if body == format!("handler {index}").as_bytes()));
        }
        let mut req = Request::new(Method::Head, "/route/63");
        let fallback = futures_executor::block_on(app.handle(&ctx, &mut req));
        assert_eq!(fallback.status(), StatusCode::OK);
        let mut req = Request::new(Method::Head, "/route/127");
        let explicit = futures_executor::block_on(app.handle(&ctx, &mut req));
        assert_eq!(explicit.status(), StatusCode::OK);
        assert!(
            explicit
                .headers()
                .iter()
                .any(|(name, value)| { name == "x-explicit-head" && value == b"yes" })
        );
    }

    #[test]
    fn app_config_builder() {
        let config = AppConfig::new()
            .name("My API")
            .version("1.0.0")
            .debug(true)
            .max_body_size(2 * 1024 * 1024)
            .request_timeout_ms(60_000);

        assert_eq!(config.name, "My API");
        assert_eq!(config.version, "1.0.0");
        assert!(config.debug);
        assert_eq!(config.max_body_size, 2 * 1024 * 1024);
        assert_eq!(config.request_timeout_ms, 60_000);
    }

    #[test]
    fn state_container_insert_and_get() {
        #[derive(Debug, PartialEq)]
        struct MyState {
            value: i32,
        }

        let mut container = StateContainer::new();
        container.insert(MyState { value: 42 });

        let state = container.get::<MyState>();
        assert!(state.is_some());
        assert_eq!(state.unwrap().value, 42);
    }

    #[test]
    fn state_container_multiple_types() {
        struct TypeA(i32);
        struct TypeB(String);

        let mut container = StateContainer::new();
        container.insert(TypeA(1));
        container.insert(TypeB("hello".to_string()));

        assert!(container.contains::<TypeA>());
        assert!(container.contains::<TypeB>());
        assert!(!container.contains::<i64>());

        assert_eq!(container.get::<TypeA>().unwrap().0, 1);
        assert_eq!(container.get::<TypeB>().unwrap().0, "hello");
    }

    #[test]
    fn app_builder_with_state() {
        struct DbPool {
            connection_count: usize,
        }

        let app = App::builder()
            .state(DbPool {
                connection_count: 10,
            })
            .get("/", test_handler)
            .build();

        let pool = app.get_state::<DbPool>();
        assert!(pool.is_some());
        assert_eq!(pool.unwrap().connection_count, 10);
    }

    #[test]
    fn app_handles_get_request() {
        let app = App::builder().get("/", test_handler).build();

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/");

        let response = futures_executor::block_on(app.handle(&ctx, &mut req));
        assert_eq!(response.status().as_u16(), 200);
    }

    #[test]
    fn app_returns_404_for_unknown_path() {
        let app = App::builder().get("/", test_handler).build();

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/unknown");

        let response = futures_executor::block_on(app.handle(&ctx, &mut req));
        assert_eq!(response.status().as_u16(), 404);
    }

    #[test]
    fn app_returns_405_for_wrong_method() {
        let app = App::builder().get("/", test_handler).build();

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/");

        let response = futures_executor::block_on(app.handle(&ctx, &mut req));
        assert_eq!(response.status().as_u16(), 405);
    }

    #[test]
    fn app_builder_all_methods() {
        let app = App::builder()
            .get("/get", test_handler)
            .post("/post", test_handler)
            .put("/put", test_handler)
            .delete("/delete", test_handler)
            .patch("/patch", test_handler)
            .build();

        assert_eq!(app.route_count(), 5);
    }

    #[test]
    fn route_entry_debug() {
        let entry = RouteEntry::new(Method::Get, "/test", test_handler);
        let debug = format!("{:?}", entry);
        assert!(debug.contains("RouteEntry"));
        assert!(debug.contains("Get"));
        assert!(debug.contains("/test"));
    }

    #[test]
    fn app_with_middleware() {
        use crate::middleware::NoopMiddleware;

        let app = App::builder()
            .middleware(NoopMiddleware)
            .middleware(NoopMiddleware)
            .get("/", test_handler)
            .build();

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/");

        let response = futures_executor::block_on(app.handle(&ctx, &mut req));
        assert_eq!(response.status().as_u16(), 200);
    }

    // =========================================================================
    // Exception Handlers Tests
    // =========================================================================

    // Custom error type for testing
    #[derive(Debug)]
    struct TestError {
        message: String,
        code: u32,
    }

    impl std::fmt::Display for TestError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "TestError({}): {}", self.code, self.message)
        }
    }

    impl std::error::Error for TestError {}

    // Another custom error type
    #[derive(Debug)]
    struct AnotherError(String);

    impl std::fmt::Display for AnotherError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "AnotherError: {}", self.0)
        }
    }

    impl std::error::Error for AnotherError {}

    // --- Unit Tests: Handler Registration ---

    #[test]
    fn exception_handlers_new_is_empty() {
        let handlers = ExceptionHandlers::new();
        assert!(handlers.is_empty());
        assert_eq!(handlers.len(), 0);
    }

    #[test]
    fn exception_handlers_register_single() {
        let mut handlers = ExceptionHandlers::new();
        handlers.register::<TestError>(|_ctx, err| {
            Response::with_status(StatusCode::BAD_REQUEST)
                .body(ResponseBody::Bytes(err.message.as_bytes().to_vec()))
        });

        assert!(handlers.has_handler::<TestError>());
        assert!(!handlers.has_handler::<AnotherError>());
        assert_eq!(handlers.len(), 1);
    }

    #[test]
    fn exception_handlers_register_multiple() {
        let mut handlers = ExceptionHandlers::new();
        handlers.register::<TestError>(|_ctx, _err| Response::with_status(StatusCode::BAD_REQUEST));
        handlers.register::<AnotherError>(|_ctx, _err| {
            Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
        });

        assert!(handlers.has_handler::<TestError>());
        assert!(handlers.has_handler::<AnotherError>());
        assert_eq!(handlers.len(), 2);
    }

    #[test]
    fn exception_handlers_builder_pattern() {
        let handlers = ExceptionHandlers::new()
            .handler::<TestError>(|_ctx, _err| Response::with_status(StatusCode::BAD_REQUEST))
            .handler::<AnotherError>(|_ctx, _err| {
                Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
            });

        assert!(handlers.has_handler::<TestError>());
        assert!(handlers.has_handler::<AnotherError>());
        assert_eq!(handlers.len(), 2);
    }

    #[test]
    fn exception_handlers_with_defaults() {
        let handlers = ExceptionHandlers::with_defaults();

        assert!(handlers.has_handler::<crate::HttpError>());
        assert!(handlers.has_handler::<crate::ValidationErrors>());
        assert_eq!(handlers.len(), 2);
    }

    #[test]
    fn validation_defaults_aggregate_until_replaced_by_a_custom_handler() {
        let classify = |handlers: ExceptionHandlers| {
            let mut request = Request::new(Method::Get, "/");
            request.insert_extension(Arc::new(handlers));
            resolve_extraction_error(
                &test_context(),
                &request,
                crate::ValidationErrors::single(crate::ValidationError::missing(
                    crate::error::loc::query("q"),
                )),
            )
        };
        let errors = classify(ExceptionHandlers::with_defaults()).unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors.errors[0].loc, crate::error::loc::query("q"));

        let mut custom = ExceptionHandlers::with_defaults();
        custom.register::<crate::ValidationErrors>(|_, _| {
            // Status alone must never make a custom rejection aggregatable.
            Response::with_status(StatusCode::UNPROCESSABLE_ENTITY)
                .header("x-custom-validation", b"yes".to_vec())
        });
        let response = classify(custom).unwrap_err();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            response
                .headers()
                .iter()
                .any(|(name, value)| { name == "x-custom-validation" && value == b"yes" })
        );
    }

    #[test]
    fn merged_validation_defaults_preserve_the_winning_registration_semantics() {
        for custom_wins in [false, true] {
            let mut custom = ExceptionHandlers::new();
            custom.register::<crate::ValidationErrors>(|_, _| {
                Response::with_status(StatusCode::CONFLICT)
            });
            let mut defaults = ExceptionHandlers::with_defaults();
            let handlers = if custom_wins {
                defaults.merge(custom);
                defaults
            } else {
                custom.merge(defaults);
                custom
            };
            let mut request = Request::new(Method::Get, "/");
            request.insert_extension(Arc::new(handlers));
            let result =
                resolve_extraction_error(&test_context(), &request, crate::ValidationErrors::new());
            if custom_wins {
                assert_eq!(result.unwrap_err().status(), StatusCode::CONFLICT);
            } else {
                assert!(result.is_ok());
            }
        }

        let mut defaults = ExceptionHandlers::with_defaults();
        defaults.merge(
            ExceptionHandlers::new()
                .handler::<TestError>(|_, _| Response::with_status(StatusCode::BAD_REQUEST)),
        );
        let mut request = Request::new(Method::Get, "/");
        request.insert_extension(Arc::new(defaults));
        assert!(
            resolve_extraction_error(&test_context(), &request, crate::ValidationErrors::new())
                .is_ok()
        );
    }

    #[test]
    fn exception_handlers_merge() {
        let mut handlers1 = ExceptionHandlers::new()
            .handler::<TestError>(|_ctx, _err| Response::with_status(StatusCode::BAD_REQUEST));

        let handlers2 = ExceptionHandlers::new().handler::<AnotherError>(|_ctx, _err| {
            Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
        });

        handlers1.merge(handlers2);

        assert!(handlers1.has_handler::<TestError>());
        assert!(handlers1.has_handler::<AnotherError>());
        assert_eq!(handlers1.len(), 2);
    }

    // --- Unit Tests: Handler Invocation ---

    #[test]
    fn exception_handlers_handle_registered_error() {
        let handlers = ExceptionHandlers::new().handler::<TestError>(|_ctx, err| {
            Response::with_status(StatusCode::BAD_REQUEST)
                .body(ResponseBody::Bytes(err.message.as_bytes().to_vec()))
        });

        let ctx = test_context();
        let err = TestError {
            message: "test error".into(),
            code: 42,
        };

        let response = handlers.handle(&ctx, err);
        assert!(response.is_some());

        let response = response.unwrap();
        assert_eq!(response.status().as_u16(), 400);
    }

    #[test]
    fn exception_handlers_handle_unregistered_error() {
        let handlers = ExceptionHandlers::new()
            .handler::<TestError>(|_ctx, _err| Response::with_status(StatusCode::BAD_REQUEST));

        let ctx = test_context();
        let err = AnotherError("unhandled".into());

        let response = handlers.handle(&ctx, err);
        assert!(response.is_none());
    }

    #[test]
    fn exception_handlers_handle_or_default_registered() {
        let handlers = ExceptionHandlers::new()
            .handler::<TestError>(|_ctx, _err| Response::with_status(StatusCode::BAD_REQUEST));

        let ctx = test_context();
        let err = TestError {
            message: "test".into(),
            code: 1,
        };

        let response = handlers.handle_or_default(&ctx, err);
        assert_eq!(response.status().as_u16(), 400);
    }

    #[test]
    fn exception_handlers_handle_or_default_unregistered() {
        let handlers = ExceptionHandlers::new();

        let ctx = test_context();
        let err = TestError {
            message: "test".into(),
            code: 1,
        };

        let response = handlers.handle_or_default(&ctx, err);
        assert_eq!(response.status().as_u16(), 500);
    }

    #[test]
    fn exception_handlers_error_values_passed_to_handler() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let captured_code = Arc::new(AtomicU32::new(0));
        let captured_code_clone = captured_code.clone();

        let handlers = ExceptionHandlers::new().handler::<TestError>(move |_ctx, err| {
            captured_code_clone.store(err.code, Ordering::SeqCst);
            Response::with_status(StatusCode::BAD_REQUEST)
        });

        let ctx = test_context();
        let err = TestError {
            message: "test".into(),
            code: 12345,
        };

        let _ = handlers.handle(&ctx, err);
        assert_eq!(captured_code.load(Ordering::SeqCst), 12345);
    }

    // --- Integration Tests: Custom Error Type Handling ---

    #[test]
    fn app_builder_exception_handler_single() {
        let app = App::builder()
            .exception_handler::<TestError, _>(|_ctx, err| {
                Response::with_status(StatusCode::BAD_REQUEST)
                    .body(ResponseBody::Bytes(err.message.as_bytes().to_vec()))
            })
            .get("/", test_handler)
            .build();

        assert!(app.exception_handlers().has_handler::<TestError>());
    }

    #[test]
    fn app_builder_exception_handler_multiple() {
        let app = App::builder()
            .exception_handler::<TestError, _>(|_ctx, _err| {
                Response::with_status(StatusCode::BAD_REQUEST)
            })
            .exception_handler::<AnotherError, _>(|_ctx, _err| {
                Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
            })
            .get("/", test_handler)
            .build();

        assert!(app.exception_handlers().has_handler::<TestError>());
        assert!(app.exception_handlers().has_handler::<AnotherError>());
    }

    #[test]
    fn app_builder_with_default_exception_handlers() {
        let app = App::builder()
            .with_default_exception_handlers()
            .get("/", test_handler)
            .build();

        assert!(app.exception_handlers().has_handler::<crate::HttpError>());
        assert!(
            app.exception_handlers()
                .has_handler::<crate::ValidationErrors>()
        );
    }

    #[test]
    fn app_builder_exception_handlers_registry() {
        let handlers = ExceptionHandlers::new()
            .handler::<TestError>(|_ctx, _err| Response::with_status(StatusCode::BAD_REQUEST))
            .handler::<AnotherError>(|_ctx, _err| {
                Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
            });

        let app = App::builder()
            .exception_handlers(handlers)
            .get("/", test_handler)
            .build();

        assert!(app.exception_handlers().has_handler::<TestError>());
        assert!(app.exception_handlers().has_handler::<AnotherError>());
    }

    #[test]
    fn app_handle_error_registered() {
        let app = App::builder()
            .exception_handler::<TestError, _>(|_ctx, _err| {
                Response::with_status(StatusCode::BAD_REQUEST)
            })
            .get("/", test_handler)
            .build();

        let ctx = test_context();
        let err = TestError {
            message: "test".into(),
            code: 1,
        };

        let response = app.handle_error(&ctx, err);
        assert!(response.is_some());
        assert_eq!(response.unwrap().status().as_u16(), 400);
    }

    #[test]
    fn app_handle_error_unregistered() {
        let app = App::builder().get("/", test_handler).build();

        let ctx = test_context();
        let err = TestError {
            message: "test".into(),
            code: 1,
        };

        let response = app.handle_error(&ctx, err);
        assert!(response.is_none());
    }

    #[test]
    fn app_handle_error_or_default() {
        let app = App::builder().get("/", test_handler).build();

        let ctx = test_context();
        let err = TestError {
            message: "test".into(),
            code: 1,
        };

        let response = app.handle_error_or_default(&ctx, err);
        assert_eq!(response.status().as_u16(), 500);
    }

    // --- Integration Tests: Override Default Handler ---

    #[test]
    fn exception_handlers_override_on_register() {
        let handlers = ExceptionHandlers::new()
            .handler::<TestError>(|_ctx, _err| Response::with_status(StatusCode::BAD_REQUEST))
            .handler::<TestError>(|_ctx, _err| {
                Response::with_status(StatusCode::UNPROCESSABLE_ENTITY)
            });

        // Only one handler for TestError
        assert_eq!(handlers.len(), 1);

        let ctx = test_context();
        let err = TestError {
            message: "test".into(),
            code: 1,
        };

        // Should use the second (overriding) handler
        let response = handlers.handle(&ctx, err);
        assert!(response.is_some());
        assert_eq!(response.unwrap().status().as_u16(), 422);
    }

    #[test]
    fn exception_handlers_merge_overrides() {
        let mut handlers1 = ExceptionHandlers::new()
            .handler::<TestError>(|_ctx, _err| Response::with_status(StatusCode::BAD_REQUEST));

        let handlers2 = ExceptionHandlers::new().handler::<TestError>(|_ctx, _err| {
            Response::with_status(StatusCode::UNPROCESSABLE_ENTITY)
        });

        handlers1.merge(handlers2);

        // Only one handler for TestError after merge
        assert_eq!(handlers1.len(), 1);

        let ctx = test_context();
        let err = TestError {
            message: "test".into(),
            code: 1,
        };

        // Merged handlers should override
        let response = handlers1.handle(&ctx, err);
        assert!(response.is_some());
        assert_eq!(response.unwrap().status().as_u16(), 422);
    }

    #[test]
    fn exception_handlers_override_default_http_error() {
        // Start with default handlers
        let mut handlers = ExceptionHandlers::with_defaults();

        // Override HttpError handler
        handlers.register::<crate::HttpError>(|_ctx, err| {
            // Custom handler that adds extra header
            let detail = err.detail.as_deref().unwrap_or("Unknown error");
            Response::with_status(err.status)
                .header("x-custom-error", b"true".to_vec())
                .body(ResponseBody::Bytes(detail.as_bytes().to_vec()))
        });

        // Still has 2 handlers (HttpError and ValidationErrors)
        assert_eq!(handlers.len(), 2);

        let ctx = test_context();
        let err = crate::HttpError::bad_request().with_detail("test error");

        let response = handlers.handle(&ctx, err);
        assert!(response.is_some());

        let response = response.unwrap();
        assert_eq!(response.status().as_u16(), 400);

        // Check custom header was added
        let custom_header = response
            .headers()
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-custom-error"))
            .map(|(_, v)| v.as_slice());
        assert_eq!(custom_header, Some(b"true".as_slice()));
    }

    #[test]
    fn exception_handlers_override_default_validation_errors() {
        // Start with default handlers
        let mut handlers = ExceptionHandlers::with_defaults();

        // Override ValidationErrors handler
        handlers.register::<crate::ValidationErrors>(|_ctx, errs| {
            // Custom handler that returns 400 instead of 422
            Response::with_status(StatusCode::BAD_REQUEST)
                .header("x-error-count", errs.len().to_string().as_bytes().to_vec())
        });

        let ctx = test_context();
        let mut errs = crate::ValidationErrors::new();
        errs.push(crate::ValidationError::missing(
            crate::error::loc::body_field("name"),
        ));
        errs.push(crate::ValidationError::missing(
            crate::error::loc::body_field("email"),
        ));

        let response = handlers.handle(&ctx, errs);
        assert!(response.is_some());

        let response = response.unwrap();
        // Custom handler returns 400 instead of 422
        assert_eq!(response.status().as_u16(), 400);

        // Check custom header
        let count_header = response
            .headers()
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-error-count"))
            .map(|(_, v)| v.as_slice());
        assert_eq!(count_header, Some(b"2".as_slice()));
    }

    #[test]
    fn exception_handlers_debug_format() {
        let handlers = ExceptionHandlers::new()
            .handler::<TestError>(|_ctx, _err| Response::with_status(StatusCode::BAD_REQUEST));

        let debug = format!("{:?}", handlers);
        assert!(debug.contains("ExceptionHandlers"));
        assert!(debug.contains("count"));
        assert!(debug.contains("1"));
    }

    #[test]
    fn app_debug_includes_exception_handlers() {
        let app = App::builder()
            .exception_handler::<TestError, _>(|_ctx, _err| {
                Response::with_status(StatusCode::BAD_REQUEST)
            })
            .get("/", test_handler)
            .build();

        let debug = format!("{:?}", app);
        assert!(debug.contains("exception_handlers"));
    }

    #[test]
    fn app_builder_debug_includes_exception_handlers() {
        let builder = App::builder().exception_handler::<TestError, _>(|_ctx, _err| {
            Response::with_status(StatusCode::BAD_REQUEST)
        });

        let debug = format!("{:?}", builder);
        assert!(debug.contains("exception_handlers"));
    }

    // =========================================================================
    // Lifecycle Hooks Tests
    // =========================================================================

    // --- Startup Hooks: Registration ---

    #[test]
    fn app_builder_startup_hook_registration() {
        let builder = App::builder().on_startup(|| Ok(())).on_startup(|| Ok(()));

        assert_eq!(builder.startup_hook_count(), 2);
    }

    #[test]
    fn app_builder_shutdown_hook_registration() {
        let builder = App::builder().on_shutdown(|| {}).on_shutdown(|| {});

        assert_eq!(builder.shutdown_hook_count(), 2);
    }

    #[test]
    fn app_builder_mixed_hooks() {
        let builder = App::builder()
            .on_startup(|| Ok(()))
            .on_shutdown(|| {})
            .on_startup(|| Ok(()))
            .on_shutdown(|| {});

        assert_eq!(builder.startup_hook_count(), 2);
        assert_eq!(builder.shutdown_hook_count(), 2);
    }

    #[test]
    fn app_pending_hooks_count() {
        let app = App::builder()
            .on_startup(|| Ok(()))
            .on_startup(|| Ok(()))
            .on_shutdown(|| {})
            .get("/", test_handler)
            .build();

        assert_eq!(app.pending_startup_hooks(), 2);
        assert_eq!(app.pending_shutdown_hooks(), 1);
    }

    // --- Startup Hooks: Execution Order (FIFO) ---

    #[test]
    fn startup_hooks_run_in_fifo_order() {
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));

        let order1 = Arc::clone(&order);
        let order2 = Arc::clone(&order);
        let order3 = Arc::clone(&order);

        let app = App::builder()
            .on_startup(move || {
                order1.lock().push(1);
                Ok(())
            })
            .on_startup(move || {
                order2.lock().push(2);
                Ok(())
            })
            .on_startup(move || {
                order3.lock().push(3);
                Ok(())
            })
            .get("/", test_handler)
            .build();

        let outcome = futures_executor::block_on(app.run_startup_hooks());
        assert!(outcome.can_proceed());

        // FIFO: 1, 2, 3
        assert_eq!(*order.lock(), vec![1, 2, 3]);

        // Hooks consumed
        assert_eq!(app.pending_startup_hooks(), 0);
    }

    // --- Shutdown Hooks: Execution Order (LIFO) ---

    #[test]
    fn shutdown_hooks_run_in_lifo_order() {
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));

        let order1 = Arc::clone(&order);
        let order2 = Arc::clone(&order);
        let order3 = Arc::clone(&order);

        let app = App::builder()
            .on_shutdown(move || {
                order1.lock().push(1);
            })
            .on_shutdown(move || {
                order2.lock().push(2);
            })
            .on_shutdown(move || {
                order3.lock().push(3);
            })
            .get("/", test_handler)
            .build();

        futures_executor::block_on(app.run_shutdown_hooks());

        // LIFO: 3, 2, 1
        assert_eq!(*order.lock(), vec![3, 2, 1]);

        // Hooks consumed
        assert_eq!(app.pending_shutdown_hooks(), 0);
    }

    #[test]
    fn mixed_shutdown_hooks_share_lifo_order_in_app_and_controller() {
        for transfer in [false, true] {
            let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let first = Arc::clone(&order);
            let second = Arc::clone(&order);
            let third = Arc::clone(&order);
            let fourth = Arc::clone(&order);
            let app = App::builder()
                .on_shutdown_async(move || async move { first.lock().push(1) })
                .on_shutdown(move || second.lock().push(2))
                .on_shutdown_async(move || async move { third.lock().push(3) })
                .on_shutdown(move || fourth.lock().push(4))
                .build();

            if transfer {
                let controller = ShutdownController::new();
                app.transfer_shutdown_hooks(&controller);
                assert_eq!(controller.hook_count(), 4);
                while let Some(hook) = controller.pop_hook() {
                    if let Some(future) = hook.run() {
                        futures_executor::block_on(future);
                    }
                }
            } else {
                futures_executor::block_on(app.run_shutdown_hooks());
            }
            assert_eq!(*order.lock(), [4, 3, 2, 1]);
            assert_eq!(app.pending_shutdown_hooks(), 0);
        }
    }

    #[test]
    fn shutdown_hook_panics_do_not_skip_remaining_resource_cleanup() {
        use std::task::{Context, Poll};

        struct PanicOnDrop;
        impl Future for PanicOnDrop {
            type Output = ();

            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                Poll::Ready(())
            }
        }
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("shutdown future destructor");
            }
        }

        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let first = Arc::clone(&order);
        let second = Arc::clone(&order);
        let third = Arc::clone(&order);
        let fourth = Arc::clone(&order);
        let app = App::builder()
            .on_shutdown(move || first.lock().push(1))
            .on_shutdown_async(|| PanicOnDrop)
            .on_shutdown_async(move || async move { second.lock().push(2) })
            .on_shutdown_async(|| async { panic!("shutdown future poll") })
            .on_shutdown(move || third.lock().push(3))
            .on_shutdown_async(|| -> std::future::Ready<()> {
                panic!("shutdown future construction")
            })
            .on_shutdown_async(move || async move { fourth.lock().push(4) })
            .on_shutdown(|| panic!("synchronous shutdown hook"))
            .build();

        futures_executor::block_on(app.run_shutdown_hooks());
        assert_eq!(*order.lock(), [4, 3, 2, 1]);
        assert_eq!(app.pending_shutdown_hooks(), 0);
        futures_executor::block_on(app.run_shutdown_hooks());
        assert_eq!(*order.lock(), [4, 3, 2, 1]);
    }

    #[test]
    fn cancelled_shutdown_resumes_pending_future_without_repeating_hooks() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::task::{Context, Poll, Waker};

        for transfer in [false, true] {
            let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let ready = Arc::new(AtomicBool::new(false));
            let factories = Arc::new(AtomicUsize::new(0));
            let polls = Arc::new(AtomicUsize::new(0));
            let first = Arc::clone(&order);
            let pending_order = Arc::clone(&order);
            let last = Arc::clone(&order);
            let factory_count = Arc::clone(&factories);
            let poll_count = Arc::clone(&polls);
            let can_complete = Arc::clone(&ready);
            let app = App::builder()
                .on_shutdown(move || first.lock().push(1))
                .on_shutdown_async(move || {
                    factory_count.fetch_add(1, Ordering::SeqCst);
                    let mut started = false;
                    std::future::poll_fn(move |_| {
                        poll_count.fetch_add(1, Ordering::SeqCst);
                        if !started {
                            pending_order.lock().push(2);
                            started = true;
                        }
                        if can_complete.load(Ordering::SeqCst) {
                            pending_order.lock().push(3);
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    })
                })
                .on_shutdown(move || last.lock().push(4))
                .build();

            let mut drain = Box::pin(app.run_shutdown_hooks());
            let mut task = Context::from_waker(Waker::noop());
            assert!(drain.as_mut().poll(&mut task).is_pending());
            assert_eq!(*order.lock(), [4, 2]);
            drop(drain);
            assert_eq!(app.pending_shutdown_hooks(), 2);

            ready.store(true, Ordering::SeqCst);
            if transfer {
                let controller = ShutdownController::new();
                app.transfer_shutdown_hooks(&controller);
                while let Some(hook) = controller.pop_hook() {
                    if let Some(future) = hook.run() {
                        futures_executor::block_on(future);
                    }
                }
            } else {
                futures_executor::block_on(app.run_shutdown_hooks());
            }
            assert_eq!(*order.lock(), [4, 2, 3, 1]);
            assert_eq!(factories.load(Ordering::SeqCst), 1);
            assert_eq!(polls.load(Ordering::SeqCst), 2);
            assert_eq!(app.pending_shutdown_hooks(), 0);
        }
    }

    // --- Startup Hooks: Success Outcome ---

    #[test]
    fn startup_hooks_success_outcome() {
        let app = App::builder()
            .on_startup(|| Ok(()))
            .on_startup(|| Ok(()))
            .get("/", test_handler)
            .build();

        let outcome = futures_executor::block_on(app.run_startup_hooks());
        assert!(matches!(outcome, StartupOutcome::Success));
        assert!(outcome.can_proceed());
    }

    // --- Startup Hooks: Fatal Error Aborts ---

    #[test]
    fn startup_hooks_fatal_error_aborts() {
        let app = App::builder()
            .on_startup(|| Ok(()))
            .on_startup(|| Err(StartupHookError::new("database connection failed")))
            .on_startup(|| Ok(())) // Should not run
            .get("/", test_handler)
            .build();

        let outcome = futures_executor::block_on(app.run_startup_hooks());
        assert!(!outcome.can_proceed());

        if let StartupOutcome::Aborted(err) = outcome {
            assert!(err.message.contains("database connection failed"));
            assert!(err.abort);
        } else {
            panic!("Expected Aborted outcome");
        }
    }

    #[test]
    fn startup_panics_become_fatal_errors_before_later_hooks_run() {
        use std::task::{Context, Poll};

        struct PanicOnDrop;
        impl Future for PanicOnDrop {
            type Output = Result<(), StartupHookError>;

            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
                Poll::Ready(Ok(()))
            }
        }
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("startup future destructor");
            }
        }

        for failure in 0..4 {
            let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let before = Arc::clone(&order);
            let after = Arc::clone(&order);
            let builder = App::builder().on_startup(move || {
                before.lock().push("before");
                Ok(())
            });
            let builder = match failure {
                0 => builder.on_startup(|| panic!("synchronous startup hook")),
                1 => builder.on_startup_async(
                    || -> std::future::Ready<Result<(), StartupHookError>> {
                        panic!("startup future construction")
                    },
                ),
                2 => builder.on_startup_async(|| async { panic!("startup future poll") }),
                _ => builder.on_startup_async(|| PanicOnDrop),
            };
            let app = builder
                .on_startup(move || {
                    after.lock().push("after");
                    Ok(())
                })
                .build();

            let StartupOutcome::Aborted(error) =
                futures_executor::block_on(app.run_startup_hooks())
            else {
                panic!("panicking startup must return a fatal error");
            };
            assert!(error.abort);
            assert!(error.message.contains("panicked"));
            assert_eq!(*order.lock(), ["before"]);
            assert_eq!(app.pending_startup_hooks(), 0);
        }
    }

    #[test]
    fn startup_abort_isolates_destructors_of_unstarted_callbacks() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DropHook(Arc<AtomicUsize>);
        impl Drop for DropHook {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
                panic!("unstarted callback destructor");
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let first = DropHook(Arc::clone(&drops));
        let second = DropHook(Arc::clone(&drops));
        let app = App::builder()
            .on_startup(|| Err(StartupHookError::new("original startup failure")))
            .on_startup(move || {
                drop(first);
                Ok(())
            })
            .on_startup(move || {
                drop(second);
                Ok(())
            })
            .build();

        let StartupOutcome::Aborted(error) = futures_executor::block_on(app.run_startup_hooks())
        else {
            panic!("startup must abort");
        };
        assert_eq!(error.message, "original startup failure");
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    // --- Startup Hooks: Non-Fatal Error Continues ---

    #[test]
    fn startup_hooks_non_fatal_error_continues() {
        let app = App::builder()
            .on_startup(|| Ok(()))
            .on_startup(|| Err(StartupHookError::non_fatal("optional feature unavailable")))
            .on_startup(|| Ok(())) // Should still run
            .get("/", test_handler)
            .build();

        let outcome = futures_executor::block_on(app.run_startup_hooks());
        assert!(outcome.can_proceed());

        if let StartupOutcome::PartialSuccess { warnings } = outcome {
            assert_eq!(warnings, 1);
        } else {
            panic!("Expected PartialSuccess outcome");
        }
    }

    // --- Startup Hook Error Types ---

    #[test]
    fn startup_hook_error_builder() {
        let err = StartupHookError::new("test error")
            .with_hook_name("database_init")
            .with_abort(false);

        assert_eq!(err.hook_name.as_deref(), Some("database_init"));
        assert_eq!(err.message, "test error");
        assert!(!err.abort);
    }

    #[test]
    fn startup_hook_error_display() {
        let err = StartupHookError::new("connection failed").with_hook_name("redis_init");

        let display = format!("{}", err);
        assert!(display.contains("redis_init"));
        assert!(display.contains("connection failed"));
    }

    #[test]
    fn startup_hook_error_non_fatal() {
        let err = StartupHookError::non_fatal("optional feature");
        assert!(!err.abort);
    }

    // --- Transfer Shutdown Hooks to Controller ---

    #[test]
    fn transfer_shutdown_hooks_to_controller() {
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));

        let order1 = Arc::clone(&order);
        let order2 = Arc::clone(&order);

        let app = App::builder()
            .on_shutdown(move || {
                order1.lock().push(1);
            })
            .on_shutdown(move || {
                order2.lock().push(2);
            })
            .get("/", test_handler)
            .build();

        let controller = ShutdownController::new();
        app.transfer_shutdown_hooks(&controller);

        // App hooks consumed
        assert_eq!(app.pending_shutdown_hooks(), 0);

        // Controller has the hooks
        assert_eq!(controller.hook_count(), 2);

        // Run via controller (LIFO order)
        while let Some(hook) = controller.pop_hook() {
            hook.run();
        }

        // LIFO order via controller
        assert_eq!(*order.lock(), vec![2, 1]);
    }

    // --- Debug Format Includes Hooks ---

    #[test]
    fn app_debug_includes_hooks() {
        let app = App::builder()
            .on_startup(|| Ok(()))
            .on_shutdown(|| {})
            .get("/", test_handler)
            .build();

        let debug = format!("{:?}", app);
        assert!(debug.contains("startup_hooks"));
        assert!(debug.contains("shutdown_hooks"));
    }

    #[test]
    fn app_builder_debug_includes_hooks() {
        let builder = App::builder().on_startup(|| Ok(())).on_shutdown(|| {});

        let debug = format!("{:?}", builder);
        assert!(debug.contains("startup_hooks"));
        assert!(debug.contains("shutdown_hooks"));
    }

    // --- Startup Outcome Accessors ---

    #[test]
    fn startup_outcome_success() {
        let outcome = StartupOutcome::Success;
        assert!(outcome.can_proceed());
        assert!(outcome.into_error().is_none());
    }

    #[test]
    fn startup_outcome_partial_success() {
        let outcome = StartupOutcome::PartialSuccess { warnings: 2 };
        assert!(outcome.can_proceed());
        assert!(outcome.into_error().is_none());
    }

    #[test]
    fn startup_outcome_aborted() {
        let err = StartupHookError::new("fatal");
        let outcome = StartupOutcome::Aborted(err);
        assert!(!outcome.can_proceed());

        let err = outcome.into_error();
        assert!(err.is_some());
        assert_eq!(err.unwrap().message, "fatal");
    }

    // --- Multiple Non-Fatal Errors ---

    #[test]
    fn startup_hooks_multiple_non_fatal_errors() {
        let app = App::builder()
            .on_startup(|| Err(StartupHookError::non_fatal("warning 1")))
            .on_startup(|| Ok(()))
            .on_startup(|| Err(StartupHookError::non_fatal("warning 2")))
            .on_startup(|| Err(StartupHookError::non_fatal("warning 3")))
            .get("/", test_handler)
            .build();

        let outcome = futures_executor::block_on(app.run_startup_hooks());
        assert!(outcome.can_proceed());

        if let StartupOutcome::PartialSuccess { warnings } = outcome {
            assert_eq!(warnings, 3);
        } else {
            panic!("Expected PartialSuccess");
        }
    }

    // --- Empty Hooks ---

    #[test]
    fn empty_startup_hooks() {
        let app = App::builder().get("/", test_handler).build();

        let outcome = futures_executor::block_on(app.run_startup_hooks());
        assert!(matches!(outcome, StartupOutcome::Success));
    }

    #[test]
    fn empty_shutdown_hooks() {
        let app = App::builder().get("/", test_handler).build();

        // Should not panic with empty hooks
        futures_executor::block_on(app.run_shutdown_hooks());
    }

    // --- Hooks Can Only Run Once ---

    #[test]
    fn startup_hooks_consumed_after_run() {
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter_clone = Arc::clone(&counter);

        let app = App::builder()
            .on_startup(move || {
                counter_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .get("/", test_handler)
            .build();

        // First run
        futures_executor::block_on(app.run_startup_hooks());
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Second run - no hooks left
        futures_executor::block_on(app.run_startup_hooks());
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn shutdown_hooks_consumed_after_run() {
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter_clone = Arc::clone(&counter);

        let app = App::builder()
            .on_shutdown(move || {
                counter_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .get("/", test_handler)
            .build();

        // First run
        futures_executor::block_on(app.run_shutdown_hooks());
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Second run - no hooks left
        futures_executor::block_on(app.run_shutdown_hooks());
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn root_path_strips_trailing_slashes() {
        let config = AppConfig::new().root_path("/api/");
        assert_eq!(config.root_path, "/api");

        let config = AppConfig::new().root_path("/api///");
        assert_eq!(config.root_path, "/api");

        let config = AppConfig::new().root_path("/api");
        assert_eq!(config.root_path, "/api");

        // Empty root_path stays empty
        let config = AppConfig::new().root_path("");
        assert_eq!(config.root_path, "");
    }

    #[test]
    fn proxy_root_path_reaches_docs_and_openapi_without_changing_routes() {
        let app = App::builder()
            .config(AppConfig::new().root_path("/gateway/v1/"))
            .get("/items", test_handler)
            .enable_docs(
                crate::docs::DocsConfig::new()
                    .docs_path(Some("/api-docs".to_owned()))
                    .redoc_path(Some("/reference".to_owned()))
                    .openapi_path("/schema.json"),
            )
            .build();
        let ctx = test_context();
        let mut request = Request::new(Method::Get, "/api-docs");
        let response = futures_executor::block_on(app.handle(&ctx, &mut request));
        assert_eq!(response.status(), StatusCode::OK);
        let ResponseBody::Bytes(body) = response.body_ref() else {
            panic!("expected docs HTML");
        };
        let html = std::str::from_utf8(body).unwrap();
        assert!(html.contains("url: \"/gateway/v1/schema.json\""));
        assert!(html.contains(
            "oauth2RedirectUrl: window.location.origin + \"/gateway/v1/api-docs/oauth2-redirect\""
        ));
        assert_eq!(request.root_path(), "/gateway/v1");

        let mut request = Request::new(Method::Get, "/reference");
        let response = futures_executor::block_on(app.handle(&ctx, &mut request));
        let ResponseBody::Bytes(body) = response.body_ref() else {
            panic!("expected ReDoc HTML");
        };
        assert!(
            std::str::from_utf8(body)
                .unwrap()
                .contains("spec-url=\"/gateway/v1/schema.json\"")
        );

        let mut request = Request::new(Method::Get, "/schema.json");
        let response = futures_executor::block_on(app.handle(&ctx, &mut request));
        let ResponseBody::Bytes(body) = response.body_ref() else {
            panic!("expected OpenAPI JSON");
        };
        let spec: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(spec["servers"][0]["url"], "/gateway/v1");
        assert!(spec["paths"].get("/items").is_some());
        assert!(spec["paths"].get("/gateway/v1/items").is_none());
        assert_eq!(
            futures_executor::block_on(app.handle(
                &ctx,
                &mut Request::new(Method::Get, "/api-docs/oauth2-redirect")
            ))
            .status(),
            StatusCode::OK
        );
    }

    #[test]
    fn proxy_server_entry_preserves_explicit_servers_and_respects_opt_out() {
        for include_root in [true, false] {
            let app = App::builder()
                .config(
                    AppConfig::new()
                        .root_path("/api")
                        .root_path_in_servers(include_root),
                )
                .openapi(OpenApiConfig::new().server("https://example.com", None))
                .build();
            let spec: serde_json::Value =
                serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
            let servers = spec["servers"].as_array().unwrap();
            assert_eq!(servers.len(), if include_root { 2 } else { 1 });
            assert_eq!(servers.last().unwrap()["url"], "https://example.com");
            if include_root {
                assert_eq!(servers[0]["url"], "/api");
            }
        }
        let app = App::builder()
            .config(AppConfig::new().root_path("/api"))
            .openapi(OpenApiConfig::new().server("/api", Some("Explicit".to_owned())))
            .build();
        let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        assert_eq!(spec["servers"].as_array().unwrap().len(), 1);
        assert_eq!(spec["servers"][0]["description"], "Explicit");
    }

    #[test]
    fn app_and_request_reverse_routes_work_with_docs_disabled() {
        let route = Route::new(Method::Get, "/files/{*path}").operation_id("download");
        let app = App::builder()
            .config(AppConfig::new().root_path("/api"))
            .route_entry(RouteEntry::from_route(route, |_ctx, req| {
                let url = req
                    .url_for("download", &[("path", "reports/a?#b.txt")], &[])
                    .unwrap();
                assert_eq!(req.root_path(), "/api");
                std::future::ready(Response::ok().body_text(url))
            }))
            .build();
        assert!(app.openapi_spec().is_none());
        assert_eq!(
            app.url_for("download", &[("path", "reports/a?#b.txt")], &[("q", "a b")])
                .unwrap(),
            "/api/files/reports/a%3F%23b.txt?q=a%20b"
        );
        let ctx = test_context();
        let response = futures_executor::block_on(
            app.handle(&ctx, &mut Request::new(Method::Get, "/files/report.txt")),
        );
        let ResponseBody::Bytes(body) = response.body_ref() else {
            panic!("expected generated URL");
        };
        assert_eq!(body, b"/api/files/reports/a%3F%23b.txt");
        assert!(app.url_for("missing", &[], &[]).is_err());
        assert!(app.url_for("download", &[], &[]).is_err());
    }

    #[test]
    fn invalid_root_paths_are_rejected_even_via_public_config_fields() {
        for root_path in [
            "relative",
            "//evil.example",
            "/api?query",
            "/api#fragment",
            "/api\\path",
            "/api\n",
            "/a/../b",
            "/a/%2e%2E/b",
            "/bad%2",
            "/bad%GG",
        ] {
            let config = AppConfig {
                root_path: root_path.to_owned(),
                ..AppConfig::default()
            };
            assert!(std::panic::catch_unwind(|| App::builder().config(config).build()).is_err());
        }
    }

    #[test]
    fn named_mounts_generate_dispatchable_urls_from_apps_and_requests() {
        let leaf = Arc::new(
            App::builder()
                .config(AppConfig::new().root_path("/standalone"))
                .route_entry(RouteEntry::from_route(
                    Route::new(Method::Get, "/item/{id:int}/").operation_id("item"),
                    health_handler,
                ))
                .build(),
        );
        let middle = Arc::new(
            App::builder()
                .mount_named("/café 50%", "store", Arc::clone(&leaf))
                .get("/link", |_ctx, req| {
                    let link = req.url_for("store:item", &[("id", "42")], &[("q", "a/b")]);
                    std::future::ready(Response::ok().body_text(link.unwrap()))
                })
                .build(),
        );
        let parent = App::builder()
            .config(AppConfig::new().root_path("/proxy"))
            .mount_named("/v1", "stable", Arc::clone(&middle))
            .mount_named("/preview", "preview", middle)
            .mount("/hidden", Arc::clone(&leaf))
            .build();
        for (namespace, prefix) in [("stable", "/v1"), ("preview", "/preview")] {
            let url = parent
                .url_for(
                    &format!("{namespace}:store:item"),
                    &[("id", "42")],
                    &[("q", "a/b")],
                )
                .unwrap();
            assert_eq!(
                url,
                format!("/proxy{prefix}/caf%C3%A9%2050%25/item/42/?q=a%2Fb")
            );
            let response = futures_executor::block_on(parent.handle(
                &test_context(),
                &mut Request::new(Method::Get, format!("{prefix}/link")),
            ));
            let ResponseBody::Bytes(body) = response.body_ref() else {
                panic!("expected link generated from the mounted request");
            };
            assert_eq!(body.as_slice(), url.as_bytes());
            let mut request =
                Request::from_target(Method::Get, url.strip_prefix("/proxy").unwrap()).unwrap();
            let response = futures_executor::block_on(parent.handle(&test_context(), &mut request));
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert_eq!(
            leaf.url_for("item", &[("id", "3")], &[]).unwrap(),
            "/standalone/item/3/"
        );
        assert!(matches!(
            parent.url_for("hidden:item", &[("id", "3")], &[]),
            Err(crate::routing::UrlError::RouteNotFound { .. })
        ));
        assert!(matches!(
            parent.url_for("stable:store:item", &[("id", "abc")], &[]),
            Err(crate::routing::UrlError::InvalidParam { name, .. }) if name == "stable:store:item"
        ));
    }

    #[test]
    fn ambiguous_reverse_route_names_do_not_break_request_routing() {
        let app = App::builder()
            .route_entry(RouteEntry::from_route(
                Route::new(Method::Get, "/one").operation_id("shared"),
                test_handler,
            ))
            .route_entry(RouteEntry::from_route(
                Route::new(Method::Get, "/two").operation_id("shared"),
                health_handler,
            ))
            .build();
        assert!(matches!(
            app.url_for("shared", &[], &[]),
            Err(crate::routing::UrlError::AmbiguousRoute { .. })
        ));
        let ctx = test_context();
        for path in ["/one", "/two"] {
            assert_eq!(
                futures_executor::block_on(app.handle(&ctx, &mut Request::new(Method::Get, path)))
                    .status(),
                StatusCode::OK
            );
        }
    }

    #[test]
    fn fluent_route_ids_are_shared_by_openapi_and_reverse_routing() {
        let app = App::builder()
            .config(AppConfig::new().root_path("/proxy"))
            .get("/Foo-Bar", test_handler)
            .get("/", health_handler)
            .openapi(OpenApiConfig::new())
            .build();
        let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        for path in ["/Foo-Bar", "/"] {
            let id = spec["paths"][path]["get"]["operationId"].as_str().unwrap();
            assert_eq!(app.url_for(id, &[], &[]).unwrap(), format!("/proxy{path}"));
        }
    }
}
