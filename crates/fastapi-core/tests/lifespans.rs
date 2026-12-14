//! Paired application resources and one shared startup outcome through public APIs.

use fastapi_core::{
    APIRouter, App, CleanupFn, ShutdownController, StartupHookError, StartupOutcome,
};
use std::future::{Future, Ready, ready};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

type Events = Arc<Mutex<Vec<&'static str>>>;

fn record(events: &Events, event: &'static str) {
    events.lock().unwrap().push(event);
}

fn cleanup(events: Events, event: &'static str) -> CleanupFn {
    Box::new(move || Box::pin(async move { record(&events, event) }))
}

fn acquire(
    events: Events,
    start: &'static str,
    stop: &'static str,
) -> impl FnOnce() -> Ready<Result<CleanupFn, StartupHookError>> + Send {
    move || {
        record(&events, start);
        ready(Ok(cleanup(events, stop)))
    }
}

struct RecordDrop(Events, &'static str);

impl Drop for RecordDrop {
    fn drop(&mut self) {
        record(&self.0, self.1);
    }
}

#[derive(Default)]
struct WakeCount(AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn lifespans_keep_reserved_order_through_nested_routers_and_controller_transfer() {
    for transfer in [false, true] {
        let events = Events::default();
        let legacy = Arc::clone(&events);
        let inner =
            APIRouter::new().lifespan(acquire(Arc::clone(&events), "inner", "inner closed"));
        let outer = APIRouter::new()
            .lifespan(acquire(Arc::clone(&events), "outer", "outer closed"))
            .include_router(inner);
        let app = App::builder()
            .lifespan(acquire(Arc::clone(&events), "app", "app closed"))
            .on_shutdown(move || record(&legacy, "ordinary shutdown"))
            .include_router(outer)
            .lifespan(acquire(Arc::clone(&events), "last", "last closed"))
            .build();
        assert_eq!(app.pending_startup_hooks(), 4);
        assert_eq!(app.pending_shutdown_hooks(), 5);
        let controller = ShutdownController::new();
        if transfer {
            app.transfer_shutdown_hooks(&controller);
        }
        assert!(futures_executor::block_on(app.run_startup_hooks()).can_proceed());
        assert!(futures_executor::block_on(app.run_startup_hooks()).can_proceed());
        assert_eq!(*events.lock().unwrap(), ["app", "outer", "inner", "last"]);
        if transfer {
            while let Some(hook) = controller.pop_hook() {
                if let Some(future) = hook.run() {
                    futures_executor::block_on(future);
                }
            }
        } else {
            futures_executor::block_on(app.run_shutdown_hooks());
        }
        futures_executor::block_on(app.run_shutdown_hooks());
        assert_eq!(
            *events.lock().unwrap(),
            [
                "app",
                "outer",
                "inner",
                "last",
                "last closed",
                "inner closed",
                "outer closed",
                "ordinary shutdown",
                "app closed"
            ]
        );
    }
}

#[test]
fn failed_acquisitions_keep_original_errors_and_only_successful_cleanup() {
    let events = Events::default();
    let failed = Arc::clone(&events);
    let app = App::builder()
        .lifespan(acquire(Arc::clone(&events), "acquired", "released"))
        .lifespan(move || async move {
            record(&failed, "failed");
            Err(StartupHookError::new("pool unavailable").with_hook_name("database"))
        })
        .lifespan(|| async { panic!("skipped lifespan must never acquire") })
        .build();
    for _ in 0..2 {
        let error = futures_executor::block_on(app.run_startup_hooks())
            .into_error()
            .unwrap();
        assert_eq!(error.message, "pool unavailable");
        assert_eq!(error.hook_name.as_deref(), Some("database"));
        assert!(error.abort);
    }
    futures_executor::block_on(app.run_shutdown_hooks());
    assert_eq!(*events.lock().unwrap(), ["acquired", "failed", "released"]);
}

#[test]
fn concurrent_starters_share_one_execution_and_preserve_warning_count() {
    let can_finish = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&polls);
    let finish = Arc::clone(&can_finish);
    let app = App::builder()
        .on_startup_async(move || {
            std::future::poll_fn(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                if finish.load(Ordering::SeqCst) {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
        })
        .lifespan(|| async { Err(StartupHookError::non_fatal("optional cache unavailable")) })
        .build();
    let mut owner = Box::pin(app.run_startup_hooks());
    let mut waiter = Box::pin(app.run_startup_hooks());
    let mut abandoned_waiter = Box::pin(app.run_startup_hooks());
    let wake_count = Arc::new(WakeCount::default());
    let waker = Waker::from(Arc::clone(&wake_count));
    let mut task = Context::from_waker(&waker);
    assert!(owner.as_mut().poll(&mut task).is_pending());
    assert!(waiter.as_mut().poll(&mut task).is_pending());
    assert!(abandoned_waiter.as_mut().poll(&mut task).is_pending());
    drop(abandoned_waiter);
    assert_eq!(polls.load(Ordering::SeqCst), 1);
    can_finish.store(true, Ordering::SeqCst);
    assert!(matches!(
        owner.as_mut().poll(&mut task),
        Poll::Ready(StartupOutcome::PartialSuccess { warnings: 1 })
    ));
    assert!(wake_count.0.load(Ordering::SeqCst) >= 2);
    assert!(matches!(
        waiter.as_mut().poll(&mut task),
        Poll::Ready(StartupOutcome::PartialSuccess { warnings: 1 })
    ));
    assert!(matches!(
        futures_executor::block_on(app.run_startup_hooks()),
        StartupOutcome::PartialSuccess { warnings: 1 }
    ));
    assert_eq!(polls.load(Ordering::SeqCst), 2);
    futures_executor::block_on(app.run_shutdown_hooks());
}

#[test]
fn cancelling_startup_owner_wakes_waiters_and_keeps_acquired_cleanup() {
    let events = Events::default();
    let pending = Arc::clone(&events);
    let app = App::builder()
        .lifespan(acquire(Arc::clone(&events), "acquired", "released"))
        .lifespan(move || async move {
            let _resource = RecordDrop(Arc::clone(&pending), "pending dropped");
            record(&pending, "pending");
            std::future::pending::<Result<CleanupFn, StartupHookError>>().await
        })
        .lifespan(|| async { panic!("cancelled startup must not start later acquisitions") })
        .build();
    let mut owner = Box::pin(app.run_startup_hooks());
    let mut waiter = Box::pin(app.run_startup_hooks());
    let wake_count = Arc::new(WakeCount::default());
    let waker = Waker::from(Arc::clone(&wake_count));
    let mut task = Context::from_waker(&waker);
    assert!(owner.as_mut().poll(&mut task).is_pending());
    assert!(waiter.as_mut().poll(&mut task).is_pending());
    drop(owner);
    assert_eq!(
        *events.lock().unwrap(),
        ["acquired", "pending", "pending dropped"]
    );
    assert!(wake_count.0.load(Ordering::SeqCst) > 0);
    assert!(matches!(
        waiter.as_mut().poll(&mut task),
        Poll::Ready(StartupOutcome::Aborted(_))
    ));
    assert!(
        futures_executor::block_on(app.run_startup_hooks())
            .into_error()
            .unwrap()
            .message
            .contains("interrupted")
    );
    futures_executor::block_on(app.run_shutdown_hooks());
    assert_eq!(
        *events.lock().unwrap(),
        ["acquired", "pending", "pending dropped", "released"]
    );
}

#[test]
fn shutdown_cancels_pending_startup_without_repolling_its_owner() {
    for transfer in [false, true] {
        let events = Events::default();
        let pending = Arc::clone(&events);
        let app = App::builder()
            .lifespan(acquire(Arc::clone(&events), "acquired", "released"))
            .on_startup_async(move || async move {
                let _resource = RecordDrop(pending, "pending dropped");
                std::future::pending::<Result<(), StartupHookError>>().await
            })
            .build();
        let mut owner = Box::pin(app.run_startup_hooks());
        let mut task = Context::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut task).is_pending());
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
        assert_eq!(
            *events.lock().unwrap(),
            ["acquired", "pending dropped", "released"]
        );
        assert!(matches!(
            owner.as_mut().poll(&mut task),
            Poll::Ready(StartupOutcome::Aborted(_))
        ));
    }
}

#[test]
fn shutdown_before_startup_and_controller_discard_never_start_new_acquisitions() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let app = App::builder()
        .lifespan(move || async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok(cleanup(Events::default(), "unexpected"))
        })
        .build();
    futures_executor::block_on(app.run_shutdown_hooks());
    assert!(!futures_executor::block_on(app.run_startup_hooks()).can_proceed());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let events = Events::default();
    let pending = Arc::clone(&events);
    let app = App::builder()
        .on_startup_async(move || async move {
            let _resource = RecordDrop(pending, "pending dropped");
            std::future::pending::<Result<(), StartupHookError>>().await
        })
        .build();
    let mut owner = Box::pin(app.run_startup_hooks());
    let mut task = Context::from_waker(Waker::noop());
    assert!(owner.as_mut().poll(&mut task).is_pending());
    let controller = ShutdownController::new();
    app.transfer_shutdown_hooks(&controller);
    assert_eq!(
        controller.hook_count(),
        1,
        "startup alone still needs a final owner"
    );
    drop(controller.pop_hook());
    assert_eq!(*events.lock().unwrap(), ["pending dropped"]);
    assert!(matches!(
        owner.as_mut().poll(&mut task),
        Poll::Ready(StartupOutcome::Aborted(_))
    ));
}

#[test]
fn returned_cleanup_survives_an_acquisition_future_destructor_panic() {
    struct AcquireThenPanic(Events);
    impl Future for AcquireThenPanic {
        type Output = Result<CleanupFn, StartupHookError>;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Ready(Ok(cleanup(Arc::clone(&self.0), "released")))
        }
    }
    impl Drop for AcquireThenPanic {
        fn drop(&mut self) {
            record(&self.0, "acquisition dropped");
            panic!("acquisition future destructor");
        }
    }
    let events = Events::default();
    let acquired = Arc::clone(&events);
    let app = App::builder()
        .lifespan(move || AcquireThenPanic(acquired))
        .build();
    let error = futures_executor::block_on(app.run_startup_hooks())
        .into_error()
        .unwrap();
    assert!(error.message.contains("destruction"));
    futures_executor::block_on(app.run_shutdown_hooks());
    assert_eq!(*events.lock().unwrap(), ["acquisition dropped", "released"]);
}

#[test]
fn a_late_acquisition_cannot_publish_success_after_bounded_teardown() {
    let events = Events::default();
    let acquired = Arc::clone(&events);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let app = Arc::new(
        App::builder()
            .lifespan(move || {
                record(&acquired, "acquiring");
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                ready(Ok(cleanup(acquired, "released")))
            })
            .build(),
    );
    let owner = Arc::clone(&app);
    let thread = std::thread::spawn(move || futures_executor::block_on(owner.run_startup_hooks()));
    started_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let completed = futures_executor::block_on(
        app.run_shutdown_hooks_bounded(&asupersync::Cx::for_testing(), std::time::Duration::ZERO),
    )
    .unwrap();
    assert!(!completed);
    release_tx.send(()).unwrap();
    assert!(!thread.join().unwrap().can_proceed());
    assert!(!futures_executor::block_on(app.run_startup_hooks()).can_proceed());
    assert_eq!(*events.lock().unwrap(), ["acquiring", "released"]);
}

#[test]
fn interrupted_lifespan_teardown_resumes_after_failed_startup() {
    let events = Events::default();
    let can_finish = Arc::new(AtomicBool::new(false));
    let factories = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::clone(&events);
    let ready = Arc::clone(&can_finish);
    let called = Arc::clone(&factories);
    let app = App::builder()
        .lifespan(move || async move {
            record(&recorded, "acquired");
            let cleanup: CleanupFn = Box::new(move || {
                called.fetch_add(1, Ordering::SeqCst);
                let mut started = false;
                Box::pin(std::future::poll_fn(move |_| {
                    if !started {
                        record(&recorded, "closing");
                        started = true;
                    }
                    if ready.load(Ordering::SeqCst) {
                        record(&recorded, "closed");
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }))
            });
            Ok(cleanup)
        })
        .on_startup(|| Err(StartupHookError::new("later failure")))
        .build();
    assert!(!futures_executor::block_on(app.run_startup_hooks()).can_proceed());
    let mut shutdown = Box::pin(app.run_shutdown_hooks());
    assert!(
        shutdown
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(shutdown);
    can_finish.store(true, Ordering::SeqCst);
    futures_executor::block_on(app.run_shutdown_hooks());
    futures_executor::block_on(app.run_shutdown_hooks());
    assert_eq!(factories.load(Ordering::SeqCst), 1);
    assert_eq!(*events.lock().unwrap(), ["acquired", "closing", "closed"]);
}

#[test]
fn startup_waker_code_runs_outside_the_state_lock_and_cannot_skip_siblings() {
    struct ReentrantDrop(Arc<App>, Arc<AtomicUsize>);
    impl Wake for ReentrantDrop {
        fn wake(self: Arc<Self>) {}
    }
    impl Drop for ReentrantDrop {
        fn drop(&mut self) {
            assert_eq!(self.0.pending_startup_hooks(), 0);
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }
    struct PanicWake;
    impl Wake for PanicWake {
        fn wake(self: Arc<Self>) {
            panic!("one scheduler notification panics");
        }
    }
    let can_finish = Arc::new(AtomicBool::new(false));
    let ready = Arc::clone(&can_finish);
    let app = Arc::new(
        App::builder()
            .on_startup_async(move || {
                std::future::poll_fn(move |_| {
                    if ready.load(Ordering::SeqCst) {
                        Poll::Ready(Ok(()))
                    } else {
                        Poll::Pending
                    }
                })
            })
            .build(),
    );
    let mut owner = Box::pin(app.run_startup_hooks());
    let drops = Arc::new(AtomicUsize::new(0));
    {
        let waker = Waker::from(Arc::new(ReentrantDrop(
            Arc::clone(&app),
            Arc::clone(&drops),
        )));
        assert!(
            owner
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
    }
    let panic_waker = Waker::from(Arc::new(PanicWake));
    assert!(
        owner
            .as_mut()
            .poll(&mut Context::from_waker(&panic_waker))
            .is_pending()
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut waiter = Box::pin(app.run_startup_hooks());
    assert!(
        waiter
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    can_finish.store(true, Ordering::SeqCst);
    assert!(
        owner
            .as_mut()
            .poll(&mut Context::from_waker(&panic_waker))
            .is_ready()
    );
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    assert!(
        waiter
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_ready()
    );
}

#[test]
fn missing_cleanup_timer_stops_startup_without_running_teardown() {
    let events = Events::default();
    let pending = Arc::clone(&events);
    let stopped = Arc::clone(&events);
    let app = App::builder()
        .on_startup_async(move || async move {
            let _resource = RecordDrop(pending, "startup dropped");
            std::future::pending::<Result<(), StartupHookError>>().await
        })
        .on_shutdown(move || record(&stopped, "shutdown"))
        .build();
    let mut startup = Box::pin(app.run_startup_hooks());
    assert!(
        startup
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(matches!(
        futures_executor::block_on(app.run_shutdown_hooks_bounded(
            &asupersync::Cx::for_testing(),
            std::time::Duration::from_secs(1),
        )),
        Err(asupersync::time::SleepError::TimerUnavailable)
    ));
    assert_eq!(*events.lock().unwrap(), ["startup dropped"]);
    assert!(!futures_executor::block_on(app.run_startup_hooks()).can_proceed());
    futures_executor::block_on(app.run_shutdown_hooks());
    assert_eq!(*events.lock().unwrap(), ["startup dropped", "shutdown"]);
}

#[test]
fn startup_destruction_consumes_the_same_native_cleanup_allowance() {
    use asupersync::runtime::RuntimeBuilder;
    use asupersync::time::{TimerDriverHandle, VirtualClock};
    use asupersync::{Budget, Time};

    struct AdvanceOnDrop(Arc<VirtualClock>, TimerDriverHandle, Events);
    impl Drop for AdvanceOnDrop {
        fn drop(&mut self) {
            self.0
                .advance_to(self.1.now() + std::time::Duration::from_secs(1));
            let _ = self.1.process_timers();
            record(&self.2, "startup dropped");
        }
    }
    let clock = Arc::new(VirtualClock::starting_at(Time::from_secs(100)));
    let timers = TimerDriverHandle::with_virtual_clock(Arc::clone(&clock));
    let runtime = RuntimeBuilder::current_thread()
        .with_timer_driver(timers.clone())
        .build()
        .unwrap();
    let cx = runtime.request_cx_with_budget(Budget::INFINITE);
    let events = Events::default();
    let release = AdvanceOnDrop(Arc::clone(&clock), timers.clone(), Arc::clone(&events));
    let stopped = Arc::clone(&events);
    let app = App::builder()
        .on_startup_async(move || async move {
            let _resource = release;
            std::future::pending::<Result<(), StartupHookError>>().await
        })
        .on_shutdown_async(move || async move {
            record(&stopped, "shutdown started");
            let _resource = RecordDrop(stopped, "shutdown dropped");
            std::future::pending::<()>().await;
        })
        .build();
    let mut startup = Box::pin(app.run_startup_hooks());
    let mut task = Context::from_waker(Waker::noop());
    assert!(startup.as_mut().poll(&mut task).is_pending());
    let mut shutdown =
        Box::pin(app.run_shutdown_hooks_bounded(&cx, std::time::Duration::from_secs(2)));
    assert!(shutdown.as_mut().poll(&mut task).is_pending());
    assert_eq!(timers.now(), Time::from_secs(101));
    clock.advance_to(Time::from_secs(102));
    let _ = timers.process_timers();
    assert!(matches!(
        shutdown.as_mut().poll(&mut task),
        Poll::Ready(Ok(false))
    ));
    assert_eq!(
        *events.lock().unwrap(),
        ["startup dropped", "shutdown started", "shutdown dropped"]
    );
}
