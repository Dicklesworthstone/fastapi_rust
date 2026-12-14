# Deployment

> **Status (as of 2026-02-10)**: `fastapi_rust` includes an HTTP/1.1 TCP server built on **asupersync** (`fastapi_http::TcpServer` and `fastapi_rust::serve`). This chapter covers practical deployment guidance and the remaining hardening work.

## Current State

fastapi_rust provides:

- An application runtime (`App`) with routing, middleware, extraction, DI, and error formatting
- An HTTP/1.1 parser + TCP server (`serve(app, addr)`)

The server surface is usable, but production hardening (resource limits, metrics, signal integration, load/perf characterization) is ongoing.

## Production Checklist

### Security

- [ ] Enable HTTPS (via reverse proxy or when server is ready)
- [ ] Configure security headers
- [ ] Set specific CORS origins
- [ ] Use environment variables for secrets

### Configuration

```rust
// Production configuration
let config = AppConfig::new()
    .name("Production API")
    .debug(false)  // Disable debug in production
    .max_body_size(1024 * 1024)  // 1 MB limit
    .request_timeout_ms(30_000);
```

### Error Handling

```rust
// Don't expose internal errors
let app = App::builder()
    .exception_handler::<std::io::Error>(|_err| {
        // Log error internally
        // eprintln!("IO error: {:?}", err);

        // Return generic response
        Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
            .body("Internal error".into())
    })
    .build();
```

## Graceful application shutdown

Supply the application's shutdown future when starting the server. A supervisor
can use its existing signal listener or an asupersync shutdown receiver.

```rust
use asupersync::signal::ShutdownReceiver;
use fastapi_core::App;
use fastapi_http::{AppServeExt, ServeError, ServerConfig};
use std::time::Duration;

async fn run(app: App, mut shutdown: ShutdownReceiver) -> Result<(), ServeError> {
    let config = ServerConfig::new("0.0.0.0:8080")
        .with_drain_timeout(Duration::from_secs(10))
        .with_shutdown_timeout(Duration::from_secs(5));
    app.serve_with_shutdown(config, async {
        shutdown.wait().await;
    })
    .await
}
```

When the signal arrives, the server stops accepting connections. Active requests
have the configured grace period to finish, followed by a separate cleanup
budget for interrupted requests. The serving future joins the connection tasks
before running application shutdown hooks. The hooks receive their own
`shutdown_timeout`, which defaults to five seconds and starts after the
connections finish. This allowance remains available when the caller's context
has been cancelled or its serving deadline has expired.

An explicit signal, caller cancellation, or caller deadline can also interrupt
startup or listener binding. Pending startup work is dropped before registered
shutdown hooks run. Await the serving future through teardown so these hooks
have a chance to release resources.

Hooks run in reverse registration order. If their allowance expires, unfinished
hooks and unstarted callbacks are released and serving returns
`ServeError::ShutdownTimeout`. An earlier startup, bind, or server error remains
the returned error even if cleanup also times out. Zero skips hook execution and
releases their captured resources. Asynchronous hooks must yield; a synchronous
callback that blocks its thread cannot be preempted by an async deadline.

For application owners that do not use `AppServeExt`,
`app.run_shutdown_hooks_bounded(&cx, allowance)` provides the same independent
deadline. Dropping that drain before it completes retains the pending hook on
the app so another owner can resume it without repeating completed work. Actual
timeout discards the remaining hooks. A missing timer returns an error and
retains hooks; a final owner unable to resume can explicitly call
`app.discard_shutdown_hooks()`.

For a listener obtained from a supervisor or bound to an ephemeral port, pass
it to `app.serve_on_with_shutdown(listener, config, shutdown)`. The listener
supplies the address and the configuration controls the connection limits and
timeouts.

## Health and readiness probes

Use separate liveness and readiness endpoints. Liveness confirms that the
application can answer a request. Readiness evaluates the dependencies and
application state that you register:

```rust
use fastapi_rust::prelude::*;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

let initialized = Arc::new(AtomicBool::new(false));
let initialization_check = Arc::clone(&initialized);
let mut checks = HealthCheckRegistry::new()
    .check_timeout(Duration::from_millis(250));
checks.add("initialization", true, move || {
    let ready = initialization_check.load(Ordering::Acquire);
    async move {
        if ready { Ok(()) } else { Err("initialization incomplete".into()) }
    }
});

let startup_state = Arc::clone(&initialized);
let app = App::builder()
    .on_startup(move || {
        // Initialize application resources before publishing readiness.
        startup_state.store(true, Ordering::Release);
        Ok(())
    })
    .get("/healthz", liveness_handler())
    .get("/ready", readiness_handler(Arc::new(checks)))
    .build();
```

Each check returns `Ok(())` or an error string. A critical failure produces
`503` with status `unhealthy`. A noncritical failure produces `200` with status
`degraded` when every critical check succeeds. A complete successful run is
`200` with status `healthy`. Reports include named results, critical flags,
elapsed milliseconds and supplied error messages. Probe responses disable
caching, and each request reruns its checks so recovery becomes visible.

`basic_health_handler()` and `liveness_handler()` return the small
`{"status":"healthy"}` response without running dependency checks.
`detailed_health_handler()` and `readiness_handler()` run the supplied registry.
Readiness reflects the registered checks; add initialization or admission state
as above when that state determines whether your application can accept work.

Checks run in registration order and have a one-second limit each by default.
`check_timeout` changes that limit; zero disables the per-check timer. An earlier
HTTP request deadline or runtime budget still applies, and request cancellation
always stops the probe. A check timeout counts as a dependency failure, allowing
later checks to run. Request cancellation or deadline expiry drops the active
check and stops the remaining checks with a typed `HealthCheckError`; it never
returns a partial healthy report. Checks must cooperate with async scheduling,
as a timeout cannot preempt synchronous blocking code.

Use `add_with_context(name, critical, |ctx| async move { ... })` for dependency
I/O that needs the owning request's `Cx`. Pass `ctx.cx()` to the dependency
operation. No extra runtime or detached task is created. Pending bounded checks
need an authorized timer in that context; a missing timer returns a `503` error.
Immediately ready checks also work in timerless contexts such as `TestClient`.

For typed route handlers, return `HealthReport` directly to preserve its
computed `200` or `503` status. Its JSON schema is available to OpenAPI; declare
the unhealthy response alongside the inferred successful report:

```rust
use fastapi_rust::prelude::*;
use std::sync::Arc;

#[get("/ready", response(503, HealthReport))]
async fn ready(
    ctx: &RequestContext,
    State(checks): State<Arc<HealthCheckRegistry>>,
) -> Result<HealthReport, HealthCheckError> {
    checks.check_all(ctx).await
}

let app = App::builder()
    .state(Arc::new(HealthCheckRegistry::new()))
    .route_entry(ready_route())
    .build();
```

## Build Optimization

### Release Build

```bash
cargo build --release
```

### Profile Settings

In `Cargo.toml`:

```toml
[profile.release]
lto = true
codegen-units = 1
panic = 'abort'
```

## Monitoring

### Request IDs

Always include request IDs for tracing:

```rust
let app = App::builder()
    .middleware(RequestIdMiddleware::new())
    .build();
```

### Logging

Log requests and errors:

```rust
impl Middleware for LoggingMiddleware {
    fn before(&self, ctx: &RequestContext, req: &mut Request) -> ... {
        println!("[{}] {} {}", ctx.request_id(), req.method(), req.path());
        ControlFlow::Continue
    }

    fn after(&self, ctx: &RequestContext, _req: &Request, response: Response) -> ... {
        println!("[{}] {}", ctx.request_id(), response.status());
        response
    }
}
```

## Roadmap Items (Hardening)

- Structured metrics export (Prometheus/OpenTelemetry style)
- Signal-driven graceful shutdown wiring (SIGTERM/SIGINT)
- Load testing, p95 latency characterization, and perf tuning
- More complete observability integration (spans/log sinks)

## Reverse Proxy Setup

If you deploy behind a reverse proxy (recommended), configure standard forwarded headers and TLS termination there:

### nginx Example

```nginx
server {
    listen 80;
    server_name api.example.com;

    location / {
        # When server is ready, proxy to fastapi_rust
        proxy_pass http://127.0.0.1:8000;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
    }
}
```

## Container Deployment

### Dockerfile

```dockerfile
FROM rust:1.85 as builder
WORKDIR /app
COPY . .
RUN cargo build --release

FROM debian:bookworm-slim
COPY --from=builder /app/target/release/my-api /usr/local/bin/
CMD ["my-api"]
```

## Next Steps

- [Configuration](configuration.md) - Production settings
- [Security](security.md) - Secure your deployment
