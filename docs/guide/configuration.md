# Configuration

Configure your fastapi_rust application using `AppConfig`.

## AppConfig

```rust
use fastapi::core::{App, AppConfig};

let config = AppConfig::new()
    .name("My API")
    .version("1.0.0")
    .debug(true)
    .max_body_size(10 * 1024 * 1024)  // 10 MB
    .request_timeout_ms(30_000);       // 30 seconds

let app = App::builder()
    .config(config)
    .get("/", handler)
    .build();
```

## Configuration Options

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `name` | String | "fastapi" | Application name |
| `version` | String | "0.1.0" | API version |
| `debug` | bool | false | Enable debug mode |
| `max_body_size` | usize | 1MB | Maximum request body size |
| `request_timeout_ms` | u64 | 30000 | Request timeout in milliseconds |

## Accessing Configuration

Access configuration from the App:

```rust
let app = App::builder()
    .config(AppConfig::new().name("My API"))
    .build();

println!("App: {}", app.config().name);
println!("Version: {}", app.config().version);
println!("Debug: {}", app.config().debug);
```

## Environment-Based Configuration

Load configuration from environment:

```rust
use std::env;

fn load_config() -> AppConfig {
    let debug = env::var("DEBUG")
        .map(|v| v == "true")
        .unwrap_or(false);

    let max_body = env::var("MAX_BODY_SIZE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1024 * 1024);

    AppConfig::new()
        .name(env::var("APP_NAME").unwrap_or_else(|_| "API".into()))
        .debug(debug)
        .max_body_size(max_body)
}

let app = App::builder()
    .config(load_config())
    .build();
```

## Application State

Add typed state to your application:

```rust
struct DatabasePool {
    connection_string: String,
}

struct Config {
    api_key: String,
}

let app = App::builder()
    .state(DatabasePool {
        connection_string: "postgres://localhost/db".into()
    })
    .state(Config {
        api_key: "secret".into()
    })
    .get("/", handler)
    .build();

// Access state later
let pool = app.get_state::<DatabasePool>();
let config = app.get_state::<Config>();
```

## Startup and Shutdown Hooks

Run code at application lifecycle events:

```rust
let app = App::builder()
    .on_startup(|| {
        println!("Application starting...");
        // Initialize resources
        Ok(())
    })
    .on_shutdown(|| {
        println!("Application stopping...");
        // Cleanup resources
    })
    .build();
```

Async hooks:

```rust
let app = App::builder()
    .on_startup_async(|| async {
        // Async initialization
        Ok(())
    })
    .build();
```

### Paired lifespan resources

Use `lifespan` when successful startup acquires a resource that needs asynchronous
teardown. The acquisition returns its owned `CleanupFn`; the framework arms that
cleanup only after acquisition succeeds. If a later startup hook fails, shutdown
can release resources already acquired without invoking cleanup for resources
that were never initialized.

For an application-provided `connect_pool` function returning
`Result<Pool, StartupHookError>`, the registration looks like this:

```rust
use fastapi_rust::{App, CleanupFn, StartupHookError};

let app = App::builder()
    .lifespan(|| async {
        let pool = connect_pool().await?;
        let cleanup: CleanupFn = Box::new(move || {
            Box::pin(async move {
                pool.close().await;
            })
        });
        Ok(cleanup)
    })
    .build();
```

`APIRouter::lifespan` uses the same contract. Included routers contribute their
acquisitions at the inclusion point. Startup runs in registration order, while
armed lifespan cleanups and ordinary shutdown hooks run together in reverse
registration order. The cleanup future owns its captured resources and uses the
same bounded, resumable shutdown path as `on_shutdown_async`. Acquisitions can
capture application state registered with `state(...)`; the return value arms
teardown and does not insert a new state value.

The application remembers its startup outcome. Concurrent callers of
`run_startup_hooks` wait for the owner to finish; they cannot observe successful
readiness while initialization is still pending. Later calls return the same
success, warning count, or fatal failure without repeating consumed hooks. If
the owner is cancelled, startup remains aborted and acquired resources retain
their shutdown cleanup.

The public serving methods run startup and shutdown for you. A custom application
owner should inspect `StartupOutcome`, admit requests only after successful
startup, and invoke the shutdown drain even when initialization fails. See
[graceful application shutdown](deployment.md#graceful-application-shutdown) for
the teardown deadline and cancellation contract.

## Concurrent server ownership

The concurrent `TcpServer` entry points admit each connection through the
supplied asupersync `Cx`. A connection receives its own scheduler task identity
and inherits that context's region, capability restrictions, and runtime budget.
The supplied context must carry runtime task-admission authority. An unrelated
ambient runtime cannot supply authority missing from it.

The server retains connection task handles through graceful drain, forced close,
and request-resource cleanup. It waits for task retirement even after the
server's own context has been cancelled. Callers can begin application teardown
after that wait. Parent task cancellation stops admission and starts the drain
sequence; region cancellation also reaches connections through asupersync's
region tree.

Connections join the supplied region. This does not create a separate region for
each request. `ServerConfig::request_timeout` continues to bound handler work,
including extraction, middleware, and function-scoped dependency cleanup.
Response streaming and established WebSocket sessions retain their existing
lifetime rules.

## Next Steps

- [Routing](routing.md) - Define your API routes
- [Deployment](deployment.md) - Production configuration
