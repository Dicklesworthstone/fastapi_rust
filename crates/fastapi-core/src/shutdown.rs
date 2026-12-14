//! Graceful shutdown coordination for the server.
//!
//! This module provides graceful shutdown using asupersync's structured concurrency:
//!
//! # Shutdown Phases
//!
//! 1. **Stop accepting**: Server stops accepting new connections
//! 2. **Shutdown flag**: New requests receive 503 Service Unavailable
//! 3. **Grace period**: In-flight requests get remaining time to complete
//! 4. **Cancellation**: Remaining requests cancelled after grace period
//! 5. **Shutdown hooks**: Registered cleanup callbacks run
//! 6. **Region close**: Server region fully closed
//!
//! # Signal Handling
//!
//! The application forwards operating-system signals or other stop events to
//! [`ShutdownController::shutdown`]. The first event starts draining; a second
//! event ends draining immediately. Cleanup still receives its bounded allowance.
//! The wrapped service observes the same controller to stop admitting work.
//!
//! # Example
//!
//! ```ignore
//! use fastapi_core::shutdown::{ShutdownController, GracefulShutdown, ShutdownOutcome};
//! use std::time::Duration;
//!
//! async fn run_server(cx: &asupersync::Cx) -> Result<(), asupersync::time::SleepError> {
//!     let controller = ShutdownController::new();
//!
//!     // Forward the application's shutdown signal to controller.shutdown().
//!     // The wrapped service must observe this controller's receiver too.
//!
//!     // Run with graceful shutdown
//!     let shutdown = GracefulShutdown::new(controller.subscribe())
//!         .grace_period(Duration::from_secs(30));
//!
//!     let result = shutdown.run(cx, server_main()).await?;
//!     match result {
//!         ShutdownOutcome::Completed(r) => println!("Server completed: {:?}", r),
//!         ShutdownOutcome::GracefulShutdown => println!("Graceful shutdown"),
//!         ShutdownOutcome::ForcedShutdown => println!("Forced shutdown"),
//!         ShutdownOutcome::DeadlineExpired => println!("Drain deadline expired"),
//!     }
//!     Ok(())
//! }
//! ```

use asupersync::time::{SleepError, TimerDriverHandle, TimerHandle};
use asupersync::{Budget, CancelReason, Cx, Time};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::dependency::CleanupStack;

// ============================================================================
// Shutdown Phase State Machine
// ============================================================================

/// Current phase of the shutdown process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ShutdownPhase {
    /// Server is running normally.
    Running = 0,
    /// Stop accepting new connections.
    StopAccepting = 1,
    /// Shutdown flag set; new requests get 503.
    ShutdownFlagged = 2,
    /// Grace period for in-flight requests.
    GracePeriod = 3,
    /// Cancelling remaining requests.
    Cancelling = 4,
    /// Running shutdown hooks.
    RunningHooks = 5,
    /// Server fully stopped.
    Stopped = 6,
}

impl ShutdownPhase {
    /// Returns true if the server should stop accepting connections.
    #[must_use]
    pub fn should_reject_connections(self) -> bool {
        self as u8 >= Self::StopAccepting as u8
    }

    /// Returns true if new requests should receive 503.
    #[must_use]
    pub fn should_reject_requests(self) -> bool {
        self as u8 >= Self::ShutdownFlagged as u8
    }

    /// Returns true if the server is in a shutdown state.
    #[must_use]
    pub fn is_shutting_down(self) -> bool {
        self as u8 >= Self::StopAccepting as u8
    }

    /// Returns true if cleanup is complete.
    #[must_use]
    pub fn is_stopped(self) -> bool {
        self == Self::Stopped
    }
}

impl From<u8> for ShutdownPhase {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Running,
            1 => Self::StopAccepting,
            2 => Self::ShutdownFlagged,
            3 => Self::GracePeriod,
            4 => Self::Cancelling,
            5 => Self::RunningHooks,
            _ => Self::Stopped,
        }
    }
}

// ============================================================================
// Shutdown State (Shared)
// ============================================================================

/// Keep the drain result when a later owner resumes interrupted cleanup.
/// Explicit cancellation takes precedence over a concurrent deadline expiry.
#[derive(Clone, Copy)]
#[repr(u8)]
enum ShutdownCause {
    Graceful = 0,
    DeadlineExpired = 1,
    Forced = 2,
}

/// Shared state for shutdown coordination.
struct ShutdownState {
    /// Current shutdown phase.
    phase: AtomicU8,
    /// Flag for forced shutdown (second signal).
    forced: AtomicBool,
    /// The reason serving work ended, retained across cleanup cancellation.
    cause: AtomicU8,
    /// Wakers waiting for shutdown.
    wakers: parking_lot::Mutex<Vec<Waker>>,
    /// Shutdown hooks to run.
    hooks: parking_lot::Mutex<Vec<ShutdownHook>>,
    /// A pending hook survives cancellation of its current drain owner.
    active_hook: CleanupStack,
    /// In-flight request count.
    in_flight: std::sync::atomic::AtomicUsize,
}

impl ShutdownState {
    fn new() -> Self {
        Self {
            phase: AtomicU8::new(ShutdownPhase::Running as u8),
            forced: AtomicBool::new(false),
            cause: AtomicU8::new(ShutdownCause::Graceful as u8),
            wakers: parking_lot::Mutex::new(Vec::new()),
            hooks: parking_lot::Mutex::new(Vec::new()),
            active_hook: CleanupStack::new(),
            in_flight: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn phase(&self) -> ShutdownPhase {
        ShutdownPhase::from(self.phase.load(Ordering::Acquire))
    }

    fn advance_to(&self, phase: ShutdownPhase) {
        let previous = self.phase.fetch_max(phase as u8, Ordering::AcqRel);
        if previous < phase as u8 {
            self.wake_all();
        }
    }

    fn try_advance_phase(&self, from: ShutdownPhase, to: ShutdownPhase) -> bool {
        let advanced = self
            .phase
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if advanced {
            self.wake_all();
        }
        advanced
    }

    fn is_forced(&self) -> bool {
        self.forced.load(Ordering::Acquire)
    }

    fn set_forced(&self) {
        self.record_cause(ShutdownCause::Forced);
        self.forced.store(true, Ordering::Release);
        self.wake_all();
    }

    fn record_cause(&self, cause: ShutdownCause) {
        self.cause.fetch_max(cause as u8, Ordering::AcqRel);
    }

    fn cause(&self) -> ShutdownCause {
        match self.cause.load(Ordering::Acquire) {
            0 => ShutdownCause::Graceful,
            1 => ShutdownCause::DeadlineExpired,
            _ => ShutdownCause::Forced,
        }
    }

    fn wake_all(&self) {
        let wakers = std::mem::take(&mut *self.wakers.lock());
        for waker in wakers {
            waker.wake();
        }
    }

    fn register_waker(&self, waker: &Waker) {
        let mut wakers = self.wakers.lock();
        if !wakers.iter().any(|w| w.will_wake(waker)) {
            wakers.push(waker.clone());
        }
    }

    fn increment_in_flight(&self) -> usize {
        self.in_flight.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn decrement_in_flight(&self) -> usize {
        let remaining = self.in_flight.fetch_sub(1, Ordering::AcqRel) - 1;
        if remaining == 0 {
            self.wake_all();
        }
        remaining
    }

    fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }
}

// ============================================================================
// Shutdown Controller
// ============================================================================

/// Controller for initiating and coordinating shutdown.
///
/// Create one controller per server and share it via [`subscribe()`](Self::subscribe).
#[derive(Clone)]
pub struct ShutdownController {
    state: Arc<ShutdownState>,
}

impl ShutdownController {
    /// Create a new shutdown controller.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(ShutdownState::new()),
        }
    }

    /// Create a receiver to wait for shutdown signals.
    #[must_use]
    pub fn subscribe(&self) -> ShutdownReceiver {
        ShutdownReceiver {
            state: Arc::clone(&self.state),
        }
    }

    /// Get the current shutdown phase.
    #[must_use]
    pub fn phase(&self) -> ShutdownPhase {
        self.state.phase()
    }

    /// Check if shutdown has been initiated.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.state.phase().is_shutting_down()
    }

    /// Check if forced shutdown was requested.
    #[must_use]
    pub fn is_forced(&self) -> bool {
        self.state.is_forced()
    }

    /// Initiate graceful shutdown.
    ///
    /// This begins the shutdown sequence. If shutdown is already in progress,
    /// calling this again triggers forced shutdown.
    pub fn shutdown(&self) {
        if !self
            .state
            .try_advance_phase(ShutdownPhase::Running, ShutdownPhase::StopAccepting)
            && !self.state.phase().is_stopped()
            && !self.state.is_forced()
        {
            // Second signal = forced shutdown
            self.state.set_forced();
        }
    }

    /// Force immediate shutdown without grace period.
    pub fn force_shutdown(&self) {
        if !self.state.phase().is_stopped() {
            self.state.set_forced();
            self.state.advance_to(ShutdownPhase::Cancelling);
        }
    }

    /// Advance to the next shutdown phase.
    ///
    /// Returns `true` if the phase was advanced.
    pub fn advance_phase(&self) -> bool {
        let current = self.state.phase();
        let next = match current {
            ShutdownPhase::Running => ShutdownPhase::StopAccepting,
            ShutdownPhase::StopAccepting => ShutdownPhase::ShutdownFlagged,
            ShutdownPhase::ShutdownFlagged => ShutdownPhase::GracePeriod,
            ShutdownPhase::GracePeriod => ShutdownPhase::Cancelling,
            ShutdownPhase::Cancelling => ShutdownPhase::RunningHooks,
            ShutdownPhase::RunningHooks => ShutdownPhase::Stopped,
            ShutdownPhase::Stopped => return false,
        };
        if next == ShutdownPhase::Cancelling {
            self.state.record_cause(ShutdownCause::Forced);
        }
        self.state.try_advance_phase(current, next)
    }

    /// Register a shutdown hook to run during the RunningHooks phase.
    ///
    /// Hooks run in LIFO order (last registered runs first).
    pub fn register_hook<F>(&self, hook: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let mut hooks = self.state.hooks.lock();
        hooks.push(ShutdownHook::Sync(Box::new(hook)));
    }

    /// Register an async shutdown hook.
    pub fn register_async_hook<F, Fut>(&self, hook: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut hooks = self.state.hooks.lock();
        hooks.push(ShutdownHook::AsyncFactory(Box::new(move || {
            Box::pin(hook())
        })));
    }

    /// Pop and return the next shutdown hook to run.
    ///
    /// Returns `None` when all hooks have been run.
    pub fn pop_hook(&self) -> Option<ShutdownHook> {
        let mut hooks = self.state.hooks.lock();
        hooks.pop()
    }

    /// Returns the number of registered hooks.
    #[must_use]
    pub fn hook_count(&self) -> usize {
        self.state.hooks.lock().len() + self.state.active_hook.len()
    }

    /// Track a new in-flight request.
    ///
    /// Returns a guard that decrements the count when dropped.
    #[must_use]
    pub fn track_request(&self) -> InFlightGuard {
        self.state.increment_in_flight();
        InFlightGuard {
            state: Arc::clone(&self.state),
        }
    }

    /// Get the current in-flight request count.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.state.in_flight_count()
    }
}

impl Default for ShutdownController {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Shutdown Receiver
// ============================================================================

/// Receiver for shutdown signals.
///
/// Obtained from [`ShutdownController::subscribe()`].
#[derive(Clone)]
pub struct ShutdownReceiver {
    state: Arc<ShutdownState>,
}

impl ShutdownReceiver {
    /// Wait for shutdown to be initiated.
    ///
    /// Returns immediately if shutdown is already in progress.
    pub async fn wait(&self) {
        ShutdownWaitFuture { state: &self.state }.await
    }

    /// Get the current shutdown phase.
    #[must_use]
    pub fn phase(&self) -> ShutdownPhase {
        self.state.phase()
    }

    /// Check if shutdown has been initiated.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.state.phase().is_shutting_down()
    }

    /// Check if forced shutdown was requested.
    #[must_use]
    pub fn is_forced(&self) -> bool {
        self.state.is_forced()
    }
}

/// Future for waiting on shutdown.
struct ShutdownWaitFuture<'a> {
    state: &'a ShutdownState,
}

impl Future for ShutdownWaitFuture<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.state.phase().is_shutting_down() {
            Poll::Ready(())
        } else {
            self.state.register_waker(cx.waker());
            // Double-check after registering
            if self.state.phase().is_shutting_down() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }
}

// ============================================================================
// In-Flight Guard
// ============================================================================

/// RAII guard for tracking in-flight requests.
///
/// Decrements the in-flight count when dropped.
pub struct InFlightGuard {
    state: Arc<ShutdownState>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.state.decrement_in_flight();
    }
}

// ============================================================================
// Shutdown Hooks
// ============================================================================

/// A shutdown hook to run during cleanup.
pub enum ShutdownHook {
    /// Synchronous cleanup function.
    Sync(Box<dyn FnOnce() + Send>),
    /// Factory for async cleanup future.
    AsyncFactory(Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>),
}

impl ShutdownHook {
    /// Run the hook synchronously.
    ///
    /// For async hooks, this returns the future to await.
    pub fn run(self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        match self {
            Self::Sync(f) => {
                f();
                None
            }
            Self::AsyncFactory(f) => Some(f()),
        }
    }
}

// ============================================================================
// Graceful Shutdown Builder
// ============================================================================

/// Configuration for graceful shutdown.
#[derive(Clone)]
pub struct GracefulConfig {
    /// Grace period for in-flight requests.
    pub grace_period: Duration,
    /// Maximum teardown duration, starting after the serving future is dropped.
    pub cleanup_timeout: Duration,
    /// Budget allocated to cleanup operations.
    /// Deadlines are absolute instants in the supplied context's clock domain.
    pub cleanup_budget: Budget,
    /// Log shutdown events.
    pub log_events: bool,
}

impl Default for GracefulConfig {
    fn default() -> Self {
        Self {
            grace_period: Duration::from_secs(30),
            cleanup_timeout: Duration::from_secs(5),
            cleanup_budget: Budget::new().with_poll_quota(500),
            log_events: true,
        }
    }
}

/// Builder for graceful shutdown.
pub struct GracefulShutdown {
    receiver: ShutdownReceiver,
    config: GracefulConfig,
}

impl GracefulShutdown {
    /// Create a new graceful shutdown builder.
    #[must_use]
    pub fn new(receiver: ShutdownReceiver) -> Self {
        Self {
            receiver,
            config: GracefulConfig::default(),
        }
    }

    /// Set the grace period for in-flight requests.
    #[must_use]
    pub fn grace_period(mut self, duration: Duration) -> Self {
        self.config.grace_period = duration;
        self
    }

    /// Set the cleanup budget.
    #[must_use]
    pub fn cleanup_budget(mut self, budget: Budget) -> Self {
        self.config.cleanup_budget = budget;
        self
    }

    /// Bound teardown independently of the drain grace period.
    ///
    /// The duration starts when teardown begins. An earlier absolute deadline
    /// in [`Self::cleanup_budget`] wins. Zero discards hooks without invoking them.
    #[must_use]
    pub fn cleanup_timeout(mut self, duration: Duration) -> Self {
        self.config.cleanup_timeout = duration;
        self
    }

    /// Enable or disable event logging.
    #[must_use]
    pub fn log_events(mut self, enabled: bool) -> Self {
        self.config.log_events = enabled;
        self
    }

    /// Run a future with graceful shutdown support.
    ///
    /// The supplied future must observe this controller's shutdown notification
    /// and stop admitting work. After that notification, this wrapper continues
    /// polling the same future until it and all tracked requests finish, the
    /// grace deadline expires, or a second signal requests forced shutdown.
    /// The caller's earlier deadline also bounds draining. Parent cancellation
    /// starts shutdown; it does not suppress the separate cleanup allowance.
    ///
    /// Pending serving work and any completed shutdown result are dropped before
    /// hooks run in LIFO order. Each hook poll consumes one poll and cost unit
    /// from the cleanup budget. A panicking hook cannot suppress later hooks.
    /// Expiry discards unfinished cleanup, and only then is the controller marked
    /// `Stopped`. Serving-future panics are resumed after bounded teardown.
    /// Futures and synchronous callbacks must yield cooperatively.
    ///
    /// Normal completion before a shutdown signal returns `Completed` immediately
    /// and leaves hooks registered. Completion during shutdown runs hooks and
    /// returns `GracefulShutdown`. Grace or caller deadline expiry instead
    /// returns `DeadlineExpired`; explicit force or manual cancellation returns
    /// `ForcedShutdown`. Cleanup still receives the configured, bounded allowance.
    ///
    /// Use one drain owner per controller and await it to completion. Dropping
    /// this wrapper cannot execute asynchronous cleanup. `TcpServer` uses the
    /// runtime's distinct signal receiver: explicitly forward this controller's
    /// notification to `server.shutdown()` instead of mixing receiver types.
    ///
    /// # Errors
    ///
    /// Shutdown requires an authorized timer on `cx`. If unavailable, pending
    /// work is dropped and `TimerUnavailable` is returned; hooks remain registered
    /// for an owner with the required capability. No runtime or fallback timer is
    /// created. Immediately completed work does not require a timer. A captured
    /// serving or destructor panic is resumed instead of being replaced by a
    /// timer-capability error; hooks remain available for another owner.
    pub async fn run<F, T>(self, cx: &Cx, fut: F) -> Result<ShutdownOutcome<T>, SleepError>
    where
        F: Future<Output = T>,
    {
        let mut fut = Some(Box::pin(fut));
        let mut output = None;
        let mut panic = None;
        let drained = self.drain(cx, &mut fut, &mut output, &mut panic).await;
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(fut))) {
            self.receiver.state.record_cause(ShutdownCause::Forced);
            panic.get_or_insert(payload);
        }
        if matches!(drained, Ok(false)) && panic.is_none() {
            return Ok(ShutdownOutcome::Completed(
                output.expect("completed future has an output"),
            ));
        }
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(output)))
        {
            self.receiver.state.record_cause(ShutdownCause::Forced);
            panic.get_or_insert(payload);
        }
        let timer =
            match drained.and_then(|_| cx.timer_driver().ok_or(SleepError::TimerUnavailable)) {
                Ok(timer) => timer,
                Err(error) => {
                    if let Some(payload) = panic.take() {
                        std::panic::resume_unwind(payload);
                    }
                    return Err(error);
                }
            };
        self.receiver.state.advance_to(ShutdownPhase::RunningHooks);
        if self.config.log_events {
            cx.trace("Shutdown: serving work released; running cleanup hooks");
        }
        self.run_hooks(cx, timer).await;
        self.receiver.state.advance_to(ShutdownPhase::Stopped);
        if let Some(payload) = panic {
            std::panic::resume_unwind(payload);
        }
        Ok(match self.receiver.state.cause() {
            ShutdownCause::Graceful => ShutdownOutcome::GracefulShutdown,
            ShutdownCause::DeadlineExpired => ShutdownOutcome::DeadlineExpired,
            ShutdownCause::Forced => ShutdownOutcome::ForcedShutdown,
        })
    }

    async fn drain<F: Future>(
        &self,
        cx: &Cx,
        future: &mut Option<Pin<Box<F>>>,
        output: &mut Option<F::Output>,
        panic: &mut Option<Box<dyn std::any::Any + Send>>,
    ) -> Result<bool, SleepError> {
        let state = &self.receiver.state;
        let mut finished = false;
        let mut cancelled = std::pin::pin!(cx.cancelled());
        let mut owner_cancelled = false;
        let mut grace: Option<ShutdownDeadline> = None;
        let mut owner_deadline: Option<ShutdownDeadline> = None;
        std::future::poll_fn(|task| {
            state.register_waker(task.waker());
            loop {
                owner_cancelled |= !owner_cancelled && cancelled.as_mut().poll(task).is_ready();
                if owner_cancelled || cx.budget().is_past_deadline(cx.now()) {
                    state.advance_to(ShutdownPhase::StopAccepting);
                }
                if state.phase().is_shutting_down() {
                    if state.is_forced() || state.phase() as u8 >= ShutdownPhase::Cancelling as u8 {
                        return Poll::Ready(Ok(true));
                    }
                    if grace.is_none() {
                        let driver = cx.timer_driver().ok_or(SleepError::TimerUnavailable)?;
                        let deadline = driver.now() + self.config.grace_period;
                        let deadline = cx.budget().deadline.map_or(deadline, |at| at.min(deadline));
                        grace = Some(ShutdownDeadline::new(driver, deadline));
                        state.advance_to(ShutdownPhase::ShutdownFlagged);
                        state.advance_to(ShutdownPhase::GracePeriod);
                        if self.config.log_events {
                            cx.trace("Shutdown: draining serving work and tracked requests");
                        }
                    }
                    if grace
                        .as_mut()
                        .is_some_and(|deadline| deadline.expired(task))
                    {
                        state.record_cause(ShutdownCause::DeadlineExpired);
                        state.advance_to(ShutdownPhase::Cancelling);
                        return Poll::Ready(Ok(true));
                    }
                }
                if !finished {
                    match Self::poll_serving(future, output, task) {
                        Ok(ready) => finished = ready,
                        Err(payload) => {
                            *panic = Some(payload);
                            state.record_cause(ShutdownCause::Forced);
                            state.advance_to(ShutdownPhase::Cancelling);
                            return Poll::Ready(Ok(true));
                        }
                    }
                }
                // The serving future may itself deliver the shutdown signal.
                // Start its grace period on this poll without polling a ready
                // future twice or losing a concurrent cancellation wake.
                owner_cancelled |= !owner_cancelled && cancelled.as_mut().poll(task).is_ready();
                if owner_cancelled || cx.budget().is_past_deadline(cx.now()) {
                    state.advance_to(ShutdownPhase::StopAccepting);
                }
                if !state.phase().is_shutting_down() {
                    if finished {
                        return Poll::Ready(Ok(false));
                    }
                    if ShutdownDeadline::owner_expired(cx, &mut owner_deadline, task)? {
                        state.advance_to(ShutdownPhase::StopAccepting);
                        continue;
                    }
                    return Poll::Pending;
                }
                if finished {
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            drop(output.take())
                        }))
                    {
                        *panic = Some(payload);
                        state.record_cause(ShutdownCause::Forced);
                        state.advance_to(ShutdownPhase::Cancelling);
                        return Poll::Ready(Ok(true));
                    }
                }
                if grace.is_none() {
                    continue;
                }
                if state.is_forced() {
                    state.advance_to(ShutdownPhase::Cancelling);
                    return Poll::Ready(Ok(true));
                }
                if grace
                    .as_mut()
                    .is_some_and(|deadline| deadline.expired(task))
                {
                    state.record_cause(ShutdownCause::DeadlineExpired);
                    state.advance_to(ShutdownPhase::Cancelling);
                    return Poll::Ready(Ok(true));
                }
                return if finished && state.in_flight_count() == 0 {
                    Poll::Ready(Ok(true))
                } else {
                    Poll::Pending
                };
            }
        })
        .await
    }

    /// Retain the output before dropping ready work, so destructor panics do not
    /// bypass cleanup or keep a completed future's in-flight guard alive.
    fn poll_serving<F: Future>(
        future: &mut Option<Pin<Box<F>>>,
        output: &mut Option<F::Output>,
        task: &mut Context<'_>,
    ) -> Result<bool, Box<dyn std::any::Any + Send>> {
        let Poll::Ready(value) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            future
                .as_mut()
                .expect("unfinished serving future is retained")
                .as_mut()
                .poll(task)
        }))?
        else {
            return Ok(false);
        };
        *output = Some(value);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(future.take())))?;
        Ok(true)
    }

    async fn run_hooks(&self, cx: &Cx, timer: TimerDriverHandle) {
        let state = &self.receiver.state;
        let mut budget = self.config.cleanup_budget;
        let deadline = timer.now() + self.config.cleanup_timeout;
        let deadline = budget.deadline.map_or(deadline, |at| at.min(deadline));
        let mut deadline = ShutdownDeadline::new(timer, deadline);
        loop {
            if state.active_hook.is_empty() {
                let Some(hook) = state.hooks.lock().pop() else {
                    break;
                };
                state.active_hook.push(match hook {
                    ShutdownHook::Sync(callback) => Box::new(move || {
                        Box::pin(async move {
                            callback();
                        })
                    }),
                    ShutdownHook::AsyncFactory(callback) => callback,
                });
            }
            // Only one hook is owned by this future, so even immediately ready
            // callbacks consume the configured budget individually.
            let mut active = Box::pin(state.active_hook.run_cleanups());
            let completed = std::future::poll_fn(|task| {
                if deadline.expired(task) || budget.is_exhausted() {
                    return Poll::Ready(false);
                }
                let _ = budget.consume_poll();
                let _ = budget.consume_cost(1);
                if active.as_mut().poll(task).is_ready() {
                    Poll::Ready(true)
                } else if budget.is_exhausted() {
                    Poll::Ready(false)
                } else {
                    Poll::Pending
                }
            })
            .await;
            // An interrupted drain restores the pending future to active_hook.
            // Drop the drain before discarding it, including self-retaining hooks.
            drop(active);
            if !completed {
                state.active_hook.discard_all();
                let hooks = std::mem::take(&mut *state.hooks.lock());
                for hook in hooks.into_iter().rev() {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(hook)));
                }
                if self.config.log_events {
                    cx.trace("Shutdown: cleanup budget expired; remaining hooks released");
                }
                break;
            }
        }
    }

    /// Get the configuration.
    #[must_use]
    pub fn config(&self) -> &GracefulConfig {
        &self.config
    }
}

/// A deadline on the caller's authorized clock. Timer expiry must remain armed
/// during cancellation, unlike a cancellation-aware sleep. Re-registering on
/// each poll also handles changed wakers and timer-wheel horizon clamping.
struct ShutdownDeadline {
    driver: TimerDriverHandle,
    deadline: Time,
    registration: Option<TimerHandle>,
}

impl ShutdownDeadline {
    fn new(driver: TimerDriverHandle, deadline: Time) -> Self {
        Self {
            driver,
            deadline,
            registration: None,
        }
    }

    fn expired(&mut self, task: &Context<'_>) -> bool {
        if let Some(handle) = self.registration.take() {
            let _ = self.driver.cancel(&handle);
        }
        if self.driver.now() >= self.deadline {
            return true;
        }
        self.registration = Some(self.driver.register(self.deadline, task.waker().clone()));
        self.driver.now() >= self.deadline
    }

    /// An idle serving future still needs a wake when its owner's deadline ends.
    fn owner_expired(
        cx: &Cx,
        timer: &mut Option<Self>,
        task: &Context<'_>,
    ) -> Result<bool, SleepError> {
        let Some(at) = cx.budget().deadline else {
            *timer = None;
            return Ok(false);
        };
        if timer.as_ref().is_none_or(|current| current.deadline != at) {
            let driver = cx.timer_driver().ok_or(SleepError::TimerUnavailable)?;
            *timer = Some(Self::new(driver, at));
        }
        Ok(timer.as_mut().is_some_and(|current| current.expired(task)))
    }
}

impl Drop for ShutdownDeadline {
    fn drop(&mut self) {
        if let Some(handle) = self.registration.take() {
            let _ = self.driver.cancel(&handle);
        }
    }
}

/// Wait until the caller is cancelled or its absolute deadline expires.
///
/// Server owners can race startup, listener binding, and admission against this
/// future without introducing a second clock or creating a runtime. A pending
/// operation is woken at the deadline even if it never wakes itself. With no
/// deadline, only cancellation needs to be observed and no timer is required.
/// An already cancelled or expired owner completes immediately.
///
/// # Errors
///
/// A future deadline requires the timer capability on `cx`; otherwise this
/// returns [`SleepError::TimerUnavailable`].
pub async fn wait_for_cancellation_or_deadline(cx: &Cx) -> Result<(), SleepError> {
    let mut cancelled = std::pin::pin!(cx.cancelled());
    let mut deadline = None;
    std::future::poll_fn(|task| {
        if cancelled.as_mut().poll(task).is_ready() || cx.budget().is_past_deadline(cx.now()) {
            return Poll::Ready(Ok(()));
        }
        match ShutdownDeadline::owner_expired(cx, &mut deadline, task) {
            Ok(true) => Poll::Ready(Ok(())),
            Ok(false) => Poll::Pending,
            Err(error) => Poll::Ready(Err(error)),
        }
    })
    .await
}

/// Run teardown with a fresh, bounded allowance on the caller's clock.
///
/// The allowance begins when this future is first polled. Owner cancellation
/// and the owner's serving deadline do not remove the opportunity to release
/// resources. The deadline uses the authorized timer on `cx` and remains armed
/// during cancellation. Returns `Some(output)` on completion and `None` on
/// timeout; zero skips polling the supplied future entirely.
///
/// The supplied future is dropped before returning, including on timeout or a
/// capability error. This lets a cleanup stack restore interrupted work before
/// its final owner discards remaining resources. Dropping this wrapper before
/// completion also drops its inner future; it does not run asynchronous cleanup.
/// Futures and synchronous callbacks must yield cooperatively.
///
/// # Errors
///
/// A nonzero allowance requires a timer capability on `cx`, even for immediately
/// ready work. Missing capability returns [`SleepError::TimerUnavailable`]
/// without polling the supplied future. No fallback clock or runtime is created.
pub async fn run_with_cleanup_timeout<F: Future>(
    cx: &Cx,
    allowance: Duration,
    future: F,
) -> Result<Option<F::Output>, SleepError> {
    let mut future = Box::pin(future);
    if allowance.is_zero() {
        drop(future);
        return Ok(None);
    }
    let Some(driver) = cx.timer_driver() else {
        drop(future);
        return Err(SleepError::TimerUnavailable);
    };
    let at = driver.now() + allowance;
    let mut deadline = ShutdownDeadline::new(driver, at);
    let output = std::future::poll_fn(|task| {
        if deadline.expired(task) {
            Poll::Ready(None)
        } else {
            future.as_mut().poll(task).map(Some)
        }
    })
    .await;
    drop(future);
    Ok(output)
}

/// Outcome of running with graceful shutdown.
#[derive(Debug)]
pub enum ShutdownOutcome<T> {
    /// The future completed normally.
    Completed(T),
    /// Serving work and tracked requests finished within the drain allowance.
    GracefulShutdown,
    /// Explicit force, a second signal, or manual cancellation ended draining.
    ForcedShutdown,
    /// The grace or caller deadline expired before draining completed.
    DeadlineExpired,
}

impl<T> ShutdownOutcome<T> {
    /// Returns `true` if the future completed normally.
    #[must_use]
    pub fn is_completed(&self) -> bool {
        matches!(self, Self::Completed(_))
    }

    /// Returns `true` if shutdown was triggered.
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        matches!(
            self,
            Self::GracefulShutdown | Self::ForcedShutdown | Self::DeadlineExpired
        )
    }

    /// Returns `true` if serving work was terminated explicitly or by a deadline.
    #[must_use]
    pub fn is_forced(&self) -> bool {
        matches!(self, Self::ForcedShutdown | Self::DeadlineExpired)
    }

    /// Extract the completed value, if any.
    #[must_use]
    pub fn into_completed(self) -> Option<T> {
        match self {
            Self::Completed(v) => Some(v),
            _ => None,
        }
    }
}

// ============================================================================
// Request Budget Subdivision
// ============================================================================

/// Calculate subdivided budget for a request during grace period.
///
/// During graceful shutdown, in-flight requests get a proportional share
/// of the remaining grace period.
///
/// # Arguments
///
/// * `cx` - Owning context whose clock defines absolute deadlines
/// * `grace_remaining` - Time remaining in the grace period
/// * `in_flight_count` - Number of in-flight requests
/// * `original_budget` - The request's original budget (if any)
///
/// # Returns
///
/// A budget that is the minimum of:
/// - The remaining grace period divided by in-flight count
/// - The original budget (if provided)
#[must_use]
pub fn subdivide_grace_budget(
    cx: &Cx,
    grace_remaining: Duration,
    in_flight_count: usize,
    original_budget: Option<Budget>,
) -> Budget {
    let count = u32::try_from(in_flight_count.max(1)).unwrap_or(u32::MAX);
    let per_request = grace_remaining / count;
    let grace_budget = cx.budget().tightened_by_timeout(cx.now(), per_request);

    match original_budget {
        Some(original) => original.meet(grace_budget),
        None => grace_budget,
    }
}

// ============================================================================
// Cancel Reason for Shutdown
// ============================================================================

/// Create a cancel reason for server shutdown.
#[must_use]
pub fn shutdown_cancel_reason() -> CancelReason {
    CancelReason::shutdown()
}

/// Create a cancel reason for grace period expiry.
#[must_use]
pub fn grace_expired_cancel_reason() -> CancelReason {
    CancelReason::timeout()
}

// ============================================================================
// Request Context Integration
// ============================================================================

/// Extension trait for checking shutdown status from request context.
pub trait ShutdownAware {
    /// Check if the server is shutting down.
    fn is_shutting_down(&self) -> bool;

    /// Get the current shutdown phase, if available.
    fn shutdown_phase(&self) -> Option<ShutdownPhase>;
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use asupersync::runtime::{Runtime, RuntimeBuilder};
    use asupersync::time::VirtualClock;
    use std::sync::atomic::AtomicUsize;
    use std::task::Wake;

    struct NativeClock {
        clock: Arc<VirtualClock>,
        timers: TimerDriverHandle,
        runtime: Runtime,
    }

    impl NativeClock {
        fn new() -> Self {
            let clock = Arc::new(VirtualClock::starting_at(Time::from_secs(100)));
            let timers = TimerDriverHandle::with_virtual_clock(Arc::clone(&clock));
            let runtime = RuntimeBuilder::current_thread()
                .with_timer_driver(timers.clone())
                .build()
                .expect("native runtime must build");
            Self {
                clock,
                timers,
                runtime,
            }
        }

        fn context(&self, budget: Budget) -> Cx {
            self.runtime.request_cx_with_budget(budget)
        }

        fn advance(&self, duration: Duration) {
            self.clock.advance_to(self.timers.now() + duration);
            let _ = self.timers.process_timers();
        }
    }

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    type Events = Arc<parking_lot::Mutex<Vec<&'static str>>>;

    struct WorkProbe {
        ready: Arc<AtomicBool>,
        completed: bool,
        events: Events,
        dropped: &'static str,
        _guard: Option<InFlightGuard>,
    }

    impl Future for WorkProbe {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<()> {
            assert!(!self.completed, "completed work must never be polled again");
            if self.ready.load(Ordering::SeqCst) {
                self.completed = true;
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    impl Drop for WorkProbe {
        fn drop(&mut self) {
            self.events.lock().push(self.dropped);
        }
    }

    fn work(events: &Events, dropped: &'static str) -> (WorkProbe, Arc<AtomicBool>) {
        let ready = Arc::new(AtomicBool::new(false));
        (
            WorkProbe {
                ready: Arc::clone(&ready),
                completed: false,
                events: Arc::clone(events),
                dropped,
                _guard: None,
            },
            ready,
        )
    }

    #[test]
    fn owner_stop_wakes_pending_startup_on_cancellation_or_deadline() {
        for cancel in [false, true] {
            let clock = NativeClock::new();
            let budget = if cancel {
                Budget::INFINITE
            } else {
                Budget::INFINITE.with_deadline(Time::from_secs(101))
            };
            let cx = clock.context(budget);
            let wake = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wake));
            let mut task = Context::from_waker(&waker);
            let mut stop = Box::pin(wait_for_cancellation_or_deadline(&cx));
            assert!(stop.as_mut().poll(&mut task).is_pending());
            if cancel {
                cx.set_cancel_requested(true);
            } else {
                clock.advance(Duration::from_secs(1));
            }
            assert!(wake.0.load(Ordering::SeqCst) > 0);
            assert!(matches!(stop.as_mut().poll(&mut task), Poll::Ready(Ok(()))));
        }
    }

    #[test]
    fn bounded_cleanup_has_fresh_time_after_owner_expiry_and_cancellation() {
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE.with_deadline(Time::from_secs(99)));
        cx.set_cancel_requested(true);
        let events = Events::default();
        let (pending, _) = work(&events, "pending cleanup dropped");
        let mut cleanup = Box::pin(run_with_cleanup_timeout(
            &cx,
            Duration::from_secs(2),
            pending,
        ));
        // Constructing the future does not consume its teardown allowance.
        clock.advance(Duration::from_secs(10));
        let wake = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wake));
        let mut task = Context::from_waker(&waker);
        assert!(cleanup.as_mut().poll(&mut task).is_pending());
        clock.advance(Duration::from_secs(1));
        assert!(cleanup.as_mut().poll(&mut task).is_pending());
        clock.advance(Duration::from_secs(1));
        assert!(wake.0.load(Ordering::SeqCst) > 0);
        assert!(matches!(
            cleanup.as_mut().poll(&mut task),
            Poll::Ready(Ok(None))
        ));
        // Destruction must happen before the still-retained wrapper is dropped.
        assert_eq!(*events.lock(), vec!["pending cleanup dropped"]);

        let mut completed = Box::pin(run_with_cleanup_timeout(
            &cx,
            Duration::from_secs(2),
            std::future::ready(42),
        ));
        assert!(matches!(
            completed.as_mut().poll(&mut task),
            Poll::Ready(Ok(Some(42)))
        ));
    }

    #[test]
    fn bounded_cleanup_does_not_poll_without_a_budget_or_timer() {
        let cx = Cx::for_testing();
        for allowance in [Duration::ZERO, Duration::from_secs(1)] {
            let events = Events::default();
            let (pending, _) = work(&events, "unpolled cleanup dropped");
            let future = async move {
                let _pending = pending;
                panic!("cleanup must not be polled without an allowance and timer");
            };
            let mut cleanup = Box::pin(run_with_cleanup_timeout(&cx, allowance, future));
            let result = cleanup
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            if allowance.is_zero() {
                assert!(matches!(result, Poll::Ready(Ok(None))));
            } else {
                assert!(matches!(
                    result,
                    Poll::Ready(Err(SleepError::TimerUnavailable))
                ));
            }
            assert_eq!(*events.lock(), vec!["unpolled cleanup dropped"]);
        }
    }

    #[test]
    fn bounded_app_hooks_resume_once_or_release_every_resource_on_expiry() {
        for finish in [false, true] {
            let clock = NativeClock::new();
            let cx = clock.context(Budget::INFINITE);
            let events = Events::default();
            let final_hook = Arc::clone(&events);
            let (pending, ready) = work(&events, "pending hook dropped");
            let starts = Arc::new(AtomicUsize::new(0));
            let started = Arc::clone(&starts);
            let app = crate::App::builder()
                .on_shutdown(move || final_hook.lock().push("last hook ran"))
                .on_shutdown_async(move || {
                    started.fetch_add(1, Ordering::SeqCst);
                    pending
                })
                .build();
            let mut task = Context::from_waker(Waker::noop());
            let mut first = Box::pin(app.run_shutdown_hooks_bounded(&cx, Duration::from_secs(2)));
            assert!(first.as_mut().poll(&mut task).is_pending());
            drop(first);
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            assert_eq!(app.pending_shutdown_hooks(), 2);
            assert!(events.lock().is_empty());

            let mut resumed = Box::pin(app.run_shutdown_hooks_bounded(&cx, Duration::from_secs(2)));
            assert!(resumed.as_mut().poll(&mut task).is_pending());
            if finish {
                ready.store(true, Ordering::SeqCst);
            } else {
                clock.advance(Duration::from_secs(2));
            }
            assert!(matches!(
                resumed.as_mut().poll(&mut task),
                Poll::Ready(Ok(completed)) if completed == finish
            ));
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            assert_eq!(app.pending_shutdown_hooks(), 0);
            if finish {
                assert_eq!(
                    *events.lock(),
                    vec!["pending hook dropped", "last hook ran"]
                );
            } else {
                assert_eq!(*events.lock(), vec!["pending hook dropped"]);
            }
        }
    }

    #[test]
    fn bounded_app_hooks_retain_on_missing_capability_and_skip_zero_allowance() {
        let events = Events::default();
        let (pending, _) = work(&events, "unstarted hook dropped");
        let starts = Arc::new(AtomicUsize::new(0));
        let started = Arc::clone(&starts);
        let app = crate::App::builder()
            .on_shutdown_async(move || {
                started.fetch_add(1, Ordering::SeqCst);
                pending
            })
            .build();
        let cx = Cx::for_testing();
        let mut task = Context::from_waker(Waker::noop());
        let mut missing = Box::pin(app.run_shutdown_hooks_bounded(&cx, Duration::from_secs(1)));
        assert!(matches!(
            missing.as_mut().poll(&mut task),
            Poll::Ready(Err(SleepError::TimerUnavailable))
        ));
        assert_eq!(app.pending_shutdown_hooks(), 1);
        assert!(events.lock().is_empty());
        let mut zero = Box::pin(app.run_shutdown_hooks_bounded(&cx, Duration::ZERO));
        assert!(matches!(
            zero.as_mut().poll(&mut task),
            Poll::Ready(Ok(false))
        ));
        assert_eq!(app.pending_shutdown_hooks(), 0);
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        assert_eq!(*events.lock(), vec!["unstarted hook dropped"]);

        // Completed teardown remains successful even with no timer or time left.
        let mut empty = Box::pin(app.run_shutdown_hooks_bounded(&cx, Duration::ZERO));
        assert!(matches!(
            empty.as_mut().poll(&mut task),
            Poll::Ready(Ok(true))
        ));
    }

    #[test]
    fn shutdown_phase_transitions() {
        assert!(!ShutdownPhase::Running.should_reject_connections());
        assert!(ShutdownPhase::StopAccepting.should_reject_connections());
        assert!(ShutdownPhase::ShutdownFlagged.should_reject_requests());
        assert!(ShutdownPhase::GracePeriod.is_shutting_down());
        assert!(ShutdownPhase::Stopped.is_stopped());
    }

    #[test]
    fn controller_basic() {
        let controller = ShutdownController::new();
        assert_eq!(controller.phase(), ShutdownPhase::Running);
        assert!(!controller.is_shutting_down());

        controller.shutdown();
        assert_eq!(controller.phase(), ShutdownPhase::StopAccepting);
        assert!(controller.is_shutting_down());
    }

    #[test]
    fn controller_double_shutdown_forces() {
        let controller = ShutdownController::new();
        controller.shutdown();
        assert!(!controller.is_forced());

        controller.shutdown();
        assert!(controller.is_forced());
    }

    #[test]
    fn controller_advance_phase() {
        let controller = ShutdownController::new();

        assert!(controller.advance_phase());
        assert_eq!(controller.phase(), ShutdownPhase::StopAccepting);

        assert!(controller.advance_phase());
        assert_eq!(controller.phase(), ShutdownPhase::ShutdownFlagged);

        assert!(controller.advance_phase());
        assert_eq!(controller.phase(), ShutdownPhase::GracePeriod);

        assert!(controller.advance_phase());
        assert_eq!(controller.phase(), ShutdownPhase::Cancelling);

        assert!(controller.advance_phase());
        assert_eq!(controller.phase(), ShutdownPhase::RunningHooks);

        assert!(controller.advance_phase());
        assert_eq!(controller.phase(), ShutdownPhase::Stopped);

        // Can't advance past Stopped
        assert!(!controller.advance_phase());
    }

    #[test]
    fn in_flight_tracking() {
        let controller = ShutdownController::new();
        assert_eq!(controller.in_flight_count(), 0);

        let guard1 = controller.track_request();
        assert_eq!(controller.in_flight_count(), 1);

        let guard2 = controller.track_request();
        assert_eq!(controller.in_flight_count(), 2);

        drop(guard1);
        assert_eq!(controller.in_flight_count(), 1);

        drop(guard2);
        assert_eq!(controller.in_flight_count(), 0);
    }

    #[test]
    fn shutdown_hooks_lifo() {
        let controller = ShutdownController::new();
        let order: Arc<parking_lot::Mutex<Vec<i32>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));

        let order1 = Arc::clone(&order);
        controller.register_hook(move || order1.lock().push(1));

        let order2 = Arc::clone(&order);
        controller.register_hook(move || order2.lock().push(2));

        let order3 = Arc::clone(&order);
        controller.register_hook(move || order3.lock().push(3));

        assert_eq!(controller.hook_count(), 3);

        // Pop and run in LIFO order
        while let Some(hook) = controller.pop_hook() {
            hook.run();
        }

        assert_eq!(*order.lock(), vec![3, 2, 1]);
    }

    #[test]
    fn subdivide_grace_budget_basic() {
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE);
        let grace = Duration::from_secs(30);
        let budget = subdivide_grace_budget(&cx, grace, 3, None);

        assert_eq!(budget.deadline, Some(Time::from_secs(110)));
        assert_eq!(
            subdivide_grace_budget(&cx, grace, 0, None).deadline,
            Some(Time::from_secs(130))
        );
        assert!(
            subdivide_grace_budget(&cx, grace, usize::MAX, None)
                .deadline
                .unwrap()
                >= cx.now()
        );
    }

    #[test]
    fn subdivide_grace_budget_respects_original() {
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE.with_deadline(Time::from_secs(108)));
        let grace = Duration::from_secs(30);
        let original = Budget::new()
            .with_deadline(Time::from_secs(105))
            .with_poll_quota(7);
        let budget = subdivide_grace_budget(&cx, grace, 3, Some(original));

        assert_eq!(budget.deadline, Some(Time::from_secs(105)));
        assert_eq!(budget.poll_quota, 7);
        assert_eq!(
            subdivide_grace_budget(&cx, grace, 3, None).deadline,
            Some(Time::from_secs(108))
        );
    }

    #[test]
    fn receiver_is_shutting_down() {
        let controller = ShutdownController::new();
        let receiver = controller.subscribe();

        assert!(!receiver.is_shutting_down());

        controller.shutdown();
        assert!(receiver.is_shutting_down());
    }

    #[test]
    fn graceful_shutdown_run_completed() {
        let controller = ShutdownController::new();
        controller.register_hook(|| panic!("ordinary completion does not run shutdown hooks"));
        let shutdown = GracefulShutdown::new(controller.subscribe());
        let cx = Cx::for_testing();
        let mut run = Box::pin(shutdown.run(&cx, async { 42i32 }));
        let out = run.as_mut().poll(&mut Context::from_waker(Waker::noop()));
        assert!(matches!(
            out,
            Poll::Ready(Ok(ShutdownOutcome::Completed(42)))
        ));
        assert_eq!(controller.phase(), ShutdownPhase::Running);
        assert_eq!(controller.hook_count(), 1);
    }

    #[test]
    fn graceful_shutdown_run_graceful_shutdown() {
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE);
        let controller = ShutdownController::new();
        controller.shutdown();
        let shutdown = GracefulShutdown::new(controller.subscribe());
        let out = clock
            .runtime
            .block_on(async { shutdown.run(&cx, async { 42i32 }).await });
        assert!(matches!(out, Ok(ShutdownOutcome::GracefulShutdown)));
        assert_eq!(controller.phase(), ShutdownPhase::Stopped);
    }

    #[test]
    fn graceful_shutdown_run_forced_shutdown() {
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE);
        let controller = ShutdownController::new();
        controller.force_shutdown();
        let shutdown = GracefulShutdown::new(controller.subscribe());
        let out = clock
            .runtime
            .block_on(async { shutdown.run(&cx, std::future::pending::<i32>()).await });
        assert!(matches!(out, Ok(ShutdownOutcome::ForcedShutdown)));
        assert_eq!(controller.phase(), ShutdownPhase::Stopped);
    }

    #[test]
    fn shutdown_drains_ready_work_and_independent_guards_before_lifo_hooks() {
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE);
        let controller = ShutdownController::new();
        let events = Events::default();
        let first = Arc::clone(&events);
        controller.register_hook(move || first.lock().push("first hook"));
        let second = Arc::clone(&events);
        controller.register_async_hook(move || async move {
            second.lock().push("second hook");
        });
        let guard = controller.track_request();
        let (mut serving, ready) = work(&events, "work dropped");
        serving._guard = Some(controller.track_request());
        let wake = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wake));
        let mut task = Context::from_waker(&waker);
        let mut run = Box::pin(GracefulShutdown::new(controller.subscribe()).run(&cx, serving));

        assert!(run.as_mut().poll(&mut task).is_pending());
        controller.shutdown();
        assert!(run.as_mut().poll(&mut task).is_pending());
        assert_eq!(controller.phase(), ShutdownPhase::GracePeriod);
        ready.store(true, Ordering::SeqCst);
        assert!(run.as_mut().poll(&mut task).is_pending());
        assert_eq!(controller.in_flight_count(), 1);
        assert_eq!(*events.lock(), vec!["work dropped"]);
        let before_release = wake.0.load(Ordering::SeqCst);
        drop(guard);
        assert!(wake.0.load(Ordering::SeqCst) > before_release);
        assert!(matches!(
            run.as_mut().poll(&mut task),
            Poll::Ready(Ok(ShutdownOutcome::GracefulShutdown))
        ));
        assert_eq!(
            *events.lock(),
            vec!["work dropped", "second hook", "first hook"]
        );
        assert_eq!(controller.phase(), ShutdownPhase::Stopped);
        assert_eq!(controller.hook_count(), 0);

        // Completed output may itself retain a tracked request.
        let controller = ShutdownController::new();
        controller.shutdown();
        let result = std::future::ready(controller.track_request());
        let mut run = Box::pin(GracefulShutdown::new(controller.subscribe()).run(&cx, result));
        assert!(matches!(
            run.as_mut().poll(&mut task),
            Poll::Ready(Ok(ShutdownOutcome::GracefulShutdown))
        ));
        assert_eq!(controller.in_flight_count(), 0);
    }

    #[test]
    fn shutdown_deadline_and_second_signal_drop_work_before_cleanup() {
        for force in [false, true] {
            let clock = NativeClock::new();
            let cx = clock.context(Budget::INFINITE);
            let controller = ShutdownController::new();
            let events = Events::default();
            let hook = Arc::clone(&events);
            controller.register_hook(move || hook.lock().push("hook"));
            let (serving, _) = work(&events, "work dropped");
            let mut run = Box::pin(
                GracefulShutdown::new(controller.subscribe())
                    .grace_period(Duration::from_secs(3))
                    .run(&cx, serving),
            );
            let mut task = Context::from_waker(Waker::noop());
            assert!(run.as_mut().poll(&mut task).is_pending());
            controller.shutdown();
            assert!(run.as_mut().poll(&mut task).is_pending());
            clock.advance(Duration::from_secs(2));
            assert!(run.as_mut().poll(&mut task).is_pending());
            if force {
                controller.shutdown();
            } else {
                clock.advance(Duration::from_secs(1));
            }
            let Poll::Ready(Ok(outcome)) = run.as_mut().poll(&mut task) else {
                panic!("shutdown must finish");
            };
            assert!(outcome.is_forced());
            if force {
                assert!(matches!(outcome, ShutdownOutcome::ForcedShutdown));
            } else {
                assert!(matches!(outcome, ShutdownOutcome::DeadlineExpired));
            }
            assert_eq!(*events.lock(), vec!["work dropped", "hook"]);
            assert_eq!(controller.phase(), ShutdownPhase::Stopped);
            controller.shutdown();
            controller.force_shutdown();
            assert_eq!(controller.phase(), ShutdownPhase::Stopped);
        }
    }

    #[test]
    fn cleanup_timeout_starts_at_teardown_and_discards_pending_resources() {
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE);
        let controller = ShutdownController::new();
        let events = Events::default();
        let (unused, _) = work(&events, "unused hook dropped");
        let unused_starts = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&unused_starts);
        controller.register_async_hook(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            unused
        });
        let (pending, _) = work(&events, "pending hook dropped");
        let starts = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&starts);
        controller.register_async_hook(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            pending
        });
        controller.shutdown();
        let (serving, _) = work(&events, "work dropped");
        let mut run = Box::pin(
            GracefulShutdown::new(controller.subscribe())
                .grace_period(Duration::ZERO)
                .cleanup_timeout(Duration::from_secs(2))
                .run(&cx, serving),
        );
        let mut task = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut task).is_pending());
        assert_eq!(controller.phase(), ShutdownPhase::RunningHooks);
        clock.advance(Duration::from_secs(1));
        assert!(run.as_mut().poll(&mut task).is_pending());
        clock.advance(Duration::from_secs(1));
        assert!(matches!(
            run.as_mut().poll(&mut task),
            Poll::Ready(Ok(ShutdownOutcome::DeadlineExpired))
        ));
        assert_eq!(
            *events.lock(),
            vec![
                "work dropped",
                "pending hook dropped",
                "unused hook dropped"
            ]
        );
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(unused_starts.load(Ordering::SeqCst), 0);
        assert_eq!(controller.hook_count(), 0);
        assert_eq!(controller.phase(), ShutdownPhase::Stopped);
    }

    #[test]
    fn cleanup_budget_limits_ready_hooks_and_honors_absolute_deadlines() {
        for budget in [
            Budget::INFINITE.with_poll_quota(2),
            Budget::INFINITE.with_cost_quota(2),
        ] {
            let clock = NativeClock::new();
            let cx = clock.context(Budget::INFINITE);
            let controller = ShutdownController::new();
            let events = Events::default();
            for name in ["first", "second", "third"] {
                let called = Arc::clone(&events);
                controller.register_hook(move || called.lock().push(name));
            }
            controller.shutdown();
            let mut run = Box::pin(
                GracefulShutdown::new(controller.subscribe())
                    .grace_period(Duration::ZERO)
                    .cleanup_budget(budget)
                    .run(&cx, std::future::pending::<()>()),
            );
            assert!(matches!(
                run.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(Ok(ShutdownOutcome::DeadlineExpired))
            ));
            assert_eq!(*events.lock(), vec!["third", "second"]);
            assert_eq!(controller.hook_count(), 0);
        }
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE);
        let controller = ShutdownController::new();
        controller.shutdown();
        controller.register_hook(|| panic!("expired cleanup budget must not start hooks"));
        let mut run = Box::pin(
            GracefulShutdown::new(controller.subscribe())
                .grace_period(Duration::ZERO)
                .cleanup_budget(Budget::INFINITE.with_deadline(Time::from_secs(99)))
                .run(&cx, std::future::pending::<()>()),
        );
        assert!(matches!(
            run.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(ShutdownOutcome::DeadlineExpired))
        ));
        assert_eq!(controller.hook_count(), 0);
    }

    #[test]
    fn caller_deadline_wakes_shutdown_and_cleanup_survives_cancellation() {
        for explicit_cancel in [false, true] {
            let clock = NativeClock::new();
            let cx = clock.context(Budget::INFINITE.with_deadline(Time::from_secs(101)));
            let controller = ShutdownController::new();
            let events = Events::default();
            let (pending, _) = work(&events, "cleanup dropped");
            controller.register_async_hook(move || pending);
            let wake = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wake));
            let mut task = Context::from_waker(&waker);
            let mut run = Box::pin(
                GracefulShutdown::new(controller.subscribe())
                    .grace_period(Duration::ZERO)
                    .cleanup_timeout(Duration::from_secs(2))
                    .run(&cx, std::future::pending::<()>()),
            );
            assert!(run.as_mut().poll(&mut task).is_pending());
            if explicit_cancel {
                cx.set_cancel_requested(true);
            } else {
                clock.advance(Duration::from_secs(1));
            }
            assert!(wake.0.load(Ordering::SeqCst) > 0);
            assert!(run.as_mut().poll(&mut task).is_pending());
            assert_eq!(controller.phase(), ShutdownPhase::RunningHooks);
            clock.advance(Duration::from_secs(1));
            assert!(run.as_mut().poll(&mut task).is_pending());
            clock.advance(Duration::from_secs(1));
            assert!(matches!(
                run.as_mut().poll(&mut task),
                Poll::Ready(Ok(ShutdownOutcome::DeadlineExpired))
            ));
            assert_eq!(*events.lock(), vec!["cleanup dropped"]);
        }
    }

    #[test]
    fn missing_timer_retains_hooks_for_an_authorized_drain_owner() {
        let controller = ShutdownController::new();
        let events = Events::default();
        let called = Arc::clone(&events);
        controller.register_hook(move || called.lock().push("hook"));
        controller.shutdown();
        let cx = Cx::for_testing();
        let (serving, _) = work(&events, "work dropped");
        let mut run = Box::pin(GracefulShutdown::new(controller.subscribe()).run(&cx, serving));
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(
            run.as_mut().poll(&mut task),
            Poll::Ready(Err(SleepError::TimerUnavailable))
        ));
        assert_eq!(*events.lock(), vec!["work dropped"]);
        assert_eq!(controller.hook_count(), 1);
        assert!(!controller.phase().is_stopped());
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE);
        let mut authorized = Box::pin(
            GracefulShutdown::new(controller.subscribe())
                .grace_period(Duration::ZERO)
                .run(&cx, std::future::pending::<()>()),
        );
        assert!(matches!(
            authorized.as_mut().poll(&mut task),
            Poll::Ready(Ok(ShutdownOutcome::DeadlineExpired))
        ));
        assert_eq!(*events.lock(), vec!["work dropped", "hook"]);
        assert_eq!(controller.phase(), ShutdownPhase::Stopped);
    }

    #[test]
    fn missing_timer_preserves_serving_panics_and_retains_cleanup() {
        struct PanicProbe {
            on_drop: bool,
        }
        impl Future for PanicProbe {
            type Output = ();

            fn poll(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<()> {
                panic!("serving poll failed");
            }
        }
        impl Drop for PanicProbe {
            fn drop(&mut self) {
                if self.on_drop {
                    panic!("serving drop failed");
                }
            }
        }

        for on_drop in [false, true] {
            let controller = ShutdownController::new();
            let events = Events::default();
            let called = Arc::clone(&events);
            controller.register_hook(move || called.lock().push("retained hook"));
            if on_drop {
                // This fails while establishing the grace timer, before the
                // serving future can be polled; releasing it still may panic.
                controller.shutdown();
            }
            let cx = Cx::for_testing();
            let mut run = Box::pin(
                GracefulShutdown::new(controller.subscribe()).run(&cx, PanicProbe { on_drop }),
            );
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run.as_mut().poll(&mut Context::from_waker(Waker::noop()))
            }));
            let payload = result.expect_err("timer errors must not suppress the original panic");
            let expected = if on_drop {
                "serving drop failed"
            } else {
                "serving poll failed"
            };
            assert_eq!(payload.downcast_ref::<&str>(), Some(&expected));
            assert!(events.lock().is_empty());
            assert_eq!(controller.hook_count(), 1);
            assert!(!controller.phase().is_stopped());

            let clock = NativeClock::new();
            let cx = clock.context(Budget::INFINITE);
            let mut authorized = Box::pin(
                GracefulShutdown::new(controller.subscribe())
                    .grace_period(Duration::ZERO)
                    .run(&cx, std::future::pending::<()>()),
            );
            assert!(matches!(
                authorized
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(Ok(ShutdownOutcome::ForcedShutdown))
            ));
            assert_eq!(*events.lock(), vec!["retained hook"]);
            assert_eq!(controller.phase(), ShutdownPhase::Stopped);
        }
    }

    #[test]
    fn explicit_cancelling_phase_ends_grace_without_waiting_for_its_timer() {
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE);
        let controller = ShutdownController::new();
        let events = Events::default();
        let called = Arc::clone(&events);
        controller.register_hook(move || called.lock().push("hook"));
        let (serving, _) = work(&events, "work dropped");
        let mut run = Box::pin(
            GracefulShutdown::new(controller.subscribe())
                .grace_period(Duration::from_secs(30))
                .run(&cx, serving),
        );
        let mut task = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut task).is_pending());
        controller.shutdown();
        assert!(run.as_mut().poll(&mut task).is_pending());
        assert_eq!(controller.phase(), ShutdownPhase::GracePeriod);
        assert!(controller.advance_phase());
        assert_eq!(controller.phase(), ShutdownPhase::Cancelling);
        let Poll::Ready(Ok(outcome)) = run.as_mut().poll(&mut task) else {
            panic!("explicit cancellation must end draining without advancing the clock");
        };
        assert!(matches!(outcome, ShutdownOutcome::ForcedShutdown));
        assert_eq!(*events.lock(), vec!["work dropped", "hook"]);
        assert_eq!(controller.phase(), ShutdownPhase::Stopped);
    }

    #[test]
    fn interrupted_hook_resumes_without_repeating_its_factory() {
        let clock = NativeClock::new();
        let cx = clock.context(Budget::INFINITE);
        let controller = ShutdownController::new();
        let events = Events::default();
        let last = Arc::clone(&events);
        controller.register_hook(move || last.lock().push("last hook"));
        let (pending, ready) = work(&events, "pending hook dropped");
        let starts = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&starts);
        controller.register_async_hook(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            pending
        });
        controller.shutdown();
        let mut task = Context::from_waker(Waker::noop());
        let mut run = Box::pin(
            GracefulShutdown::new(controller.subscribe())
                .grace_period(Duration::ZERO)
                .run(&cx, std::future::pending::<()>()),
        );
        assert!(run.as_mut().poll(&mut task).is_pending());
        drop(run);
        assert_eq!(controller.hook_count(), 2);
        assert!(events.lock().is_empty());
        ready.store(true, Ordering::SeqCst);
        let mut resumed = Box::pin(
            GracefulShutdown::new(controller.subscribe()).run(&cx, async {
                panic!("serving must not restart during retained teardown");
            }),
        );
        assert!(matches!(
            resumed.as_mut().poll(&mut task),
            Poll::Ready(Ok(ShutdownOutcome::DeadlineExpired))
        ));
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(*events.lock(), vec!["pending hook dropped", "last hook"]);
        assert_eq!(controller.phase(), ShutdownPhase::Stopped);
    }

    #[test]
    fn panicking_hooks_are_isolated_and_serving_panics_resume_after_cleanup() {
        struct PanickingFuture {
            poll_panics: bool,
            drop_panics: bool,
        }
        impl Future for PanickingFuture {
            type Output = ();
            fn poll(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<()> {
                assert!(!self.poll_panics, "poll failure");
                Poll::Ready(())
            }
        }
        impl Drop for PanickingFuture {
            fn drop(&mut self) {
                assert!(!self.drop_panics, "drop failure");
            }
        }
        for serving_panics in [false, true] {
            for drop_panics in [false, true] {
                let clock = NativeClock::new();
                let cx = clock.context(Budget::INFINITE);
                let controller = ShutdownController::new();
                let events = Events::default();
                let done = Arc::clone(&events);
                controller.register_hook(move || done.lock().push("final hook"));
                controller.register_async_hook(|| PanickingFuture {
                    poll_panics: false,
                    drop_panics: true,
                });
                controller.register_async_hook(|| PanickingFuture {
                    poll_panics: true,
                    drop_panics: false,
                });
                controller.register_async_hook(|| -> std::future::Ready<()> {
                    panic!("factory failure");
                });
                if !serving_panics {
                    controller.shutdown();
                }
                let mut run = Box::pin(GracefulShutdown::new(controller.subscribe()).run(
                    &cx,
                    PanickingFuture {
                        poll_panics: serving_panics && !drop_panics,
                        drop_panics: serving_panics && drop_panics,
                    },
                ));
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run.as_mut().poll(&mut Context::from_waker(Waker::noop()))
                }));
                assert_eq!(result.is_err(), serving_panics);
                if let Ok(outcome) = result {
                    assert!(matches!(
                        outcome,
                        Poll::Ready(Ok(ShutdownOutcome::GracefulShutdown))
                    ));
                }
                assert_eq!(*events.lock(), vec!["final hook"]);
                assert_eq!(controller.phase(), ShutdownPhase::Stopped);
                assert_eq!(controller.hook_count(), 0);
            }
        }
    }

    #[test]
    fn manual_phase_changes_wake_waiters_without_regressing_final_state() {
        let controller = ShutdownController::new();
        let receiver = controller.subscribe();
        let wake = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wake));
        let mut task = Context::from_waker(&waker);
        let mut waiting = Box::pin(receiver.wait());
        assert!(waiting.as_mut().poll(&mut task).is_pending());
        assert!(controller.advance_phase());
        assert!(wake.0.load(Ordering::SeqCst) > 0);
        assert!(waiting.as_mut().poll(&mut task).is_ready());
        controller.state.advance_to(ShutdownPhase::RunningHooks);
        controller.force_shutdown();
        assert_eq!(controller.phase(), ShutdownPhase::RunningHooks);
        controller.state.advance_to(ShutdownPhase::Stopped);
        controller.shutdown();
        controller.force_shutdown();
        assert_eq!(controller.phase(), ShutdownPhase::Stopped);
    }

    #[test]
    fn shutdown_outcome_accessors() {
        let completed: ShutdownOutcome<i32> = ShutdownOutcome::Completed(42);
        assert!(completed.is_completed());
        assert!(!completed.is_shutdown());
        assert_eq!(completed.into_completed(), Some(42));

        let graceful: ShutdownOutcome<i32> = ShutdownOutcome::GracefulShutdown;
        assert!(!graceful.is_completed());
        assert!(graceful.is_shutdown());
        assert!(!graceful.is_forced());

        let forced: ShutdownOutcome<i32> = ShutdownOutcome::ForcedShutdown;
        assert!(forced.is_shutdown());
        assert!(forced.is_forced());

        let expired: ShutdownOutcome<i32> = ShutdownOutcome::DeadlineExpired;
        assert!(expired.is_shutdown());
        assert!(expired.is_forced());
        assert!(!expired.is_completed());
        assert!(expired.into_completed().is_none());
    }

    #[test]
    fn cancel_reasons() {
        let shutdown = shutdown_cancel_reason();
        assert!(shutdown.is_shutdown());

        let grace = grace_expired_cancel_reason();
        assert!(!grace.is_shutdown());
    }
}
