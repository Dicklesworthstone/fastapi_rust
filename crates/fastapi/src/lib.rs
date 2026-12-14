//! Ultra-optimized Rust web framework inspired by FastAPI.
//!
//! fastapi_rust provides a type-safe, high-performance web framework with:
//!
//! - **Type-driven API design** — Route handlers declare types, framework extracts/validates automatically
//! - **Dependency injection** — Composable, testable request handling
//! - **Automatic OpenAPI** — Schema generation from type definitions
//! - **First-class async** — Built on asupersync for structured concurrency
//! - **Dependency discipline** — No Tokio/Hyper/Tower/Axum; direct deps kept small
//!
//! # Role In The System
//!
//! `fastapi_rust` is the user-facing facade crate. It re-exports the framework's
//! core types, macros, and utilities from the sub-crates so applications only
//! need a single dependency. All real behavior lives in the sub-crates listed
//! below; this crate exists to provide a cohesive, ergonomic API surface.
//!
//! # Quick Start
//!
//! ```ignore
//! use fastapi_rust::prelude::*;
//!
//! #[derive(Serialize, Deserialize, JsonSchema)]
//! struct Item {
//!     id: i64,
//!     name: String,
//! }
//!
//! #[get("/items/{id}")]
//! async fn get_item(cx: &Cx, id: Path<i64>) -> Json<Item> {
//!     Json(Item { id: id.0, name: "Example".into() })
//! }
//!
//! fn main() {
//!     let app = App::builder()
//!         .title("My API")
//!         .route_entry(get_item_route())
//!         .build();
//!
//!     let rt = asupersync::runtime::RuntimeBuilder::current_thread()
//!         .build()
//!         .expect("runtime must build");
//!     rt.block_on(async move {
//!         serve(app, "0.0.0.0:8000").await.expect("server must start");
//!     });
//! }
//! ```
//!
//! Declared success schemas still require the successful return type to produce
//! that model, including handlers returning `Result`:
//!
//! ```compile_fail
//! use fastapi_rust::{get, Cx, HttpError, Json};
//!
//! #[get("/wrong-model", response(200, u32))]
//! async fn wrong_model(_cx: &Cx) -> Result<Json<String>, HttpError> {
//!     Ok(Json("different model".to_string()))
//! }
//! ```
//!
//! Group multiple URL parameters in one tuple or named `Path` model. Separate
//! scalar extractors would each read the first placeholder, so macros reject them:
//!
//! ```compile_fail
//! use fastapi_rust::prelude::*;
//!
//! #[get("/pair/{first}/{second}")]
//! async fn ambiguous_path(_cx: &Cx, first: Path<i64>, second: Path<i64>) -> Json<i64> {
//!     Json(first.0 + second.0)
//! }
//! ```
//!
//! Tuple arity is checked for optional path extractors too:
//!
//! ```compile_fail
//! use fastapi_rust::prelude::*;
//!
//! #[get("/single/{id}")]
//! async fn wrong_path_arity(_cx: &Cx, values: Option<Path<(i64, i64)>>) -> Json<bool> {
//!     Json(values.is_some())
//! }
//! ```
//!
//! # Design Philosophy
//!
//! This framework is built with the following principles:
//!
//! 1. **Zero-cost abstractions** — No runtime reflection, everything at compile time
//! 2. **Cancel-correct** — Leverages asupersync's structured concurrency
//! 3. **Minimal allocations** — Zero-copy parsing where possible
//! 4. **Familiar API** — FastAPI users will recognize the patterns
//!
//! # Crate Structure
//!
//! | Crate | Purpose |
//! |-------|---------|
//! | `fastapi_core` | Core types (Request, Response, Error), extractors, middleware, DI |
//! | `fastapi_http` | Zero-copy HTTP/1.1 parser, TCP server, chunked encoding |
//! | `fastapi_router` | Trie-based router with O(log n) lookups |
//! | `fastapi_macros` | Procedural macros (`#[get]`, `#[derive(Validate)]`, `#[derive(JsonSchema)]`) |
//! | `fastapi_openapi` | OpenAPI 3.1 schema types and generation |
//! | `fastapi_output` | Agent-aware rich console output (optional) |
//!
//! # Feature Flags
//!
//! | Feature | Default | Description |
//! |---------|---------|-------------|
//! | `output` | **yes** | Rich console output with agent detection (includes `fastapi-output/rich`) |
//! | `testing` | **yes** | TestClient, assertion macros, and deterministic in-process testing helpers |
//! | `output-plain` | no | Plain-text-only output (smaller binary, no ANSI codes) |
//! | `full` | no | All output features including every theme and component |
//!
//! ## Sub-crate Feature Flags
//!
//! **`fastapi-core`:**
//!
//! | Feature | Description |
//! |---------|-------------|
//! | `regex` | Regex support in testing assertions |
//! | `testing` | TestClient and assertion helpers backed by asupersync test internals |
//! | `compression` | Response compression middleware (gzip via flate2) |
//! | `proptest` | Property-based testing support |

//!
//! # Cookbook
//!
//! Common patterns for building APIs with fastapi_rust.
//!
//! ## JSON CRUD Handler
//!
//! ```ignore
//! use fastapi_rust::prelude::*;
//!
//! #[get("/items/{id}")]
//! async fn get_item(cx: &Cx, id: Path<i64>, state: State<AppState>) -> Result<Json<Item>, HttpError> {
//!     let item = state.db.find(id.0).await?;
//!     Ok(Json(item))
//! }
//! ```
//!
//! ## Pagination
//!
//! ```ignore
//! use fastapi_rust::prelude::*;
//!
//! #[get("/items")]
//! async fn list_items(cx: &Cx, page: Pagination) -> Json<Page<Item>> {
//!     // page.page() returns current page (default: 1)
//!     // page.per_page() returns items per page (default: 20, max: 100)
//!     let items = db.list(page.offset(), page.limit()).await;
//!     Json(Page::new(items, total_count, page.page(), page.per_page()))
//! }
//! ```
//!
//! ## Bearer Token Authentication
//!
//! ```ignore
//! use fastapi_rust::prelude::*;
//!
//! #[get("/protected")]
//! async fn protected(cx: &Cx, token: BearerToken) -> Json<UserInfo> {
//!     let user = verify_jwt(token.token()).await?;
//!     Json(user)
//! }
//! ```
//!
//! ## Background Tasks
//!
//! ```
//! use fastapi_rust::prelude::*;
//!
//! #[post("/jobs", status_code = 202)]
//! async fn submit(Json(job): Json<String>, tasks: BackgroundTasks) -> Json<&'static str> {
//!     tasks.add(move || println!("Accepted job {job}"));
//!     Json("accepted")
//! }
//! ```
//!
//! ## CORS + Rate Limiting Middleware
//!
//! ```ignore
//! use fastapi_rust::prelude::*;
//!
//! let app = App::new()
//!     .middleware(Cors::new().allow_any_origin(true).allow_credentials(true))
//!     .middleware(RateLimitBuilder::new().max_requests(100).window_secs(60).build());
//! ```
//!
//! ## Error Handling
//!
//! ```ignore
//! use fastapi_rust::prelude::*;
//!
//! // Custom errors implement IntoResponse automatically via HttpError
//! fn not_found(resource: &str, id: u64) -> HttpError {
//!     HttpError::not_found(format!("{} {} not found", resource, id))
//! }
//! ```
//!
//! # Migrating from Python FastAPI
//!
//! ## Key Differences
//!
//! | Python FastAPI | fastapi_rust | Notes |
//! |----------------|--------------|-------|
//! | `@app.get("/")` | `#[get("/")]` | Proc macro instead of decorator |
//! | `async def handler(item: Item)` | `async fn handler(cx: &Cx, item: Json<Item>)` | Explicit `Cx` context + typed extractors |
//! | `Depends(get_db)` | `Depends<DbPool>` | Type-based DI, not function-based |
//! | `HTTPException(404)` | `HttpError::not_found(msg)` | Typed error constructors |
//! | `BackgroundTasks` | `BackgroundTasks` | Same concept, different API |
//! | `Query(q: str)` | `Query<SearchParams>` | Struct-based query extraction |
//! | `Path(item_id: int)` | `Path<i64>` | Type-safe path parameters |
//! | `Body(...)` | `Json<T>` | Explicit JSON extraction |
//! | `Response(status_code=201)` | `StatusCode::CREATED` | Type-safe status codes |
//!
//! ## Async Runtime
//!
//! Python FastAPI uses `asyncio`. fastapi_rust uses `asupersync`, which provides:
//! - **Structured concurrency**: Request handlers run in regions
//! - **Cancel-correctness**: Graceful cancellation via checkpoints
//! - **Budgeted timeouts**: Request timeouts via budget exhaustion
//!
//! Every handler receives `&Cx` as its first parameter for async context.
//!
//! ## Dependency Injection
//!
//! Python uses function-based DI with `Depends(func)`. Rust uses trait-based DI:
//!
//! ```ignore
//! // Python:
//! // async def get_db():
//! //     yield db_session
//! //
//! // @app.get("/")
//! // async def handler(db: Session = Depends(get_db)):
//!
//! // Rust:
//! impl FromDependency for DbPool {
//!     async fn from_dependency(cx: &Cx, cache: &DependencyCache) -> Result<Self, HttpError> {
//!         Ok(DbPool::acquire(cx).await?)
//!     }
//! }
//!
//! #[get("/")]
//! async fn handler(cx: &Cx, db: Depends<DbPool>) -> Json<Data> { ... }
//! ```
//!
//! ## Validation
//!
//! Python uses Pydantic models. Rust uses `#[derive(Validate)]`:
//!
//! ```ignore
//! // Python:
//! // class Item(BaseModel):
//! //     name: str = Field(..., min_length=1, max_length=100)
//! //     price: float = Field(..., gt=0)
//!
//! // Rust:
//! #[derive(Validate)]
//! struct Item {
//!     #[validate(min_length = 1, max_length = 100)]
//!     name: String,
//!     #[validate(range(min = 0.01))]
//!     price: f64,
//! }
//! ```

#![forbid(unsafe_code)]
// Design doc at PROPOSED_RUST_ARCHITECTURE.md (not embedded - too many conceptual code examples)

// Macro expansion also uses this absolute name in this package's own targets.
extern crate self as fastapi_rust;

// Re-export crates
pub use fastapi_core as core;
pub use fastapi_core::health;
pub use fastapi_http as http;
pub use fastapi_macros as macros;
pub use fastapi_openapi as openapi;
pub use fastapi_router as router;

// Macros resolve the actual Cargo dependency name and use these reexports when
// the facade is the consumer's only framework dependency. Selective imports,
// fully qualified macros and renamed facade dependencies all work without a
// prelude import or direct dependencies on the component crates.
#[doc(hidden)]
pub use fastapi_core;
#[doc(hidden)]
pub use fastapi_openapi;
#[doc(hidden)]
pub use fastapi_router;
#[doc(hidden)]
pub use serde;
#[doc(hidden)]
pub use serde_json;

// Re-export commonly used types
pub use fastapi_core::{
    APIRouter, App, AppBuildError, AppBuilder, AppConfig, CleanupFn, Cors, CorsConfig, Cx,
    DefaultConfig, DefaultDependencyConfig, DependencyOverrides, DependencyScope, Depends,
    DependsCleanup, DependsConfig, FileResponse, FileStream, FromDependency,
    FromDependencyWithCleanup, FromRequest, FunctionScope, HttpError, IncludeConfig, IntoResponse,
    IntoSseEvent, Method, NDJSON_CONTENT_TYPE, NdjsonResponse, NdjsonStream, NoCache,
    OpenApiConfig, Request, RequestAuthority, RequestId, RequestIdConfig, RequestIdMiddleware,
    RequestTrailers, Response, ResponseBody, ResponseContext, ResponseDef, ResponseFieldSelection,
    ResponseModel, ResponseModelAliases, ResponseModelConfig, ResponseModelType,
    ResponseValidationError, RouteEntry, RouterDependency, RouterRoute, Security,
    SecurityScopeConfig, SecurityScopes, SseConfig, SseEvent, SseEventError, SseResponse,
    SseStream, StartupHookError, StartupOutcome, StateContainer, StaticFiles, StaticFilesConfig,
    StatusCode, StreamConfig, StreamError, ValidatedResponse, ValidationError, ValidationErrors,
    WebSocket, WebSocketError,
    WebSocketFrame, WebSocketHandshakeError, WebSocketMessage, WebSocketOpCode,
    WebSocketRouteEntry, ndjson_iter, ndjson_response, sse_response,
};

// Re-export operational health probes.
pub use fastapi_core::{
    DEFAULT_HEALTH_CHECK_TIMEOUT, HealthCheckError, HealthCheckRegistry, HealthCheckResult,
    HealthReport, HealthStatus, basic_health_handler, detailed_health_handler, liveness_handler,
    readiness_handler,
};

// Re-export request version selection and negotiation.
pub use fastapi_core::{
    ApiVersion, VersionConfig, VersionConfigError, VersionError, VersionMiddleware, VersionStrategy,
};

// Re-export preconditions for conditional reads and atomic application writes.
pub use fastapi_core::{
    InvalidEntityTag, PreconditionDecision, PreconditionError, RepresentationValidators,
    RequestPreconditions,
};

// Re-export extractors
pub use fastapi_core::{
    // Common header types
    Accept,
    AddResponseHeader,
    // Auth extractors
    ApiKey,
    ApiKeyConfig,
    ApiKeyError,
    ApiKeyErrorKind,
    ApiKeyLocation,
    AppState,
    Authorization,
    // Background tasks
    BackgroundTasks,
    BasicAuth,
    BasicAuthError,
    BearerToken,
    BearerTokenError,
    ContentType,
    // Cookies
    Cookie,
    DEFAULT_PAGE,
    DEFAULT_PER_PAGE,
    // Body extractors
    Form,
    FormExtractError,
    FormExtractErrorKind,
    // Headers
    Header,
    HeaderExtractError,
    HeaderValues,
    HeaderValuesExtractError,
    Host,
    Json,
    JsonConfig,
    JsonExtractError,
    MAX_PER_PAGE,
    MultipartConfig,
    MultipartField,
    MultipartForm,
    MultipartInputError,
    MultipartStream,
    NamedHeader,
    OAuth2AuthorizationCodeBearer,
    OAuth2AuthorizationCodeBearerConfig,
    OAuth2BearerError,
    OAuth2PasswordBearer,
    OAuth2PasswordBearerConfig,
    OAuth2PasswordRequestForm,
    OAuth2PasswordRequestFormStrict,
    OpenIdConnect,
    OpenIdConnectConfig,
    OpenIdConnectError,
    Page,
    // Pagination
    Pagination,
    PaginationConfig,
    // Path parameters
    Path,
    PathExtractError,
    PathName,
    PathParam,
    PathParams,
    // Query string
    Query,
    QueryExtractError,
    QueryName,
    QueryParam,
    QueryParams,
    RequestContext,
    SameSite,
    // State
    State,
    UploadFile,
    UserAgent,
    Valid,
    ValidExtractError,
    XRequestId,
};

// Re-export testing utilities
#[cfg(feature = "testing")]
pub use fastapi_core::{CookieJar, RequestBuilder, TestClient, TestResponse};
pub use fastapi_macros::{
    JsonSchema, ResponseModelAliases, Validate, delete, depends, get, head, options, patch, post,
    put, routes,
};
pub use fastapi_openapi::{OpenApi, OpenApiBuilder, SchemaRegistry};
pub use fastapi_router::{
    // Route matching
    AllowedMethods,
    ConversionError,
    // Path parameter types
    Converter,
    // Error types
    InvalidRouteError,
    ParamInfo,
    ParamValue,
    // Core router types
    Route,
    RouteAddError,
    RouteConflictError,
    RouteLookup,
    RouteMatch,
    Router,
};

// Re-export HTTP server types
pub use fastapi_http::{
    GracefulOutcome, ServeError, Server, ServerConfig, ServerError, ShutdownController,
    ShutdownReceiver, TcpServer, serve, serve_with_config,
};

/// Prelude module for convenient imports.
pub mod prelude {
    pub use crate::{
        // Core types
        APIRouter,
        // Auth
        ApiKey,
        ApiKeyConfig,
        ApiVersion,
        App,
        AppBuildError,
        AppBuilder,
        AppConfig,
        BackgroundTasks,
        BasicAuth,
        BearerToken,
        CleanupFn,
        Cookie,
        Cors,
        CorsConfig,
        // asupersync context
        Cx,
        DefaultConfig,
        DefaultDependencyConfig,
        DependencyOverrides,
        DependencyScope,
        Depends,
        DependsCleanup,
        DependsConfig,
        FileResponse,
        FileStream,
        Form,
        FormExtractError,
        FormExtractErrorKind,
        FromDependency,
        FromDependencyWithCleanup,
        FromRequest,
        FunctionScope,
        Header,
        HealthCheckError,
        HealthCheckRegistry,
        HealthCheckResult,
        HealthReport,
        HealthStatus,
        HttpError,
        IncludeConfig,
        IntoResponse,
        InvalidEntityTag,
        // Extractors
        Json,
        // Macros
        JsonSchema,
        Method,
        MultipartConfig,
        MultipartField,
        MultipartForm,
        MultipartInputError,
        MultipartStream,
        NdjsonResponse,
        NdjsonStream,
        NoCache,
        OAuth2AuthorizationCodeBearer,
        OAuth2PasswordBearer,
        OAuth2PasswordRequestForm,
        OAuth2PasswordRequestFormStrict,
        // OpenAPI
        OpenApi,
        OpenApiBuilder,
        OpenIdConnect,
        Page,
        // Pagination
        Pagination,
        Path,
        PathName,
        PathParam,
        PreconditionDecision,
        PreconditionError,
        Query,
        QueryName,
        QueryParam,
        RepresentationValidators,
        Request,
        RequestContext,
        RequestId,
        RequestIdMiddleware,
        RequestPreconditions,
        RequestTrailers,
        Response,
        ResponseContext,
        ResponseDef,
        ResponseFieldSelection,
        ResponseModel,
        ResponseModelAliases,
        ResponseModelConfig,
        ResponseModelType,
        ResponseValidationError,
        Route,
        RouteEntry,
        Router,
        RouterDependency,
        Security,
        SecurityScopeConfig,
        SecurityScopes,
        // Server
        Server,
        ServerConfig,
        SseConfig,
        SseEvent,
        SseResponse,
        SseStream,
        StartupHookError,
        StartupOutcome,
        State,
        StaticFiles,
        StaticFilesConfig,
        StatusCode,
        StreamConfig,
        StreamError,
        UploadFile,
        Valid,
        ValidExtractError,
        Validate,
        ValidatedResponse,
        ValidationError,
        ValidationErrors,
        VersionConfig,
        VersionConfigError,
        VersionError,
        VersionMiddleware,
        VersionStrategy,
        WebSocket,
        WebSocketError,
        WebSocketFrame,
        WebSocketHandshakeError,
        WebSocketMessage,
        WebSocketOpCode,
        WebSocketRouteEntry,
        basic_health_handler,
        delete,
        depends,
        detailed_health_handler,
        get,
        head,
        liveness_handler,
        ndjson_iter,
        ndjson_response,
        options,
        patch,
        post,
        put,
        readiness_handler,
        routes,
        serve,
        sse_response,
    };
    // Crate names the proc-macro expansions refer to; see the note at the crate root.
    #[doc(hidden)]
    pub use crate::{fastapi_core, fastapi_openapi, fastapi_router};
    pub use serde::{Deserialize, Serialize};
}

/// Testing utilities module.
#[cfg(feature = "testing")]
pub mod testing {
    pub use fastapi_core::testing::{CookieJar, RequestBuilder, TestClient, TestResponse};
}

/// Extractors module for type-safe request data extraction.
pub mod extractors {
    pub use fastapi_core::{
        Accept, ApiKey, ApiKeyConfig, AppState, Authorization, BackgroundTasks, BasicAuth,
        BearerToken, ContentType, Cookie, Form, FormExtractError, FormExtractErrorKind, Header,
        HeaderValues, HeaderValuesExtractError, Host, Json, JsonConfig, MultipartField,
        MultipartForm, MultipartInputError, MultipartStream, NamedHeader,
        OAuth2AuthorizationCodeBearer, OAuth2PasswordBearer, OAuth2PasswordRequestForm,
        OAuth2PasswordRequestFormStrict, OpenIdConnect, Page, Pagination, PaginationConfig, Path,
        PathName, PathParam, PathParams, Query, QueryName, QueryParam, QueryParams,
        ResponseContext, Security, SecurityScopeConfig, SecurityScopes, State, UploadFile,
        UserAgent, Valid, ValidExtractError, XRequestId,
    };
}

/// Extractors module for request data extraction (extended).
pub mod extract {
    pub use fastapi_core::{
        Accept, ApiKey, ApiKeyConfig, ApiKeyError, ApiKeyErrorKind, ApiKeyLocation, AppState,
        Authorization, ContentType, Form, FormExtractError, FormExtractErrorKind, FromHeaderValue,
        Header, HeaderExtractError, HeaderName, HeaderValues, HeaderValuesExtractError, Host, Json,
        JsonConfig, JsonExtractError, MultipartField, MultipartForm, MultipartInputError,
        MultipartStream, NamedHeader, OAuth2AuthorizationCodeBearer,
        OAuth2AuthorizationCodeBearerConfig, OAuth2BearerError, OAuth2BearerErrorKind,
        OAuth2PasswordBearer, OAuth2PasswordBearerConfig, OAuth2PasswordRequestForm,
        OAuth2PasswordRequestFormStrict, OpenIdConnect, OpenIdConnectConfig, OpenIdConnectError,
        Path, PathExtractError, PathName, PathParam, PathParams, Query, QueryExtractError,
        QueryName, QueryParam, QueryParams, ResponseContext, Security, SecurityScopeConfig,
        SecurityScopes, State, StateExtractError, UploadFile, UserAgent, Valid, ValidExtractError,
        XRequestId,
    };
}

/// HTTP server module with server types and configuration.
pub mod server {
    pub use fastapi_http::{
        // Configuration constants
        DEFAULT_DRAIN_TIMEOUT_SECS,
        DEFAULT_KEEP_ALIVE_TIMEOUT_SECS,
        DEFAULT_MAX_CONNECTIONS,
        DEFAULT_MAX_REQUESTS_PER_CONNECTION,
        DEFAULT_READ_BUFFER_SIZE,
        DEFAULT_REQUEST_TIMEOUT_SECS,
        DEFAULT_SHUTDOWN_TIMEOUT_SECS,
        // Shutdown coordination
        GracefulOutcome,
        // Error types
        ServeError,
        // Server types
        Server,
        ServerConfig,
        ServerError,
        ShutdownController,
        ShutdownReceiver,
        TcpServer,
        // Server functions
        serve,
        serve_with_config,
    };
}

/// Extension trait for generating OpenAPI specifications from applications.
pub trait OpenApiExt {
    /// Generate an OpenAPI specification from the application.
    ///
    /// This creates an OpenAPI 3.1 document based on the application's
    /// configuration and registered routes, including their schemas and security
    /// requirements. Documentation endpoints are excluded. The specification can
    /// be generated even when serving OpenAPI documentation is disabled.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi::prelude::*;
    /// use fastapi::OpenApiExt;
    ///
    /// let app = App::builder()
    ///     .config(AppConfig::new().name("My API").version("1.0.0"))
    ///     .build();
    ///
    /// let spec = app.openapi();
    /// println!("{}", serde_json::to_string_pretty(&spec).unwrap());
    /// ```
    fn openapi(&self) -> OpenApi;

    /// Generate an OpenAPI specification with custom configuration.
    ///
    /// The callback receives a builder populated with the application's contract.
    /// Changes apply to this returned document without altering the served document.
    fn openapi_with<F>(&self, configure: F) -> OpenApi
    where
        F: FnOnce(OpenApiBuilder) -> OpenApiBuilder;
}

impl OpenApiExt for App {
    fn openapi(&self) -> OpenApi {
        self.openapi_with(|b| b)
    }

    fn openapi_with<F>(&self, configure: F) -> OpenApi
    where
        F: FnOnce(OpenApiBuilder) -> OpenApiBuilder,
    {
        configure(self.openapi_builder()).build()
    }
}

// Note: operation_id generation lives in `fastapi-router::Route` and in the
// OpenAPI builder layer; keep the facade crate lean.
