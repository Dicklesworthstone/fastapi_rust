//! Core types and traits for fastapi_rust.
//!
//! This crate provides the fundamental building blocks:
//! - [`Request`] and [`Response`] types
//! - [`RequestContext`] wrapping asupersync's `Cx`
//! - [`FromRequest`] trait for extractors
//! - Error types and [`IntoResponse`] trait
//!
//! # Design Principles
//!
//! - Zero-copy where possible
//! - No runtime reflection
//! - All types support `Send + Sync`
//! - Cancel-correct via asupersync integration
//!
//! # Asupersync Integration
//!
//! This crate uses [asupersync](https://github.com/user/asupersync) as its async
//! runtime foundation, providing:
//!
//! - **Structured concurrency**: Request handlers run in regions
//! - **Cancel-correctness**: Graceful cancellation via checkpoints
//! - **Budgeted timeouts**: Request timeouts via budget exhaustion
//! - **Deterministic testing**: Lab runtime for reproducible tests

#![forbid(unsafe_code)]
// Pedantic clippy lints allowed (style suggestions, not correctness issues)
#![allow(clippy::uninlined_format_args)]
#![allow(clippy::single_char_pattern)]
#![allow(clippy::unused_async)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::unreadable_literal)]
#![allow(clippy::type_complexity)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::derivable_impls)]
#![allow(clippy::missing_fields_in_debug)]
#![allow(clippy::single_match)]
#![allow(clippy::unused_self)]
#![allow(clippy::redundant_closure)]
#![allow(clippy::semicolon_if_nothing_returned)]
#![allow(clippy::never_loop)]
#![allow(clippy::needless_lifetimes)]
#![allow(clippy::needless_pass_by_value)]
#![allow(clippy::needless_borrow)]
#![allow(clippy::match_same_arms)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::manual_strip)]
#![allow(clippy::format_push_string)]
#![allow(clippy::struct_field_names)]
#![allow(clippy::single_match_else)]
#![allow(clippy::elidable_lifetime_names)]
#![allow(clippy::map_unwrap_or)]

// Macro-generated paths also work inside this crate and its integration tests.
extern crate self as fastapi_core;

#[doc(hidden)]
pub use serde;
#[doc(hidden)]
pub use serde_json;

pub mod api_router;
pub mod app;
mod context;
pub mod coverage;
mod dependency;
pub mod digest;
pub mod docs;
pub mod error;
pub mod extract;
pub mod health;
pub mod logging;
pub mod middleware;
pub mod multipart;
pub mod ndjson;
mod password;
pub mod range;
pub mod request;
pub mod response;
pub mod routing;
mod security;
pub mod shutdown;
pub mod sse;
pub mod static_files;
#[cfg(feature = "testing")]
pub mod testing;
pub mod validation;
pub mod versioning;
pub mod websocket;

pub use api_router::{APIRouter, IncludeConfig, ResponseDef, RouterDependency, RouterRoute};
pub use context::{CancelledError, DEFAULT_MAX_BODY_SIZE, IntoOutcome, RequestContext};
pub use dependency::{
    CleanupFn, DefaultConfig, DefaultDependencyConfig, DependencyCache, DependencyOverrides,
    DependencyScope, Depends, DependsCleanup, DependsConfig, FromDependency,
    FromDependencyWithCleanup, FunctionScope, NoCache,
};
#[doc(hidden)]
pub use dependency::{DependencyCleanup, DependencyResult};
pub use digest::{DigestAlgorithm, DigestAuth, DigestAuthError, DigestAuthErrorKind, DigestQop};
pub use error::{HttpError, LocItem, ResponseValidationError, ValidationError, ValidationErrors};
pub use extract::{
    Accept, ApiKey, ApiKeyConfig, ApiKeyError, ApiKeyErrorKind, ApiKeyLocation, AppState,
    Authorization, BasicAuth, BasicAuthError, BasicAuthErrorKind, BearerToken, BearerTokenError,
    BearerTokenErrorKind, ContentType, Cookie, CookieExtractError, CookieExtractErrorKind,
    CookieName, CsrfToken, CsrfTokenCookie, DEFAULT_JSON_LIMIT, DEFAULT_PAGE, DEFAULT_PER_PAGE,
    Form, FormExtractError, FormExtractErrorKind, FromHeaderValue, FromRequest, Header,
    HeaderExtractError, HeaderName, HeaderValues, HeaderValuesExtractError, Host, Json, JsonConfig,
    JsonExtractError, MAX_PER_PAGE, MultipartExtractError, MultipartInputError, NamedHeader,
    OAuth2AuthorizationCodeBearer, OAuth2AuthorizationCodeBearerConfig, OAuth2BearerError,
    OAuth2BearerErrorKind, OAuth2PasswordBearer, OAuth2PasswordBearerConfig,
    OAuth2PasswordRequestForm, OAuth2PasswordRequestFormStrict, OpenIdConnect, OpenIdConnectConfig,
    OpenIdConnectError, Page, Pagination, PaginationConfig, Path, PathExtractError, PathName,
    PathParam, PathParams, Query, QueryExtractError, QueryName, QueryParam, QueryParams, SessionId,
    State, StateExtractError, UserAgent, Valid, ValidExtractError, Validate, XRequestId,
    snake_to_header_case,
};
pub use health::{
    DEFAULT_HEALTH_CHECK_TIMEOUT, HealthCheckError, HealthCheckRegistry, HealthCheckResult,
    HealthReport, HealthStatus, basic_health_handler, detailed_health_handler, liveness_handler,
    readiness_handler,
};
pub use middleware::{
    AddResponseHeader, BoxFuture, ControlFlow, Cors, CorsConfig, Handler, Layer, Layered,
    Middleware, MiddlewareStack, NoopMiddleware, OriginPattern, PathPrefixFilter, ReferrerPolicy,
    RequestId, RequestIdConfig, RequestIdMiddleware, RequestResponseLogger, RequireHeader,
    SecurityHeaders, SecurityHeadersConfig, XFrameOptions,
};
pub use multipart::{
    DEFAULT_MAX_FIELDS, DEFAULT_MAX_FILE_SIZE, DEFAULT_MAX_PART_HEADERS,
    DEFAULT_MAX_PART_HEADERS_SIZE, DEFAULT_MAX_TOTAL_SIZE, DEFAULT_MULTIPART_CHUNK_SIZE,
    MultipartConfig, MultipartError, MultipartField, MultipartForm, MultipartParser,
    MultipartStream, Part, UploadFile, parse_boundary,
};
pub use ndjson::{NDJSON_CONTENT_TYPE, NdjsonResponse, NdjsonStream, ndjson_iter, ndjson_response};
pub use request::{
    BackgroundTasks, BackgroundTasksInner, Body, Headers, HttpVersion, Method, Request,
    RequestAuthority, RequestBodyStream, RequestBodyStreamError, RequestTrailers,
};
// Shared transport adapter used by HTTP owners and integration tests.
#[doc(hidden)]
pub use response::poll_body_chunk;
pub use response::{
    Binary, BodyStream, DEFAULT_CHUNK_SIZE, DEFAULT_MAX_BUFFER_SIZE, FileResponse, FileStream,
    Html, IntoResponse, InvalidEntityTag, Link, LinkHeader, LinkRel, NoContent,
    PreconditionDecision, PreconditionError, Redirect, RepresentationValidators,
    RequestPreconditions, Response, ResponseBody, ResponseContext, ResponseFieldSelection,
    ResponseModel, ResponseModelAliases, ResponseModelConfig, ResponseModelType, ResponseProduces,
    SameSite, SetCookie, StatusCode, StreamConfig, StreamError, Text, ValidatedResponse,
    apply_conditional, check_if_match, check_if_none_match, exclude_fields, include_fields,
    mime_type_for_extension,
};
pub use security::{Security, SecurityScopeConfig, SecurityScopes};
pub use sse::{
    IntoSseEvent, SseConfig, SseEvent, SseEventError, SseResponse, SseStream, sse_response,
};
pub use static_files::{StaticFiles, StaticFilesConfig};
pub use versioning::{
    ApiVersion, VersionConfig, VersionConfigError, VersionError, VersionMiddleware, VersionStrategy,
};
pub use websocket::{
    Frame as WebSocketFrame, Message as WebSocketMessage, OpCode as WebSocketOpCode, WS_GUID,
    WebSocket, WebSocketError, WebSocketHandshakeError, websocket_accept_from_key,
};

// Re-export interactive docs helpers.
pub use docs::{
    DocsConfig, oauth2_redirect_html, oauth2_redirect_response, redoc_html, redoc_response,
    swagger_ui_html, swagger_ui_response,
};

// Re-export key asupersync types for convenience
pub use asupersync::{Budget, Cx, Outcome, RegionId, TaskId};

// Re-export security helpers
pub use password::{Algorithm, HashConfig, PasswordHasher, SecureCompare, constant_time_eq};

// Re-export testing utilities
#[cfg(feature = "testing")]
pub use testing::{
    CookieJar, FixtureGuard, IntegrationTest, RequestBuilder, TestClient, TestFixture,
    TestResponse, json_contains,
};

// Re-export assertion macros (defined via #[macro_export] in testing module)
// Note: The macros assert_status!, assert_header!, assert_body_contains!,
// assert_json!, and assert_body_matches! are automatically exported at the crate root
// due to #[macro_export]. Users can import them with `use fastapi_core::assert_status;`
// They are available when the `testing` feature is enabled.

// Re-export logging utilities
pub use logging::{AutoSpan, LogConfig, LogEntry, LogLevel, Span};

// Re-export app utilities
pub use app::{
    App, AppBuildError, AppBuilder, AppConfig, ExceptionHandlers, OpenApiConfig, RouteEntry,
    StartupHook, StartupHookError, StartupOutcome, StateContainer, WebSocketRouteEntry,
};

// Re-export shutdown utilities
pub use shutdown::{
    GracefulConfig, GracefulShutdown, InFlightGuard, ShutdownAware, ShutdownController,
    ShutdownHook, ShutdownOutcome, ShutdownPhase, ShutdownReceiver, grace_expired_cancel_reason,
    shutdown_cancel_reason, subdivide_grace_budget,
};
